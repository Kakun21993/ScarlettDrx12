//! The console's DirectStorage (`XCRDAPI.dll`): a factory that opens files
//! and creates request queues and status arrays the title polls. Its
//! interfaces have grown since 2020 (new interface ids, new slots); the
//! slots here are the ones the title calls, read from its call
//! sites. Slots nobody has needed yet log their offset.
//!
//! A request starts once it is submitted, not before: the title maps the
//! pages a batch is read into, and fills in their page lists, in its own
//! submit (`submit`).
//!
//! Submitted requests of every queue run on one pool of workers, as the
//! console's hardware runs them: in parallel, started in queue order,
//! queues served by weighted round robin over their priorities (about 10x
//! per level, counted in bytes), with at most the staging buffer's worth of
//! compressed source in flight. Each request reads its source (a file or
//! memory), inflates zlib data and/or unpacks BCPack data, and writes the
//! destination (an address, or physical pages). Completion is what stays
//! in order: a status entry is written once every request enqueued before
//! it on its queue has finished, with the first failure (in queue order)
//! since the previous status entry, or success.
//!
//! A read into a mip handle's transient buffer (`darner_gpu::mips`, from
//! The port source) is written into that buffer and told to it when it has run.
//! Diagnostics builds count the requests and their time ([`stats`], from
//! The port source).
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use darner_core::FastHashMap as HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::fs::FileExt;
use std::os::windows::io::FromRawHandle;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent};

use darner_formats::bcpack::{self, Tables};

/// Where an address destination lies (`darner_gpu::mips::Destination`, from the port source):
/// title memory, unless the mip streaming replacements are placed and it lies in a mip handle's
/// transient buffer or at a handle.
use darner_gpu::mips::Destination;

use super::xasync::{E_INVALIDARG, E_NOTIMPL, E_PENDING};
use super::xgameruntime::{Guid, HRESULT, Methods, Object, S_OK, add_ref, missing, put};
use crate::{HleModule, hle_export};

/// `IDStorageFactoryX2`, the factory interface the title asks for.
const FACTORY: Guid = Guid::new(
    0x6295_9d11,
    0xd45f,
    0x4884,
    [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
);
/// `IDStorageFactoryX` and `IDStorageFactoryX1`, which older titles
/// ask for: their slots are the first ones of ours.
const FACTORY_X: Guid = Guid::new(
    0xfb3b_54ac,
    0xbf82,
    0x463a,
    [0xb7, 0x77, 0x73, 0x19, 0x58, 0x37, 0x86, 0x4d],
);
const FACTORY_X1: Guid = Guid::new(
    0xc74c_2a5b,
    0x1e43,
    0x46a5,
    [0xa2, 0x24, 0x91, 0x16, 0x35, 0x8e, 0x11, 0x18],
);
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_HANDLE_EOF)`: the source ends early.
const END_OF_FILE: HRESULT = 0x8007_0026_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INVALID_DATA)`: a bad compressed stream.
const INVALID_DATA: HRESULT = 0x8007_000D_u32 as i32;

type Out = *mut *mut c_void;

static FACTORY_OBJECT: Object = Object::new("dstorage factory", &FACTORY_VTABLE);

pub extern "system" fn DStorageGetFactory(iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: the title passes a GUID (null tolerated).
    match unsafe { iid.as_ref() } {
        Some(&iid) if [FACTORY, FACTORY_X, FACTORY_X1].contains(&iid) => {
            put(out, std::ptr::from_ref(&FACTORY_OBJECT).cast_mut().cast())
        }
        iid => {
            tracing::warn!(iid = ?iid.map(Guid::to_string), "DStorageGetFactory: unknown interface");
            no_interface(out)
        }
    }
}

/// `IUnknown`.
const IUNKNOWN: Guid = Guid::new(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);

/// A failed `QueryInterface`: `*out` null, as COM callers expect.
fn no_interface(out: Out) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(std::ptr::null_mut()) };
    }
    E_NOINTERFACE
}

/// The factory's `QueryInterface`: itself for `IUnknown` and the factory's
/// id. (The ids of the factory's older levels are not public.)
extern "system" fn query_factory(this: Factory, iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: the title passes a GUID (null tolerated).
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == FACTORY || iid == IUNKNOWN => put(out, this.cast_mut().cast()),
        _ => no_interface(out),
    }
}

/// `QueryInterface` of our other objects: itself, with a reference, for
/// `IUnknown`. (Their interface ids are not public.)
extern "system" fn query_instance<T>(this: *const Instance<T>, iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: as above.
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == IUNKNOWN => {
            add_ref_instance(this);
            put(out, this.cast_mut().cast())
        }
        _ => no_interface(out),
    }
}

/// One of our objects with state: the runtime's object header (method
/// table first), a reference count, then `T`.
#[repr(C)]
struct Instance<T> {
    base: Object,
    refs: AtomicU32,
    state: T,
}

impl<T> Instance<T> {
    fn create(base: Object, state: T) -> *mut c_void {
        Box::into_raw(Box::new(Instance {
            base,
            refs: AtomicU32::new(1),
            state,
        }))
        .cast()
    }
}

extern "system" fn add_ref_instance<T>(this: *const Instance<T>) -> u32 {
    // SAFETY: an instance we created and the title still holds.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

extern "system" fn release<T>(this: *mut Instance<T>) -> u32 {
    // SAFETY: as above.
    let left = unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference; created by `Instance::create`.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

fn iid_text(iid: *const Guid) -> String {
    // SAFETY: the title passes a GUID (null tolerated).
    unsafe { iid.as_ref() }.map_or_else(|| "null".into(), Guid::to_string)
}

/// `HRESULT_FROM_WIN32` of a host error.
fn from_win32(error: &std::io::Error) -> HRESULT {
    error
        .raw_os_error()
        .map_or(E_INVALIDARG, |e| (0x8007_0000 | (e as u32 & 0xffff)) as i32)
}

// The factory.

type Factory = *const Object;

/// Opens `path` for reading; the file object owns the handle.
extern "system" fn open_file(_: Factory, path: *const u16, iid: *const Guid, out: Out) -> HRESULT {
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    if path.is_null() {
        return E_INVALIDARG;
    }
    // Goes through `files`, so paths on our virtual drives work too.
    let handle = super::files::CreateFileW(
        path,
        GENERIC_READ,
        FILE_SHARE_READ,
        std::ptr::null(),
        OPEN_EXISTING,
        0,
        std::ptr::null_mut(),
    );
    // SAFETY: the title passes a NUL-terminated path.
    let name = unsafe {
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(path, len))
    };
    if handle as isize == -1 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(path = name, %error, "dstorage: opening a file failed");
        return from_win32(&error);
    }
    let kept = name.clone();
    tracing::info!(path = name, iid = iid_text(iid), "dstorage: file opened");
    // SAFETY: a handle we just opened and nobody else owns.
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    let lang_pack = darner_core::i18n::language_pack_of(&kept);
    let cold = darner_core::i18n::is_cold_language_pack(&kept);
    let (files, id, side, promoted) = if cold {
        let files = Files::new_cold(file, Io::chosen());
        tracing::debug!(
            path = %kept,
            lang = lang_pack.unwrap_or(""),
            "dstorage: opened language archive as cold stub (0 MB idle index)"
        );
        (files, OnceLock::new(), OnceLock::new(), AtomicBool::new(false))
    } else {
        let is_rpf = is_rpf_path(&kept);
        let files = Files::new_with_rpf(file, Io::chosen(), is_rpf);
        if is_rpf {
            calibrate_drive_once(&files.first, &kept);
        }
        let id = OnceLock::new();
        // Only with the decoded-result store on (`DARNER_DSTORAGE_CACHE=1`).
        let _ = id.set(store::global().and_then(|_| store::FileId::of(&kept, &files.first)));
        let side = OnceLock::new();
        // Only with `DARNER_GDEFLATE=count`; its index loads on a thread of its own.
        let _ = side.set(side::opened(&kept, &files.first));
        if let Some(lang) = lang_pack {
            let mut refs = lang_pack_refs().lock().unwrap_or_else(|e| e.into_inner());
            *refs.entry(lang).or_insert(0) += 1;
        }
        (files, id, side, AtomicBool::new(lang_pack.is_some()))
    };
    let path = kept.encode_utf16().collect();
    let file = File { files, path, name: kept.clone(), id, side, lang_pack, promoted };
    let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), file);
    if stream_log::on() {
        stream_log::line(format_args!("F\t{:x}\t{kept}", file as usize));
    }
    WALLS_FILES.lock().unwrap_or_else(|e| e.into_inner()).push((file as usize, kept));
    put(out, file)
}

/// `(capacity, name, iid, out)`.
extern "system" fn create_status_array(
    _: Factory,
    capacity: u32,
    name: *const c_char,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    tracing::info!(
        capacity,
        name = text(name),
        iid = iid_text(iid),
        "dstorage: status array"
    );
    let entries = (0..capacity).map(|_| AtomicI32::new(S_OK)).collect();
    let written = (0..capacity).map(|_| AtomicU64::new(0)).collect();
    let array = Instance::create(
        Object::new("dstorage status array", &STATUS_VTABLE),
        StatusArray { entries, written },
    );
    put(out, array)
}

/// `DSTORAGE_QUEUE_DESC1`: source type, capacity, priority, name, options.
/// `DSTORAGE_QUEUE_DESC` (2020, `CreateQueue`) is the same without
/// `options`.
#[repr(C)]
#[derive(Clone, Copy)]
struct QueueDesc {
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    /// `DSTORAGE_QUEUE_OPTIONS`.
    options: u64,
}

/// `DSTORAGE_QUEUE_OPTIONS::AutoSubmitDisabled`: the queue never submits
/// itself once half full; the title submits it (ours sets this).
const AUTO_SUBMIT_DISABLED: u64 = 1;

/// `CreateQueue` (0x18): a `DSTORAGE_QUEUE_DESC`, 0x18 bytes, which has no
/// options, so the queue submits itself once half full.
extern "system" fn create_queue_without_options(
    _: Factory,
    desc: *const QueueDesc,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes a description; only the fields it has are
    // read, each in place.
    let desc = unsafe {
        QueueDesc {
            source_type: (&raw const (*desc).source_type).read(),
            capacity: (&raw const (*desc).capacity).read(),
            priority: (&raw const (*desc).priority).read(),
            name: (&raw const (*desc).name).read(),
            options: 0,
        }
    };
    new_queue(desc, iid, out)
}

/// `CreateQueue1` (0x50): a `DSTORAGE_QUEUE_DESC1`.
extern "system" fn create_queue(
    _: Factory,
    desc: *const QueueDesc,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    // SAFETY: the title passes its description (null tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    new_queue(desc, iid, out)
}

fn new_queue(desc: QueueDesc, iid: *const Guid, out: Out) -> HRESULT {
    let name = text(desc.name);
    let auto_submit = desc.options & AUTO_SUBMIT_DISABLED == 0;
    tracing::info!(
        source = desc.source_type,
        capacity = desc.capacity,
        priority = desc.priority,
        name,
        options = desc.options,
        auto_submit,
        iid = iid_text(iid),
        "dstorage: queue"
    );
    let Some(scheduler) = scheduler() else {
        return E_OUTOFMEMORY;
    };
    let mut lanes = scheduler.lock();
    let id = lanes.next_id;
    lanes.next_id += 1;
    // An unnamed manual-reset event, reset when the record is retrieved.
    // SAFETY: plain event creation.
    let error_event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) } as usize;
    let mut lane = Lane::new(desc.priority, desc.capacity);
    lane.error_event = error_event;
    lane.auto_submit = auto_submit;
    lanes.lanes.insert(id, lane);
    drop(lanes);
    let queue = Queue {
        id,
        desc,
        error_event,
    };
    put(
        out,
        Instance::create(Object::new("dstorage queue", &QUEUE_VTABLE), queue),
    )
}

/// The console pins its workers; ours are the host's to place.
extern "system" fn set_cpu_affinity(_: Factory, affinity: u64) -> HRESULT {
    tracing::debug!(affinity = format_args!("{affinity:#x}"), "dstorage: CPU affinity (not applied)");
    S_OK
}

extern "system" fn set_debug_flags(_: Factory, flags: u32) {
    tracing::debug!(flags = format_args!("{flags:#x}"), "dstorage: debug flags (not applied)");
}

/// `DSTORAGE_STATS`: 0x100 bytes of counters, all zero here.
// shortcut: no counters are kept; count opened files and requests if a
// title shows them.
extern "system" fn get_stats(_: Factory, out: *mut [u8; 0x100]) {
    if !out.is_null() {
        // SAFETY: the title passes room for the structure.
        unsafe { out.write([0; 0x100]) };
    }
}

/// The title asks for 32 MiB and stops if this fails. Give PC worker threads
/// enough staging headroom (default 256 MiB) so multi-MB RPF chunks don't
/// starve the remaining cores.
extern "system" fn set_staging_buffer_size(_: Factory, size: u32) -> HRESULT {
    static FLOOR_MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let floor = *FLOOR_MB.get_or_init(|| {
        std::env::var("DARNER_DSTORAGE_STAGING_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(256)
    }) << 20;
    // The port source's: the size set outright, whatever the title asks.
    let effective = ported_staging_override().unwrap_or_else(|| u64::from(size).max(floor));
    tracing::info!(size, floor, effective, "dstorage: staging buffer size");
    if let Some(scheduler) = scheduler() {
        scheduler.lock().staging = effective;
    }
    S_OK
}

/// `DARNER_PORTED_STAGING_MB=<n>` (unset by default), the port source's
/// `DSTORAGE_STAGING_MB`: the staging buffer is `n` MiB (16 to 512) from the
/// start, in place of the title's size and of the floor of
/// `DARNER_DSTORAGE_STAGING_MB` (which only raises the title's).
fn ported_staging_override() -> Option<u64> {
    static BYTES: OnceLock<Option<u64>> = OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("DARNER_PORTED_STAGING_MB")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|mb| mb.clamp(16, 512) << 20)
    })
}

/// `DARNER_DSTORAGE_HOL_BYPASS=0` turns it off (on by default): a head read
/// that does not fit in staging lets the next lane by weight whose head fits
/// start instead of holding every worker back, at most [`MAX_HOL_BYPASS`]
/// times before the head is waited for. From the port source.
fn hol_bypass() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !std::env::var("DARNER_DSTORAGE_HOL_BYPASS").is_ok_and(|v| v.trim() == "0");
        tracing::info!(on, "dstorage: other lanes past a full staging (DARNER_DSTORAGE_HOL_BYPASS)");
        on
    })
}

/// `DARNER_DSTORAGE_STAGING_NEXT=1` (off by default): a request gives its
/// staging back once its source is read, not when it is done.
fn staging_next() -> bool {
    static NEXT: OnceLock<bool> = OnceLock::new();
    *NEXT.get_or_init(|| {
        let on = std::env::var("DARNER_DSTORAGE_STAGING_NEXT").is_ok_and(|v| v.trim() == "1");
        tracing::info!(on, "dstorage: staging back once the source is read (DARNER_DSTORAGE_STAGING_NEXT)");
        on
    })
}

fn text(name: *const c_char) -> String {
    if name.is_null() {
        return String::new();
    }
    // SAFETY: a NUL-terminated name from the title.
    unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned()
}

static FACTORY_VTABLE: Methods<16> = Methods([
    query_factory as *const (),
    add_ref as *const (),
    add_ref as *const (),
    create_queue_without_options as *const (), // 0x18 CreateQueue
    open_file as *const (),                    // 0x20
    create_status_array as *const (),          // 0x28
    set_cpu_affinity as *const (),             // 0x30
    set_debug_flags as *const (),              // 0x38
    set_staging_buffer_size as *const (),      // 0x40
    get_stats as *const (),                    // 0x48
    create_queue as *const (),                 // 0x50 CreateQueue1
    missing::<11> as *const (),
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

// Files.

static LANG_PACK_REFS: OnceLock<Mutex<HashMap<&'static str, usize>>> = OnceLock::new();

fn lang_pack_refs() -> &'static Mutex<HashMap<&'static str, usize>> {
    LANG_PACK_REFS.get_or_init(|| Mutex::new(HashMap::default()))
}

struct File {
    files: Files,
    /// The path the title opened it by, for what is said of a request of
    /// it that fails ([`source_path`]).
    name: String,
    /// The path as the title named it, for error records.
    path: Vec<u16>,
    /// What the decoded-result store knows it by (`None`: the store is off,
    /// or the file's size and time could not be read; nothing of it is
    /// stored or served). Initialized lazily for cold language stubs.
    id: OnceLock<Option<store::FileId>>,
    /// Its archive's GDeflate side store (`None`: `DARNER_GDEFLATE` is off).
    /// Initialized lazily for cold language stubs.
    side: OnceLock<Option<side::Side>>,
    /// Localization/voice archive tag if this file is a per-language pack.
    lang_pack: Option<&'static str>,
    /// Whether this language archive has been promoted from a cold stub to active.
    promoted: AtomicBool,
}

impl File {
    fn promote_if_cold(&self) {
        if let Some(lang) = self.lang_pack
            && !self.promoted.swap(true, Ordering::AcqRel)
        {
            let mut refs = lang_pack_refs().lock().unwrap_or_else(|e| e.into_inner());
            *refs.entry(lang).or_insert(0) += 1;
            tracing::info!(
                lang,
                path = %self.name,
                "dstorage: promoted cold language archive to active on first read"
            );
        }
    }

    fn file_id(&self) -> Option<&store::FileId> {
        self.promote_if_cold();
        self.id
            .get_or_init(|| store::global().and_then(|_| store::FileId::of(&self.name, &self.files.first)))
            .as_ref()
    }

    fn side_store(&self) -> Option<&side::Side> {
        self.promote_if_cold();
        self.side
            .get_or_init(|| side::opened(&self.name, &self.files.first))
            .as_ref()
    }
}

impl Drop for File {
    fn drop(&mut self) {
        if let Some(lang) = self.lang_pack
            && self.promoted.load(Ordering::Acquire)
        {
            let mut refs = lang_pack_refs().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(count) = refs.get_mut(lang) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    refs.remove(lang);
                    tracing::info!(
                        lang,
                        path = %self.name,
                        "dstorage: released inactive language archive buffers (refcount == 0)"
                    );
                }
            }
        }
    }
}

/// The GDeflate side store of a request's file (none for a memory source).
fn side_of(request: &Request) -> Option<&side::Side> {
    if request.options & MEMORY_SOURCE != 0 || request.source.is_null() {
        return None;
    }
    // SAFETY: a file object we created; the title keeps it open until the
    // request completes.
    unsafe { &*request.source.cast::<Instance<File>>() }.state.side_store()
}

pub mod side;

/// `DARNER_GDEFLATE=count` (off by default): finds the GDeflate side stores
/// of the game in `game` and counts which requests they would serve
/// ([`side`]). Called once at start, after the game's drive is mounted.
pub fn use_side_stores(game: &std::path::Path) {
    side::use_stores(game);
}

/// The decoded-result store's name for a request's file (none for a memory
/// source).
fn file_id(request: &Request) -> Option<&store::FileId> {
    if request.options & MEMORY_SOURCE != 0 || request.source.is_null() {
        return None;
    }
    // SAFETY: a file object we created; the title keeps it open until the
    // request completes.
    unsafe { &*request.source.cast::<Instance<File>>() }.state.file_id()
}

mod store;
mod destinations;
mod stats;

use stats::{Phase, Served, Stamp};

/// `DARNER_DSTORAGE_CACHE=1` (off by default): BCPack requests' decoded
/// bytes are kept in the cache folder across runs and read back instead of
/// decoded again ([`store`]).
pub fn cache_on() -> bool {
    store::enabled()
}

/// Keeps BCPack requests' decoded bytes in `dir` (a folder of the cache)
/// across runs. Called once at start, only with [`cache_on`].
pub fn use_cache(dir: std::path::PathBuf) {
    store::open(dir);
}

/// The path of the file `request` reads from; empty for a request whose
/// source is memory. A request that fails says it (#812: every chunk of two
/// entries failed, and only the order of the log said which archive).
fn source_path(request: &Request) -> &str {
    if request.options & MEMORY_SOURCE != 0 || request.source.is_null() {
        return "";
    }
    // SAFETY: a file object we created; the title keeps it open.
    &unsafe { &*request.source.cast::<Instance<File>>() }.state.name
}

mod native_dstorage;

/// How files are read (`DARNER_DSTORAGE_IO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Io {
    /// `one`: all workers through the one handle, as before. The host does
    /// the reads of a handle one after the other.
    One,
    /// `handles`: a handle for each worker.
    Handles,
    /// `overlapped`: one handle, whose reads the host does side by side.
    Overlapped,
    /// `direct`: a handle for each worker, past the host's file cache.
    Direct,
    /// `windows`: experimental PC DirectStorage, with Win32 fallback.
    Windows,
}

impl Io {
    fn chosen() -> Io {
        static CHOSEN: OnceLock<Io> = OnceLock::new();
        *CHOSEN.get_or_init(|| {
            let io = match std::env::var("DARNER_DSTORAGE_IO").as_deref().map(str::trim) {
                Ok("one") => Io::One,
                Ok("handles") => Io::Handles,
                Ok("overlapped") => Io::Overlapped,
                Ok("direct") => Io::Direct,
                Ok("windows") => Io::Windows,
                _ => Io::DEFAULT,
            };
            tracing::info!(?io, "dstorage: how files are read (DARNER_DSTORAGE_IO)");
            io
        })
    }

    const DEFAULT: Io = Io::Handles;
}

fn is_rpf_path(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("rpf"))
}

/// Calibrated drive latency and safe in-flight request profile discovered at
/// first archive open without `DeviceIoControl` bus-type heuristics.
#[derive(Clone, Copy, Debug)]
struct DriveProfile {
    l_base_us: f64,
    safe_ceiling: usize,
    spike_threshold_us: f64,
}

static DRIVE_PROFILE: OnceLock<DriveProfile> = OnceLock::new();

#[cfg(windows)]
fn probe_aligned_batch(
    handle: HANDLE,
    scratch: &mut [u8],
    count: usize,
    chunk_bytes: usize,
) -> std::io::Result<f64> {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING};
    use windows_sys::Win32::Storage::FileSystem::ReadFile;
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForMultipleObjects};

    const WAIT_OBJECT_0_U32: u32 = 0;

    struct EventVec(Vec<HANDLE>);
    impl Drop for EventVec {
        fn drop(&mut self) {
            for &h in &self.0 {
                if !h.is_null() {
                    // SAFETY: `h` was created by `CreateEventW` for this probe batch.
                    unsafe { CloseHandle(h) };
                }
            }
        }
    }

    let mut events = EventVec(Vec::with_capacity(count));
    for _ in 0..count {
        // SAFETY: manual-reset, initially nonsignaled event handle for overlapped I/O.
        let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if ev.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        events.0.push(ev);
    }
    let mut overlappeds: Vec<OVERLAPPED> = events
        .0
        .iter()
        .enumerate()
        .map(|(i, &ev)| {
            let offset = (i * chunk_bytes) as u64;
            let mut ov = OVERLAPPED { hEvent: ev, ..Default::default() };
            ov.Anonymous.Anonymous.Offset = offset as u32;
            ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
            ov
        })
        .collect();

    let started = std::time::Instant::now();
    let mut pending = false;
    let mut issued = 0usize;
    let mut err_out: Option<std::io::Error> = None;
    for (ov, dst) in overlappeds
        .iter_mut()
        .zip(scratch.chunks_exact_mut(chunk_bytes))
        .take(count)
    {
        // SAFETY: `handle` is an open overlapped file handle; `dst` and `ov`
        // remain live and pinned in memory until every pending operation finishes or is
        // cancelled and waited before return.
        let ok = unsafe {
            ReadFile(
                handle,
                dst.as_mut_ptr(),
                chunk_bytes as u32,
                std::ptr::null_mut(),
                ov,
            )
        } != 0;
        if !ok {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
                pending = true;
            } else {
                err_out = Some(err);
                break;
            }
        }
        issued += 1;
    }
    if let Some(err) = err_out {
        if pending {
            // SAFETY: cancel any earlier pending IRPs before `scratch`/`overlappeds` drop.
            unsafe { CancelIoEx(handle, std::ptr::null()) };
            for ov in &mut overlappeds[..issued] {
                let mut dummy = 0u32;
                // SAFETY: draining cancelled overlapped request prior to cleanup.
                unsafe { GetOverlappedResult(handle, ov, &mut dummy, 1) };
            }
        }
        return Err(err);
    }

    // Wait up to 50 ms so startup calibration never hangs on stalled media.
    // SAFETY: `events.0` contains `count` valid Win32 manual-reset event handles.
    let wait = unsafe { WaitForMultipleObjects(count as u32, events.0.as_ptr(), 1, 50) };
    let elapsed_us = started.elapsed().as_secs_f64() * 1e6;
    if wait != WAIT_OBJECT_0_U32 {
        // SAFETY: cancel outstanding IRPs before dropping `scratch` and `overlappeds`.
        unsafe { CancelIoEx(handle, std::ptr::null()) };
        for ov in &mut overlappeds {
            let mut dummy = 0u32;
            // SAFETY: ensure kernel releases `OVERLAPPED` and buffer pointers before return.
            unsafe { GetOverlappedResult(handle, ov, &mut dummy, 1) };
        }
        return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "probe timeout"));
    }
    Ok(elapsed_us)
}

#[cfg(windows)]
fn calibrate_drive_once(file: &std::fs::File, path: &str) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED};

    const CHUNK: usize = 64 * 1024;
    const SECTOR: usize = 4096;
    const MIN_LEN: u64 = 16 * CHUNK as u64;
    static STARTED: AtomicBool = AtomicBool::new(false);

    if DRIVE_PROFILE.get().is_some()
        || !file.metadata().is_ok_and(|m| m.len() >= MIN_LEN)
        || STARTED.swap(true, Ordering::AcqRel)
    {
        return;
    }

    let probed = reopen(file, FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING)
        .or_else(|| reopen(file, FILE_FLAG_OVERLAPPED));
    let Some(probed) = probed else {
        return;
    };

    let mut raw_buf = vec![0u8; 16 * CHUNK + SECTOR];
    let skip = raw_buf.as_ptr().align_offset(SECTOR);
    let scratch = &mut raw_buf[skip..skip + 16 * CHUNK];
    let raw = probed.as_raw_handle();

    let (Ok(t4_us), Ok(t16_us)) = (
        probe_aligned_batch(raw, scratch, 4, CHUNK),
        probe_aligned_batch(raw, scratch, 16, CHUNK),
    ) else {
        return;
    };

    let l_base_us = (t4_us / 4.0).clamp(50.0, 20_000.0);
    let slope = t16_us / t4_us.max(1.0);
    let safe_ceiling = if l_base_us <= 450.0 && slope <= 2.5 {
        96
    } else if l_base_us <= 1200.0 {
        64
    } else {
        28
    };
    let spike_threshold_us = (l_base_us * 2.2).max(3500.0);
    let profile = DriveProfile { l_base_us, safe_ceiling, spike_threshold_us };
    let _ = DRIVE_PROFILE.set(profile);
    tracing::info!(
        path,
        t4_us = format_args!("{t4_us:.0}"),
        t16_us = format_args!("{t16_us:.0}"),
        slope = format_args!("{slope:.2}"),
        l_base_us = format_args!("{l_base_us:.0}"),
        safe_ceiling,
        spike_threshold_us = format_args!("{spike_threshold_us:.0}"),
        "dstorage: calibrated drive profile from startup micro-probe"
    );
}

#[cfg(not(windows))]
fn calibrate_drive_once(_file: &std::fs::File, _path: &str) {}

/// A file as the workers read it: the handle the title opened, and those
/// made from it when a worker first reads.
struct Files {
    first: std::fs::File,
    others: Box<[OnceLock<Option<std::fs::File>>]>,
    unbuffered: Box<[OnceLock<Option<std::fs::File>>]>,
    io: Io,
    native: OnceLock<Option<native_dstorage::NativeFile>>,
}

impl Files {
    #[allow(dead_code)]
    fn new(first: std::fs::File, io: Io) -> Files {
        Self::new_with_rpf(first, io, false)
    }

    fn new_with_rpf(first: std::fs::File, io: Io, is_rpf: bool) -> Files {
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
        let others = match io {
            Io::One => 0,
            Io::Overlapped => 1,
            Io::Handles | Io::Direct | Io::Windows => workers,
        };
        let unbuffered = if is_rpf && matches!(io, Io::Handles | Io::Overlapped) {
            workers
        } else {
            0
        };
        Files {
            first,
            others: (0..others).map(|_| OnceLock::new()).collect(),
            unbuffered: (0..unbuffered).map(|_| OnceLock::new()).collect(),
            io,
            native: OnceLock::new(),
        }
    }

    fn new_cold(first: std::fs::File, io: Io) -> Files {
        Files {
            first,
            others: Box::new([]),
            unbuffered: Box::new([]),
            io,
            native: OnceLock::new(),
        }
    }

    #[cfg(test)]
    fn open_for_test(path: &str, io: Io) -> Files {
        Files::new(std::fs::File::open(path).unwrap(), io)
    }

    /// Only Vec-owned host staging may be passed to the native bridge.
    fn read_owned_at(&self, out: &mut [u8], done: usize, offset: u64) -> std::io::Result<usize> {
        // Match the bridge's per-request staging cap. Route larger reads
        // straight to Win32 instead of logging a native allocation failure.
        const MAX_NATIVE_REQUEST: usize = 16 * 1024 * 1024;
        let remaining = &mut out[done..];
        if self.io == Io::Windows && remaining.len() > MAX_NATIVE_REQUEST {
            static ANNOUNCED: AtomicBool = AtomicBool::new(false);
            if !ANNOUNCED.swap(true, Ordering::Relaxed) {
                tracing::info!(size = remaining.len(), max = MAX_NATIVE_REQUEST,
                    "dstorage: staging request exceeds native limit; using Win32");
            }
            return self.read_at(remaining, offset);
        }
        let native = if self.io == Io::Windows {
            self.native.get_or_init(|| {
                let native = native_dstorage::NativeFile::open(&self.first);
                if native.is_none() {
                    static WARNED: AtomicBool = AtomicBool::new(false);
                    if !WARNED.swap(true, Ordering::Relaxed) {
                        tracing::warn!("dstorage: native bridge unavailable; using Win32 reads");
                    }
                } else {
                    static ANNOUNCED: AtomicBool = AtomicBool::new(false);
                    if !ANNOUNCED.swap(true, Ordering::Relaxed) {
                        if let Some((slots, wait_ms, staging_bytes)) = native.as_ref().and_then(|file| file.limits()) {
                            tracing::info!(slots, wait_ms, staging_bytes,
                                "dstorage: native bridge initialized for owned compressed-source staging; raw guest reads remain Win32");
                        } else {
                            tracing::info!("dstorage: native bridge initialized; effective limits unavailable from this bridge");
                        }
                    }
                }
                native
            }).as_ref()
        } else { None };
        if let Some(native) = native {
            NATIVE_READ_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
            match native.read(remaining, offset) {
                Ok(count) => {
                    if NATIVE_READ_SUCCESSES.fetch_add(1, Ordering::Relaxed) == 0 {
                        tracing::info!("dstorage: first native staging read succeeded");
                    }
                    log_native_completion();
                    return Ok(count);
                }
                Err(hr) => {
                    NATIVE_READ_FALLBACKS.fetch_add(1, Ordering::Relaxed);
                    match hr as u32 {
                        // HRESULT_FROM_WIN32(ERROR_BUSY): the native concurrency limit is full.
                        0x8007_00aa => {
                            if NATIVE_READ_BUSY.fetch_add(1, Ordering::Relaxed) == 0 {
                                tracing::info!("dstorage: native staging busy; using Win32 fallback while slots are full");
                            }
                        }
                        // HRESULT_FROM_WIN32(ERROR_TIMEOUT): bridge disabled itself and quarantined the request.
                        0x8007_05b4 => {
                            if NATIVE_READ_TIMEOUTS.fetch_add(1, Ordering::Relaxed) == 0 {
                                tracing::warn!(hr, "dstorage: native staging timed out; disabling native reads and using Win32");
                            }
                        }
                        // E_ABORT can mean either disabled after timeout or a runtime cancellation.
                        0x8000_4004 => {
                            if NATIVE_READ_ABORTS.fetch_add(1, Ordering::Relaxed) == 0 {
                                tracing::warn!(hr, "dstorage: native staging aborted or disabled; using Win32 reads");
                            }
                        }
                        _ => {
                            if NATIVE_READ_ERRORS.fetch_add(1, Ordering::Relaxed) == 0 {
                                tracing::warn!(hr, "dstorage: native staging read failed; retrying with Win32 reads");
                            }
                        }
                    }
                }
            }
        }
        if native.is_some() {
            log_native_completion();
        }
        self.read_at(remaining, offset)
    }

    /// Reads guest destinations through the original retryable Win32 path.
    fn read_at(&self, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED};
        const SECTOR: usize = 4096;
        const DIRECT_MIN: usize = 64 * 1024;
        if !self.unbuffered.is_empty()
            && offset.is_multiple_of(SECTOR as u64)
            && out.len().is_multiple_of(SECTOR)
            && out.len() >= DIRECT_MIN
            && let Some(direct_file) = self.unbuffered[this_thread() % self.unbuffered.len()]
                .get_or_init(|| reopen(&self.first, FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING))
                .as_ref()
            && let Ok(n) = read_direct(direct_file, out, offset)
        {
            return Ok(n);
        }
        let flags = match self.io {
            Io::One | Io::Handles | Io::Windows => 0,
            Io::Overlapped => FILE_FLAG_OVERLAPPED,
            Io::Direct => FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING,
        };
        let other = match self.others.len() {
            0 => None,
            n => self.others[this_thread() % n].get_or_init(|| reopen(&self.first, flags)).as_ref(),
        };
        match (other, self.io) {
            (Some(file), Io::Overlapped) => read_overlapped(file, out, offset),
            (Some(file), Io::Direct) => read_direct(file, out, offset),
            (file, _) => file.unwrap_or(&self.first).seek_read(out, offset),
        }
    }
}

/// A number for this thread: 0 for the first that asks, and so on.
fn this_thread() -> usize {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    thread_local! {
        static NUMBER: usize = NEXT.fetch_add(1, Ordering::Relaxed) as usize;
    }
    NUMBER.with(|n| *n)
}

/// Another handle to `file`, for reading; `None` if the host gives none
/// (then the first one is used).
///
/// It shares writing and deleting as well as reading, although it only
/// reads. A new handle must share every access another open handle to the
/// file already has, so one that shared reading alone was refused (os error
/// 32, a sharing violation) whenever the title also held its archive open
/// for writing, or with delete access. The workers then read that file
/// through the one first handle, one read at a time: in one session 10 such
/// refusals with reading shared, and 11 more with reading and writing.
fn reopen(file: &std::fs::File, flags: u32) -> Option<std::fs::File> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, ReOpenFile};
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    // SAFETY: a file we hold open.
    let handle = unsafe { ReOpenFile(file.as_raw_handle(), GENERIC_READ, share, flags) };
    if handle == INVALID_HANDLE_VALUE {
        tracing::warn!(error = %std::io::Error::last_os_error(), flags, "dstorage: a file could not be opened again");
        return None;
    }
    // SAFETY: a handle just opened, ours alone.
    Some(unsafe { std::fs::File::from_raw_handle(handle) })
}

/// A read through a handle opened for overlapped reads, waited for.
fn read_overlapped(file: &std::fs::File, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_HANDLE_EOF, ERROR_IO_PENDING, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::ReadFile;
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::CreateEventW;
    /// Set when this thread's read is done.
    struct Event(HANDLE);
    impl Drop for Event {
        fn drop(&mut self) {
            // SAFETY: our own event.
            unsafe { CloseHandle(self.0) };
        }
    }
    thread_local! {
        static DONE: Event =
            // SAFETY: a plain manual-reset event.
            Event(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) });
    }
    DONE.with(|done| {
        if done.0.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let mut overlapped = OVERLAPPED { hEvent: done.0, ..Default::default() };
        overlapped.Anonymous.Anonymous.Offset = offset as u32;
        overlapped.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        let len = out.len().min(1 << 30) as u32;
        let mut n = 0;
        // SAFETY: `out` and `overlapped` stay until the read is done, which
        // is waited for.
        let mut read = unsafe {
            ReadFile(file.as_raw_handle(), out.as_mut_ptr(), len, std::ptr::null_mut(), &mut overlapped)
        } != 0;
        let mut error = std::io::Error::last_os_error();
        if read || error.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
            // SAFETY: as above.
            read = unsafe { GetOverlappedResult(file.as_raw_handle(), &overlapped, &mut n, 1) } != 0;
            error = std::io::Error::last_os_error();
        }
        match error.raw_os_error() {
            _ if read => Ok(n as usize),
            Some(code) if code == ERROR_HANDLE_EOF as i32 => Ok(0),
            _ => Err(error),
        }
    })
}

/// A read past the file cache: of the whole sectors around the bytes, into
/// a buffer of this thread's, unless `out` takes them as they are.
fn read_direct(file: &std::fs::File, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
    /// Every disk's sectors are at most this; offsets, sizes and addresses
    /// are multiples of it.
    const SECTOR: usize = 4096;
    /// Read at a time.
    const MOST: usize = 1 << 20;
    let sector = SECTOR as u64;
    if offset.is_multiple_of(sector) && out.len().is_multiple_of(SECTOR) && (out.as_ptr() as usize).is_multiple_of(SECTOR) {
        return read_overlapped(file, out, offset);
    }
    thread_local! {
        static BUFFER: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(vec![0; MOST + SECTOR]);
    }
    BUFFER.with_borrow_mut(|buffer| {
        let skip = buffer.as_ptr().align_offset(SECTOR);
        let before = (offset % sector) as usize;
        let len = (before + out.len()).next_multiple_of(SECTOR).min(MOST);
        let aligned = &mut buffer[skip..skip + len];
        let read = read_overlapped(file, aligned, offset - before as u64)?;
        let n = read.saturating_sub(before).min(out.len());
        out[..n].copy_from_slice(&aligned[before..before + n]);
        Ok(n)
    })
}

type FileRef = *const Instance<File>;

/// `IDStorageFileX::Close`: the file may not be used in requests after it.
/// Reads already running hold it, so the handles close with the last
/// reference instead.
extern "system" fn close_file(_: FileRef) {
    tracing::debug!("dstorage: file closed by the title (handles kept until released)");
}

/// `IDStorageFileX::GetHandle`: a new handle to the file (read access,
/// read sharing), which the title closes with `CloseHandle`.
extern "system" fn file_handle(this: FileRef) -> HANDLE {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a file we created and the title still holds.
    let first = unsafe { &*this }.state.files.first.as_raw_handle();
    let mut out: HANDLE = std::ptr::null_mut();
    // SAFETY: our own handle, duplicated within our process.
    let ok = unsafe {
        DuplicateHandle(GetCurrentProcess(), first, GetCurrentProcess(), &mut out, 0, 0, DUPLICATE_SAME_ACCESS)
    };
    if ok == 0 {
        tracing::warn!(error = %std::io::Error::last_os_error(), "dstorage: GetHandle failed");
        return std::ptr::null_mut();
    }
    out
}

/// Padded past the slots known, so a later interface's method logs
/// instead of jumping through whatever follows the table.
static FILE_VTABLE: Methods<12> = Methods([
    query_instance::<File> as *const (),
    add_ref_instance::<File> as *const (),
    release::<File> as *const (),
    close_file as *const (),  // 0x18 Close
    file_handle as *const (), // 0x20 GetHandle
    missing::<5> as *const (),
    missing::<6> as *const (),
    missing::<7> as *const (),
    missing::<8> as *const (),
    missing::<9> as *const (),
    missing::<10> as *const (),
    missing::<11> as *const (),
]);

// Status arrays.

struct StatusArray {
    entries: Box<[AtomicI32]>,
    /// For the log: when each entry was written ([`stream_log::now`]); 0
    /// once the title has seen it.
    written: Box<[AtomicU64]>,
}

type Array = *mut Instance<StatusArray>;

/// The result of the requests before entry `index`: pending, the first
/// failure, or success.
extern "system" fn status_result(this: Array, index: u32) -> HRESULT {
    // SAFETY: an array we created and the title still holds.
    let entries = &unsafe { &*this }.state.entries;
    entries
        .get(index as usize)
        .map_or(E_INVALIDARG, |e| e.load(Ordering::Acquire))
}

/// The title polls this (entry 0, a `Sleep(1)` loop) and never
/// reads the result itself.
extern "system" fn is_complete(this: Array, index: u32) -> bool {
    let mut done = status_result(this, index) != E_PENDING;
    if !done && poll_wait() > 0 {
        done = wait_written(this, index, poll_wait());
    }
    if done && stream_log::on() {
        // SAFETY: as above.
        let written = &unsafe { &*this }.state.written;
        if let Some(at) = written.get(index as usize).map(|w| w.swap(0, Ordering::Relaxed)).filter(|&at| at != 0) {
            stream_log::line(format_args!("P\t{:x}\t{at}\t{}", this as usize, stream_log::now()));
        }
    }
    done
}

/// `DARNER_DSTORAGE_POLL_WAIT_US=<n>` (0 by default, off; at most 2000):
/// a poll of a pending entry waits up to n us for it to be written, so a
/// batch that lands just after the poll is seen now and not a `Sleep(1)`
/// later, when the title asks again.
fn poll_wait() -> u64 {
    static WAIT: OnceLock<u64> = OnceLock::new();
    *WAIT.get_or_init(|| {
        let us = std::env::var("DARNER_DSTORAGE_POLL_WAIT_US")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0)
            .min(2000);
        tracing::info!(us, "dstorage: a pending status poll waits (DARNER_DSTORAGE_POLL_WAIT_US)");
        us
    })
}

/// Woken at each status entry written, while [`poll_wait`] is on.
static WRITTEN: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

fn wake_pollers() {
    // Taken first, so a poll between its check and its wait is not missed.
    drop(WRITTEN.0.lock());
    WRITTEN.1.notify_all();
}

/// Waits up to `us` microseconds for entry `index` to be written; whether it was.
fn wait_written(this: Array, index: u32, us: u64) -> bool {
    let until = std::time::Instant::now() + std::time::Duration::from_micros(us);
    let mut guard = WRITTEN.0.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if status_result(this, index) != E_PENDING {
            return true;
        }
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        guard = WRITTEN.1.wait_timeout(guard, left).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// Padded as `FILE_VTABLE`.
static STATUS_VTABLE: Methods<8> = Methods([
    query_instance::<StatusArray> as *const (),
    add_ref_instance::<StatusArray> as *const (),
    release::<StatusArray> as *const (),
    is_complete as *const (),   // 0x18
    status_result as *const (), // 0x20
    missing::<5> as *const (),
    missing::<6> as *const (),
    missing::<7> as *const (),
]);

// Queues.

/// A queue object: its lane in the scheduler, the description it was
/// created with (for `Query`), and its error event (0 if none could be
/// made).
struct Queue {
    id: u64,
    desc: QueueDesc,
    error_event: usize,
}

impl Drop for Queue {
    fn drop(&mut self) {
        // Once closed no request finishes, so nothing sets the event after.
        close_lane(self.id);
        if self.error_event != 0 {
            // SAFETY: our own event.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.error_event as HANDLE) };
        }
    }
}

/// `DSTORAGE_ERROR_RECORD`, its `FirstFailure` flattened:
/// the HRESULT, the command type, then the arm of its union for a request
/// (`EnqueueRequest`'s parameters), the only command that fails here.
#[repr(C)]
#[derive(Clone, Copy)]
struct ErrorRecord {
    /// Failed requests since the last `RetrieveErrorRecord`.
    failure_count: u32,
    _pad: u32,
    hresult: HRESULT,
    /// `DSTORAGE_COMMAND_TYPE`.
    command_type: i32,
    options: u64,
    destination: *mut c_void,
    destination_size: u32,
    /// For a file source, the file's path (`MAX_PATH`).
    filename: [u16; 260],
    file_offset: u64,
    /// For a memory source.
    source: *const c_void,
    source_size: u32,
    tag: u64,
    /// `DSTORAGE_REQUEST_MAX_NAME`.
    name: [u8; 64],
}

/// `DSTORAGE_COMMAND_TYPE_NONE` and `_REQUEST`.
const COMMAND_NONE: i32 = -1;
const COMMAND_REQUEST: i32 = 0;

impl ErrorRecord {
    /// No failure: a zero count and no command.
    fn none() -> ErrorRecord {
        // SAFETY: plain data; zero (null pointers) is a valid value.
        let mut record: ErrorRecord = unsafe { std::mem::zeroed() };
        record.command_type = COMMAND_NONE;
        record
    }

    /// The record of a failed request, read while it has not completed:
    /// its name and file are still the title's to read.
    fn of(request: &Request, hresult: HRESULT) -> ErrorRecord {
        let mut record = ErrorRecord {
            hresult,
            command_type: COMMAND_REQUEST,
            options: request.options,
            destination: request.destination,
            destination_size: request.destination_size,
            source_size: request.source_size,
            tag: request.tag,
            ..ErrorRecord::none()
        };
        if request.options & MEMORY_SOURCE != 0 {
            record.source = request.source;
        } else if !request.source.is_null() {
            // SAFETY: a file object we created; the title keeps it open.
            let file = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
            let path = &file.path;
            let n = path.len().min(record.filename.len() - 1);
            record.filename[..n].copy_from_slice(&path[..n]);
            record.file_offset = request.offset;
        }
        if !request.name.is_null() {
            // SAFETY: the title's NUL-terminated name, valid until completion.
            let name = unsafe { CStr::from_ptr(request.name) }.to_bytes();
            let n = name.len().min(record.name.len() - 1);
            record.name[..n].copy_from_slice(&name[..n]);
        }
        record
    }
}

type QueueRef = *const Instance<Queue>;

/// Every queue's requests, run by a pool of workers.
struct Scheduler {
    lanes: Mutex<Lanes>,
    /// Requests to start, or staging space freed.
    work: Condvar,
    /// A request finished (for full queues and `close`).
    finished: Condvar,
}

/// Priority weights per class (low, normal, high and real-time), as the
/// console's: about 10x per level, counted against request sizes.
const COST: [u64; 3] = [100, 10, 1];
/// The console's default staging buffer.
const STAGING: u64 = 32 << 20;
/// How many smaller heads may start past a head that does not fit in
/// staging before starts stop until staging drains for it.
const MAX_HOL_BYPASS: usize = 4;

/// The head read passed over for want of staging, and how often.
#[derive(Clone, Copy)]
struct Blocked {
    lane: u64,
    seq: u64,
    bypasses: usize,
}

struct AdaptiveQueue {
    enabled: bool,
    ewma_us: f64,
    prev_batch_us: f64,
    batch_sum_us: f64,
    batch_count: u32,
    calm_batches: u32,
    active_limit: usize,
    synced_profile: bool,
    profile_override: Option<DriveProfile>,
}

impl AdaptiveQueue {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ewma_us: 0.0,
            prev_batch_us: 0.0,
            batch_sum_us: 0.0,
            batch_count: 0,
            calm_batches: 0,
            active_limit: 96,
            synced_profile: false,
            profile_override: None,
        }
    }

    #[cfg(test)]
    fn with_profile(profile: DriveProfile) -> Self {
        Self {
            enabled: true,
            ewma_us: 0.0,
            prev_batch_us: 0.0,
            batch_sum_us: 0.0,
            batch_count: 0,
            calm_batches: 0,
            active_limit: profile.safe_ceiling,
            synced_profile: true,
            profile_override: Some(profile),
        }
    }

    fn profile(&self) -> DriveProfile {
        self.profile_override
            .or_else(|| DRIVE_PROFILE.get().copied())
            .unwrap_or(DriveProfile { l_base_us: 400.0, safe_ceiling: 96, spike_threshold_us: 3500.0 })
    }

    fn limit(&mut self) -> usize {
        if !self.enabled {
            return usize::MAX;
        }
        if !self.synced_profile
            && let Some(profile) = self.profile_override.or_else(|| DRIVE_PROFILE.get().copied())
        {
            self.active_limit = profile.safe_ceiling;
            self.synced_profile = true;
        }
        self.active_limit.max(4)
    }

    fn observe(&mut self, duration_us: f64) {
        if !self.enabled {
            return;
        }
        self.batch_sum_us += duration_us;
        self.batch_count += 1;
        if self.batch_count < 4 {
            return;
        }
        let curr = self.batch_sum_us / f64::from(self.batch_count);
        self.batch_sum_us = 0.0;
        self.batch_count = 0;

        let profile = self.profile();
        if !self.synced_profile && DRIVE_PROFILE.get().is_some() {
            self.active_limit = profile.safe_ceiling;
            self.synced_profile = true;
        }
        self.ewma_us = if self.ewma_us == 0.0 {
            curr
        } else {
            0.35 * curr + 0.65 * self.ewma_us
        };
        let delta = if self.prev_batch_us == 0.0 { 0.0 } else { curr - self.prev_batch_us };
        self.prev_batch_us = curr;

        if delta > 0.4 * profile.l_base_us || curr > profile.spike_threshold_us {
            self.active_limit = (profile.safe_ceiling / 2).max(4);
            self.calm_batches = 0;
        } else if curr < profile.l_base_us * 1.4 {
            self.calm_batches = self.calm_batches.saturating_add(1);
            if self.calm_batches >= 2 {
                self.active_limit =
                    if profile.safe_ceiling >= 96 && self.calm_batches >= 6 && self.ewma_us < 2000.0 {
                        128
                    } else {
                        profile.safe_ceiling
                    };
            }
        }
    }
}

struct Lanes {
    lanes: HashMap<u64, Lane>,
    next_id: u64,
    /// Submission order over all queues.
    next_seq: u64,
    /// Bytes of staging held by running requests, and the limit.
    staged: u64,
    staging: u64,
    /// Number of reads currently executing across all lanes.
    running_count: usize,
    /// Predictive latency-derivative queue depth controller.
    adaptive: AdaptiveQueue,
    /// A start waited for staging space since the last finish.
    starved: bool,
    /// [`hol_bypass`], and the head it passes over.
    bypass: bool,
    blocked: Option<Blocked>,
    /// Weighted round robin: each class's virtual time (bytes × cost), and
    /// the time of the last start; within a class, the lane clock of the
    /// last start.
    clock: [u64; 3],
    now: u64,
    lane_now: [u64; 3],
    /// Since the last debug summary: requests, bytes written, time spent
    /// running them.
    done: (u64, u64, std::time::Duration),
    refused: u64,
    /// BCPack bytes written and time spent on them.
    bcpack: (u64, std::time::Duration),
    since: Option<std::time::Instant>,
    /// For [`stuck`]: when each running read started.
    running_since: HashMap<(u64, u64), stuck::Started>,
}

/// A queue's requests in the scheduler.
struct Lane {
    class: usize,
    capacity: usize,
    /// Bytes started, for round robin among the lanes of a class.
    clock: u64,
    /// Enqueued, not yet submitted.
    unsubmitted: Vec<Command>,
    /// Submitted, by sequence number: reads not started, marks (status
    /// entries, fence signals, events) not yet reached, reads running, and
    /// failures not yet reported.
    reads: VecDeque<(u64, Read)>,
    statuses: VecDeque<(u64, Mark)>,
    running: BTreeSet<u64>,
    failures: BTreeMap<u64, HRESULT>,
    /// The queue's error event, and the failures since the title last
    /// retrieved them: how many, and the first in enqueue order with its
    /// sequence number.
    error_event: usize,
    errors: (u32, Option<(u64, Box<ErrorRecord>)>),
    closed: bool,
    /// Submits itself once half full (the queue's options did not disable
    /// it).
    auto_submit: bool,
}

// SAFETY: the title keeps its buffers valid until completion; queued file
// and status array references are counted atomically.
unsafe impl Send for Lane {}

/// A read a worker runs.
struct Job {
    lane: u64,
    seq: u64,
    request: Request,
    note: Note,
    file: HeldFile,
    destined: Destined,
    staging: u64,
    /// Where its address destination lies ([`Read::into`]), taken when it
    /// has run.
    into: Option<Destination>,
    /// When it was submitted ([`stats`]).
    queued: Stamp,
}

// SAFETY: as for `Lane`.
unsafe impl Send for Job {}

/// The scheduler, with its workers started on first use; `None` if not
/// even one worker could start.
fn scheduler() -> Option<&'static Scheduler> {
    static SCHEDULER: OnceLock<Scheduler> = OnceLock::new();
    static STARTED: OnceLock<bool> = OnceLock::new();
    let scheduler = SCHEDULER.get_or_init(|| Scheduler {
        lanes: Mutex::new(Lanes {
            lanes: HashMap::default(),
            next_id: 0,
            next_seq: 0,
            staged: 0,
            staging: ported_staging_override().unwrap_or(STAGING),
            running_count: 0,
            adaptive: AdaptiveQueue::new(true),
            starved: false,
            bypass: hol_bypass(),
            blocked: None,
            clock: [0; 3],
            now: 0,
            lane_now: [0; 3],
            done: Default::default(),
            refused: 0,
            bcpack: Default::default(),
            since: None,
            running_since: HashMap::default(),
        }),
        work: Condvar::new(),
        finished: Condvar::new(),
    });
    let started = STARTED.get_or_init(|| {
        // As many workers as processors, those of the half that is not the frame's where the
        // process was placed (`DARNER_DSTORAGE_WORKERS=<n>`: that many), below
        // normal priority (`DARNER_DSTORAGE_PRIORITY=<-2..2>`, 0: normal, as before
        // 2026-11-27). While a scene streams in, all of them unpack at once: in a crowded
        // cutscene (timeline tl5, 176 s into a new game, 62 ms a frame) 16 workers ran 10 ms
        // a frame each beside 8 listing threads of 20 ms, and the threads a frame waits for
        // stood "woken, not running yet" for 9.5 ms of each frame's chain. Below them in
        // priority the workers take the processors nobody of the frame wants. The process
        // runs above normal (`runtime::ahead_of_other_programs`), so they still come before
        // other programs' threads.
        //
        // Where the process was not placed on a half (one cache for all cores: a Ryzen 7
        // 9800X3D), "the processors nobody of the frame wants" are none: the workers are on
        // the frame's own, and a quarter of them at normal priority does better
        // ([`shared_workers`]).
        let number = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<i32>().ok());
        let all = std::thread::available_parallelism().map_or(4, |n| n.get());
        let free = darner_gpu::off_the_frames_cores();
        let shared = free >= all;
        let ported = ported_workers();
        let workers = match number("DARNER_DSTORAGE_WORKERS") {
            Some(n) if n > 0 && ported => (n as usize).min(64),
            Some(n) if n > 0 => n as usize,
            _ if ported => all,
            _ if shared => shared_workers(all),
            _ => free,
        };
        let priority = match number("DARNER_DSTORAGE_PRIORITY") {
            Some(p) => p.clamp(-2, 2),
            None if ported => 0,
            None => -1,
        };
        let started = (0..workers)
            .filter(|i| {
                std::thread::Builder::new()
                    .name(format!("dstorage {i}"))
                    .spawn(move || {
                        #[cfg(windows)]
                        if !ported {
                            darner_gpu::keep_off_the_frames_cores("dstorage");
                        }
                        #[cfg(windows)]
                        if priority != 0 {
                            use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
                            // SAFETY: this thread's own priority.
                            unsafe { SetThreadPriority(GetCurrentThread(), priority) };
                        }
                        work(scheduler)
                    })
                    .is_ok()
            })
            .count();
        if started == 0 {
            tracing::warn!("dstorage: no worker thread could start");
            return false;
        }
        tracing::info!(workers = started, priority, ported, "dstorage: workers (DARNER_DSTORAGE_WORKERS, DARNER_DSTORAGE_PRIORITY, DARNER_PORTED_WORKERS)");
        stuck::watch(scheduler);
        #[cfg(feature = "diagnostics")]
        darner_gpu::on_report(stats::report);
        true
    });
    started.then_some(scheduler)
}

impl Scheduler {
    fn lock(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The walls trace (`DARNER_WALLS_TRACE`): 0 or unset: off; 1: a line for
/// every read request that fails, with its file; 2: for every request (the
/// list of a launch's reads, by file and offset, is what a launch with the
/// first room's walls and one without are compared by).
fn walls_trace() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("DARNER_WALLS_TRACE").ok().and_then(|v| v.trim().parse::<u8>().ok()).unwrap_or(0)
    })
}

/// The files opened, by the address of our file object, with their paths
/// (for the walls trace: a request names its file by that address).
static WALLS_FILES: Mutex<Vec<(usize, String)>> = Mutex::new(Vec::new());

/// The walls trace's line for a request that is done.
fn walls_request(request: &Request, result: &Result<(), HRESULT>, started: std::time::Instant) {
    let level = walls_trace();
    if level == 0 || (level == 1 && result.is_ok()) {
        return;
    }
    let file = if request.options & MEMORY_SOURCE != 0 {
        "memory".to_string()
    } else {
        let files = WALLS_FILES.lock().unwrap_or_else(|e| e.into_inner());
        let source = request.source as usize;
        files.iter().find(|f| f.0 == source).map_or_else(|| "?".to_string(), |f| f.1.clone())
    };
    let hr = match result {
        Ok(()) => 0,
        Err(hr) => *hr as u32,
    };
    tracing::info!(
        file,
        offset = request.offset,
        source_size = request.source_size,
        destination_size = request.destination_size,
        to_pages = request.options & PAGE_DESTINATION != 0,
        options = format_args!("{:#x}", request.options),
        ms = started.elapsed().as_millis() as u64,
        ok = result.is_ok(),
        hr = format_args!("{hr:#010x}"),
        "walls trace: a read request is done"
    );
}

/// The stuck watch (`DARNER_DSTORAGE_STUCK_MS=<n>`, off by default): once a
/// second, every command older than n ms is named once, with the stage it
/// sits in, and again with its whole age when it moves on. Stages: enqueued
/// and not submitted by the title, submitted and not started (with what
/// holds the start back), running, and a status entry held behind earlier
/// reads of its queue (entries are written in submit order).
mod stuck {
    use super::*;
    use std::collections::HashSet;

    pub(super) fn limit() -> u64 {
        static MS: OnceLock<u64> = OnceLock::new();
        *MS.get_or_init(|| {
            std::env::var("DARNER_DSTORAGE_STUCK_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
        })
    }

    pub(super) fn on() -> bool {
        limit() > 0
    }

    /// A running read, as the watch names it.
    pub(super) struct Started {
        since: std::time::Instant,
        /// The file's name, without its folders.
        file: String,
        offset: u64,
        source: u32,
        destination: u32,
        options: u64,
    }

    impl Started {
        pub(super) fn new(request: &Request) -> Started {
            let file = if request.options & MEMORY_SOURCE != 0 {
                "memory".to_owned()
            } else {
                let files = WALLS_FILES.lock().unwrap_or_else(|e| e.into_inner());
                let source = request.source as usize;
                files.iter().find(|f| f.0 == source).map_or_else(
                    || "?".to_owned(),
                    |f| f.1.rsplit(['\\', '/']).next().unwrap_or(&f.1).to_owned(),
                )
            };
            Started {
                since: std::time::Instant::now(),
                file,
                offset: request.offset,
                source: request.source_size,
                destination: request.destination_size,
                options: request.options,
            }
        }
    }

    fn ms(t: Option<std::time::Instant>) -> u64 {
        t.map_or(0, |t| t.elapsed().as_millis() as u64)
    }

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum Stage {
        Unsubmitted,
        Unstarted,
        Running,
        Unwritten,
    }

    pub(super) fn watch(scheduler: &'static Scheduler) {
        if !on() {
            return;
        }
        let limit = limit();
        tracing::info!(ms = limit, "dstorage: stuck watch (DARNER_DSTORAGE_STUCK_MS)");
        let _ = std::thread::Builder::new().name("dstorage stuck".into()).spawn(move || {
            // Queue, sequence number (0 for the unsubmitted list), stage:
            // when it got there.
            let mut named: HashMap<(u64, u64, Stage), std::time::Instant> = HashMap::default();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                let mut seen = HashSet::new();
                let lanes = scheduler.lock();
                let mut name = |key: (u64, u64, Stage), age: u64, say: &dyn Fn(u64)| {
                    seen.insert(key);
                    if age >= limit && !named.contains_key(&key) {
                        let now = std::time::Instant::now();
                        named.insert(key, now.checked_sub(std::time::Duration::from_millis(age)).unwrap_or(now));
                        say(age);
                    }
                };
                for (&id, lane) in &lanes.lanes {
                    if let Some(first) = lane.unsubmitted.first() {
                        let age = match first {
                            Command::Read(read) => ms(read.note.enqueued),
                            Command::Status(status) => stream_log::now().saturating_sub(status.enqueued),
                            // (No time is kept for these.)
                            Command::Signal(_) | Command::Event(_) => 0,
                        };
                        let statuses = lane.unsubmitted.iter().filter(|c| matches!(c, Command::Status(_))).count();
                        name((id, 0, Stage::Unsubmitted), age, &|age| {
                            tracing::warn!(
                                queue = id,
                                ms = age,
                                commands = lane.unsubmitted.len(),
                                statuses,
                                capacity = lane.capacity,
                                "dstorage stuck: commands enqueued and not submitted"
                            )
                        });
                    }
                    if let Some((seq, read)) = lane.reads.front() {
                        let seq = *seq;
                        name((id, seq, Stage::Unstarted), ms(read.note.submitted), &|age| {
                            tracing::warn!(
                                queue = id,
                                seq,
                                ms = age,
                                waiting = lane.reads.len(),
                                class = lane.class,
                                staged = lanes.staged,
                                staging = lanes.staging,
                                need = staging_bytes(&read.request),
                                running = lanes.running_since.len(),
                                "dstorage stuck: a read submitted and not started"
                            )
                        });
                    }
                    if let Some(&(seq, ref notice)) = lane.statuses.front() {
                        let (enqueued, index) = match notice {
                            Mark::Status(status) => (status.enqueued, Some(status.index)),
                            Mark::Signal(_) | Mark::Event(_) => (stream_log::now(), None),
                        };
                        let before = lane.reads.front().map(|r| r.0).into_iter().chain(lane.running.first().copied()).min();
                        name((id, seq, Stage::Unwritten), stream_log::now().saturating_sub(enqueued), &|age| {
                            tracing::warn!(
                                queue = id,
                                seq,
                                ms = age,
                                index = ?index,
                                held_by = before,
                                unstarted = lane.reads.len(),
                                running = lane.running.len(),
                                "dstorage stuck: a status entry not written, earlier reads not done"
                            )
                        });
                    }
                }
                for (&(id, seq), read) in &lanes.running_since {
                    name((id, seq, Stage::Running), ms(Some(read.since)), &|age| {
                        tracing::warn!(
                            queue = id,
                            seq,
                            ms = age,
                            file = read.file.as_str(),
                            offset = read.offset,
                            source = read.source,
                            destination = read.destination,
                            options = format_args!("{:x}", read.options),
                            "dstorage stuck: a read running"
                        )
                    });
                }
                drop(lanes);
                named.retain(|key, since| {
                    let still = seen.contains(key);
                    if !still {
                        let stage = match key.2 {
                            Stage::Unsubmitted => "not submitted",
                            Stage::Unstarted => "not started",
                            Stage::Running => "running",
                            Stage::Unwritten => "status not written",
                        };
                        tracing::warn!(queue = key.0, seq = key.1, ms = since.elapsed().as_millis() as u64, stage, "dstorage stuck: moved on");
                    }
                    still
                });
            }
        });
    }
}

/// The streaming log (`DARNER_DSTORAGE_LOG=<file>`): a line for every
/// request (`R`: queue, number, file, offset, source bytes, destination
/// bytes, options, when enqueued, submitted, started, done, result, zlib
/// intermediate bytes: the last appended later, for `darner repack`'s store
/// key; readers accept lines without it), every
/// status entry written (`S`: array, number, when enqueued, when written),
/// the title's first look at it after (`P`: array, when written, when
/// seen), every file opened (`F`), and each second what the title's mapping
/// calls cost (`M`, `xmem::map_costs`). Times are milliseconds since the
/// Unix epoch.
pub(crate) mod stream_log {
    use super::*;
    use std::io::Write;

    type Log = Mutex<std::io::BufWriter<std::fs::File>>;

    fn log() -> Option<&'static Log> {
        static LOG: OnceLock<Option<Log>> = OnceLock::new();
        LOG.get_or_init(|| {
            let path = std::env::var_os("DARNER_DSTORAGE_LOG")?;
            let file = std::fs::File::create(&path).ok()?;
            std::thread::spawn(|| {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    if let Some(costs) = super::super::xmem::map_costs() {
                        line(format_args!("M\t{}\t{costs}", now()));
                    }
                    if let Some(log) = log() {
                        let _ = log.lock().unwrap_or_else(|e| e.into_inner()).flush();
                    }
                }
            });
            Some(Mutex::new(std::io::BufWriter::with_capacity(1 << 20, file)))
        })
        .as_ref()
    }

    pub(crate) fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("DARNER_DSTORAGE_LOG").is_some())
    }

    /// Milliseconds since the Unix epoch.
    pub(super) fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |t| t.as_millis() as u64)
    }

    pub(super) fn line(text: std::fmt::Arguments) {
        if let Some(log) = log() {
            let _ = writeln!(log.lock().unwrap_or_else(|e| e.into_inner()), "{text}");
        }
    }

    pub(super) fn request(job: &Job, started: std::time::Instant, result: &Result<(), HRESULT>) {
        if !on() {
            return;
        }
        let now = now();
        let ago = |t: Option<std::time::Instant>| now - t.map_or(0, |t| t.elapsed().as_millis() as u64);
        let r = &job.request;
        line(format_args!(
            "R\t{}\t{}\t{:x}\t{}\t{}\t{}\t{:x}\t{}\t{}\t{}\t{now}\t{:x}\t{}",
            job.lane,
            job.seq,
            r.source as usize,
            r.offset,
            r.source_size,
            r.destination_size,
            r.options,
            ago(job.note.enqueued),
            ago(job.note.submitted),
            ago(Some(started)),
            result.err().unwrap_or(0),
            r.intermediate_size
        ));
    }
}

/// How many workers unpack where they share the frame's `processors`: a
/// quarter of them, 2 at least and 8 at most.
///
/// When the camera turns the title asks for the textures of what comes into
/// view, some hundreds of requests a second, and every worker unpacks at
/// once. Each takes the guards' lock (`darner_gpu`'s `watch`) for the pages
/// it writes, as the threads a frame waits for do for every refresh; with as
/// many workers as processors, below normal priority, one of them loses its
/// processor with the lock held. Driving in traffic on a Ryzen 7 9800X3D
/// with an RTX 4090, the camera swung round six times for ten seconds
/// (release builds, 2560x1440, DLSS Quality, no frame generation). In three
/// timelines of such swings (a tree of 2026-11-29, 16 workers) the workers
/// stood 1.0 to 1.6 s of 7 s waiting for that lock among themselves, and the
/// long frames' chains held 10.5 ms more of a request and 4.5 ms more of
/// "woken, not running yet" than the others'.
///
/// On e1251c31 (2026-12-01), in the swings, 16 workers at priority -1 against
/// 4 at 0, two runs of each: 31.2 and 25.9 % of the frames over 60 ms against
/// 19.5 and 21.3 %, the slowest hundredth 7.3 and 7.9 against 9.0 and 8.7
/// frames a second. With the presents shown at an even pace as well (pull
/// request 4635; two runs against four): 4.7 and 3.6 % against 2.0 to 2.6 %,
/// the slowest hundredth 9.6 and 9.5 against 10.3 to 11.4 frames a second,
/// 42.6 against 40.8 ms a frame in the mean. The frame rate with the camera
/// still was the same.
///
/// What it costs: less comes through while the camera turns, 6.7 against
/// 9.8 MB of textures made ready for the card a frame in the mean of those
/// runs, so what comes into view takes that much longer to sharpen. With 2
/// workers it was 1.8 MB; with 8 the frames were as with 4.
fn shared_workers(processors: usize) -> usize {
    if processors < 4 {
        (processors / 4).min(processors.saturating_sub(2).max(1)).clamp(1, 8)
    } else {
        (processors / 4).min(processors.saturating_sub(2)).clamp(2, 8)
    }
}

/// `DARNER_PORTED_WORKERS=1` (off by default): the port source's workers, as many as the
/// processors (`DARNER_DSTORAGE_WORKERS` at most 64), at normal priority
/// unless `DARNER_DSTORAGE_PRIORITY` says, and not kept off the frame's
/// cores.
fn ported_workers() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("DARNER_PORTED_WORKERS").is_ok_and(|v| v.trim() == "1"))
}

/// Requests waiting for a worker and running, over every queue (the port source's
/// diagnostics report, [`stats`]).
#[cfg(feature = "diagnostics")]
fn depth_now() -> (usize, usize) {
    let Some(scheduler) = scheduler() else {
        return (0, 0);
    };
    let lanes = scheduler.lock();
    lanes
        .lanes
        .values()
        .fold((0, 0), |(w, r), l| (w + l.reads.len(), r + l.running.len()))
}

/// A worker: runs the next read of the most deserving queue.
fn work(scheduler: &'static Scheduler) {
    let mut lanes = scheduler.lock();
    loop {
        let Some(mut job) = lanes.start() else {
            lanes = scheduler.work.wait(lanes).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        drop(lanes);
        stats::started(job.queued);
        let started = std::time::Instant::now();
        let traced = Traced::start(&job);
        let reading = darner_gpu::timeline::span("streaming: a request");
        // Decode and landing apart, by kind (`DARNER_STREAM_STAGES`).
        let stages = darner_gpu::stagetimes::request(job.note.enqueued, started);
        // With `staging_next`, the staging goes back once the source is
        // read; the rest of the request still runs on this worker.
        let (staging, mut released) = (job.staging, false);
        let into = job.into.take();
        let served = execute_into(&job.request, into.as_ref(), || {
            if staging > 0 && staging_next() {
                let mut lanes = scheduler.lock();
                lanes.staged -= staging;
                if std::mem::take(&mut lanes.starved) {
                    scheduler.work.notify_all();
                }
                released = true;
            }
        });
        if released {
            job.staging = 0;
        }
        // From the port source: a read into a mip handle's transient buffer has its
        // bytes in (or failed): the buffer it completes is detiled and its
        // copy queued here, before the status entry after it is written, and
        // its hold on the buffer's memory goes with it.
        if let Some(into) = into {
            darner_gpu::mips::landed(into, served.is_ok());
        }
        stats::finished(&job.request, *served.as_ref().unwrap_or(&Served::Failed));
        let result = served.map(drop);
        reading.end();
        if let Some(stages) = stages {
            let r = &job.request;
            let kind = darner_gpu::stagetimes::kind(r.options & BCPACK != 0, r.options & ZLIB != 0);
            let out = if r.options & (ZLIB | BCPACK) == 0 { r.source_size } else { r.destination_size };
            stages.end(kind, u64::from(out), result.is_ok());
        }
        walls_request(&job.request, &result, started);
        stream_log::request(&job, started, &result);
        if let Some(traced) = traced {
            traced.end(&job, &result);
        }
        lanes = scheduler.lock();
        lanes.count(&job, started);
        lanes.finish(job, result);
        if std::mem::take(&mut lanes.starved) {
            scheduler.work.notify_all();
        }
        scheduler.finished.notify_all();
    }
}

impl Lanes {
    /// Counts a finished request; every 5 s a debug line sums them up.
    fn count(&mut self, job: &Job, started: std::time::Instant) {
        let elapsed_now = started.elapsed();
        if job.request.options & MEMORY_SOURCE == 0 {
            self.adaptive.observe(elapsed_now.as_secs_f64() * 1e6);
        }
        let (requests, bytes, busy) = &mut self.done;
        *requests += 1;
        *bytes += u64::from(job.request.destination_size);
        *busy += elapsed_now;
        if job.request.options & BCPACK != 0 {
            self.bcpack.0 += u64::from(job.request.destination_size);
            self.bcpack.1 += elapsed_now;
        }
        let since = *self.since.get_or_insert(started);
        let elapsed = since.elapsed();
        if elapsed.as_secs() >= 5 {
            let waiting: usize = self.lanes.values().map(|l| l.reads.len()).sum();
            let reading = READING.swap(0, Ordering::Relaxed) as f64 / 1e9;
            let native_attempts = NATIVE_READ_ATTEMPTS.load(Ordering::Relaxed);
            if native_attempts != 0 {
                static REPORT_TICKS: AtomicU64 = AtomicU64::new(0);
                if REPORT_TICKS.fetch_add(1, Ordering::Relaxed).is_multiple_of(12) {
                    tracing::info!(native_staging_attempts_total = native_attempts,
                        native_staging_successes_total = NATIVE_READ_SUCCESSES.load(Ordering::Relaxed),
                        native_staging_fallbacks_total = NATIVE_READ_FALLBACKS.load(Ordering::Relaxed),
                        native_staging_busy_total = NATIVE_READ_BUSY.load(Ordering::Relaxed),
                        native_staging_timeouts_total = NATIVE_READ_TIMEOUTS.load(Ordering::Relaxed),
                        native_staging_aborts_total = NATIVE_READ_ABORTS.load(Ordering::Relaxed),
                        native_staging_errors_total = NATIVE_READ_ERRORS.load(Ordering::Relaxed),
                        guest_win32_reads_total = GUEST_WIN32_READS.load(Ordering::Relaxed),
                        "dstorage: native bridge counters");
                }
            }
            tracing::debug!(
                requests = *requests,
                mb_per_s = format_args!("{:.1}", *bytes as f64 / elapsed.as_secs_f64() / 1e6),
                busy_workers = format_args!("{:.2}", busy.as_secs_f64() / elapsed.as_secs_f64()),
                reading_workers = format_args!("{:.2}", reading / elapsed.as_secs_f64()),
                staging_waits = std::mem::take(&mut self.refused),
                native_staging_attempts_total = NATIVE_READ_ATTEMPTS.load(Ordering::Relaxed),
                native_staging_successes_total = NATIVE_READ_SUCCESSES.load(Ordering::Relaxed),
                native_staging_fallbacks_total = NATIVE_READ_FALLBACKS.load(Ordering::Relaxed),
                        native_staging_busy_total = NATIVE_READ_BUSY.load(Ordering::Relaxed),
                        native_staging_timeouts_total = NATIVE_READ_TIMEOUTS.load(Ordering::Relaxed),
                        native_staging_aborts_total = NATIVE_READ_ABORTS.load(Ordering::Relaxed),
                        native_staging_errors_total = NATIVE_READ_ERRORS.load(Ordering::Relaxed),
                guest_win32_reads_total = GUEST_WIN32_READS.load(Ordering::Relaxed),
                bcpack_mb = self.bcpack.0 / 1_000_000,
                bcpack_workers = format_args!("{:.2}", self.bcpack.1.as_secs_f64() / elapsed.as_secs_f64()),
                waiting,
                destinations = DESTINED_NOW.load(Ordering::Relaxed),
                destinations_most = DESTINED_MOST.load(Ordering::Relaxed),
                destinations_stray = DESTINED_STRAY.load(Ordering::Relaxed),
                inflate_libdeflate_total = inflate_fast::DONE.load(Ordering::Relaxed),
                inflate_fallbacks_total = inflate_fast::FELL_BACK.load(Ordering::Relaxed),
                "dstorage: last {:.1} s",
                elapsed.as_secs_f64()
            );
            side::report(elapsed.as_secs_f64());
            inflate_fast::report(elapsed.as_secs_f64());
            self.done = Default::default();
            self.bcpack = Default::default();
            self.since = None;
        }
    }

    /// Starts the next read of the class with the least virtual time, from
    /// its lane that has started the fewest bytes, if the staging buffer
    /// has room for it (or nothing else holds any). With [`hol_bypass`], a
    /// head that has no room lets up to [`MAX_HOL_BYPASS`] heads of other
    /// lanes that fit start before it, then starts wait until staging has
    /// drained for it (ported from the port source).
    fn start(&mut self) -> Option<Job> {
        let in_flight_limit = self.adaptive.limit();
        if self.running_count > 0 && self.running_count >= in_flight_limit {
            self.starved = true;
            return None;
        }
        if let Some(blocked) = self.blocked {
            let still_front = self
                .lanes
                .get(&blocked.lane)
                .and_then(|l| l.reads.front())
                .is_some_and(|(seq, _)| *seq == blocked.seq);
            if !still_front {
                self.blocked = None;
            }
        }
        let (_, winner, winner_seq) = self
            .lanes
            .iter()
            .filter_map(|(&id, l)| {
                let seq = l.reads.front()?.0;
                Some(((self.clock[l.class], l.class, l.clock, seq), id, seq))
            })
            .min()?;
        let id = if self.fits(winner) {
            if self.blocked.is_some_and(|b| b.seq == winner_seq) {
                self.blocked = None;
            }
            winner
        } else {
            // Bypasses already counted carry over to a new blocked head while
            // staging is held, so alternating heads cannot starve.
            let bypasses = self.blocked.map_or(0, |b| b.bypasses);
            if self.blocked.is_none_or(|b| b.seq != winner_seq) {
                self.blocked = Some(Blocked { lane: winner, seq: winner_seq, bypasses });
            }
            let other = if self.bypass && bypasses < MAX_HOL_BYPASS { self.fitting() } else { None };
            let Some(other) = other else {
                self.starved = true;
                self.refused += 1;
                stats::refused();
                return None;
            };
            if let Some(blocked) = &mut self.blocked {
                blocked.bypasses += 1;
            }
            // The head left behind is tried again at the next finish.
            self.starved = true;
            other
        };
        let lane = self.lanes.get_mut(&id)?;
        let class = lane.class;
        let (seq, Read { request, note, file, destined, into, queued }) = lane.reads.pop_front()?;
        let staging = staging_bytes(&request);
        lane.running.insert(seq);
        self.running_count += 1;
        if stuck::on() {
            self.running_since.insert((id, seq), stuck::Started::new(&request));
        }
        self.staged += staging;
        let size = u64::from(request.destination_size.max(request.source_size)).max(1);
        self.now = self.clock[class];
        self.clock[class] += size * COST[class];
        self.lane_now[class] = lane.clock;
        lane.clock += size;
        Some(Job {
            lane: id,
            seq,
            request,
            note,
            file,
            destined,
            staging,
            into,
            queued,
        })
    }

    /// Whether a lane's head read has room in staging.
    fn fits(&self, id: u64) -> bool {
        let Some((_, read)) = self.lanes.get(&id).and_then(|l| l.reads.front()) else {
            return false;
        };
        self.staged == 0 || self.staged + staging_bytes(&read.request) <= self.staging
    }

    /// The lane `start` would pick among those whose head fits.
    fn fitting(&self) -> Option<u64> {
        self.lanes
            .iter()
            .filter_map(|(&id, l)| Some(((self.clock[l.class], l.class, l.clock, l.reads.front()?.0), id)))
            .filter(|&(_, id)| self.fits(id))
            .min()
            .map(|(_, id)| id)
    }

    fn finish(&mut self, job: Job, result: Result<(), HRESULT>) {
        let Job {
            lane: id,
            seq,
            request,
            file,
            destined,
            staging,
            ..
        } = job;
        let error = result
            .err()
            .map(|hr| (hr, Box::new(ErrorRecord::of(&request, hr))));
        // Release the file, and the destination's entry (landed or failed),
        // before publishing completion, signalling the error event, or waking
        // close.
        drop(file);
        // And the destination, before a status can tell the title the bytes
        // have landed.
        drop(destined);
        self.running_since.remove(&(id, seq));
        self.running_count = self.running_count.saturating_sub(1);
        self.staged -= staging;
        if let Some(lane) = self.lanes.get_mut(&id) {
            lane.running.remove(&seq);
            if let Some((hr, record)) = error {
                lane.failures.insert(seq, hr);
                lane.failed(seq, record);
            }
            lane.flush();
        }
    }

    /// Moves a queue's enqueued commands to the workers; `early` when the
    /// title has not asked for it ([`queue`]).
    fn submit(&mut self, id: u64, early: bool) {
        let Some(class) = self.lanes.get(&id).map(|l| l.class) else {
            return;
        };
        // A class that had nothing waiting starts from now, not from the
        // credit it left behind.
        if !self
            .lanes
            .values()
            .any(|l| l.class == class && !l.reads.is_empty())
        {
            self.clock[class] = self.clock[class].max(self.now);
        }
        let Some(lane) = self.lanes.get_mut(&id) else {
            return;
        };
        if lane.reads.is_empty() {
            lane.clock = lane.clock.max(self.lane_now[class]);
        }
        trace_batch(id, &lane.unsubmitted, early);
        let now = Stamp::now();
        let Lane { unsubmitted, reads, statuses, .. } = lane;
        for command in unsubmitted.drain(..) {
            let seq = self.next_seq;
            self.next_seq += 1;
            match command {
                Command::Read(mut read) => {
                    read.note.submitted(&read.request, early);
                    read.queued = now;
                    reads.push_back((seq, read));
                }
                Command::Status(mut status) => {
                    status.submitted = now;
                    statuses.push_back((seq, Mark::Status(status)));
                }
                Command::Signal(signal) => statuses.push_back((seq, Mark::Signal(signal))),
                Command::Event(event) => statuses.push_back((seq, Mark::Event(event))),
            }
        }
        if unsubmitted.capacity() > 4096 {
            unsubmitted.shrink_to(1024);
        }
        lane.flush();
        stats::depth(self.lanes.values().map(|l| l.reads.len()).sum());
    }
}

impl Lane {
    fn new(priority: i8, capacity: u16) -> Lane {
        Lane {
            class: priority.clamp(-1, 1).wrapping_add(1) as usize,
            capacity: usize::from(capacity),
            clock: 0,
            unsubmitted: Vec::new(),
            reads: VecDeque::new(),
            statuses: VecDeque::new(),
            running: BTreeSet::new(),
            failures: BTreeMap::new(),
            error_event: 0,
            errors: (0, None),
            closed: false,
            auto_submit: false,
        }
    }

    /// Counts a failed request for the error record, keeps it if it was
    /// enqueued before the first one kept, and sets the error event.
    /// Nothing is cancelled here (`cancel_with_tag`), so no cancelled
    /// request is counted.
    fn failed(&mut self, seq: u64, record: Box<ErrorRecord>) {
        let (count, first) = &mut self.errors;
        *count = count.saturating_add(1);
        if first.as_ref().is_none_or(|(first_seq, _)| seq < *first_seq) {
            *first = Some((seq, record));
        }
        if self.error_event != 0 {
            // SAFETY: the queue's event, open while its lane is.
            unsafe { SetEvent(self.error_event as HANDLE) };
        }
    }

    /// Requests and status entries held, submitted or not.
    fn entries(&self) -> usize {
        self.unsubmitted.len() + self.reads.len() + self.statuses.len() + self.running.len()
    }

    /// Reaches the marks whose earlier reads have all finished: writes
    /// status entries, signals fences, sets events.
    fn flush(&mut self) {
        while let Some(&(seq, _)) = self.statuses.front() {
            let waiting = self.reads.front().map(|r| r.0);
            if waiting.into_iter().chain(self.running.first().copied()).any(|s| s < seq) {
                return;
            }
            let Some((_, mark)) = self.statuses.pop_front() else {
                return;
            };
            let status = match mark {
                Mark::Status(status) => status,
                Mark::Signal(signal) => {
                    signal_later(signal);
                    continue;
                }
                Mark::Event(event) => {
                    // SAFETY: an event handle the title passed and keeps open.
                    unsafe { SetEvent(event as HANDLE) };
                    continue;
                }
            };
            let later = self.failures.split_off(&seq);
            let first = std::mem::replace(&mut self.failures, later)
                .into_values()
                .next();
            if stream_log::on() {
                let at = stream_log::now();
                stream_log::line(format_args!("S\t{:x}\t{seq}\t{}\t{at}", status.array as usize, status.enqueued));
                status.written().store(at, Ordering::Relaxed);
            }
            status
                .entry()
                .store(first.unwrap_or(S_OK), Ordering::Release);
            stats::status_written(status.submitted);
            if poll_wait() > 0 {
                wake_pollers();
            }
        }
    }
}

/// Staging bytes a request holds while it runs: what it buffers between
/// the file and the destination. Raw reads go straight to their
/// destination, memory sources need none (as on the console). zlib before
/// BCPack also holds the inflated source beside the input, from a file or
/// from memory. Ported from the port source (adapted: our
/// plain file reads have no bounce buffer, so they still count nothing).
fn staging_bytes(request: &Request) -> u64 {
    if ported_staging_charge() {
        return ported_staging_bytes(request);
    }
    let buffered = request.options & (ZLIB | BCPACK | PAGE_DESTINATION) != 0;
    let file = buffered && request.options & MEMORY_SOURCE == 0;
    let two_stages = request.options & ZLIB != 0 && request.options & BCPACK != 0;
    u64::from(file) * u64::from(request.source_size) + u64::from(two_stages) * u64::from(request.intermediate_size)
}

/// `DARNER_PORTED_STAGING_CHARGE=1` (off by default): staging charged the
/// The port source way ([`ported_staging_bytes`]).
fn ported_staging_charge() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("DARNER_PORTED_STAGING_CHARGE").is_ok_and(|v| v.trim() == "1"))
}

/// The port source's staging charge: a plain file read holds its source too (the port source
/// reads it beside its destination, [`ported_plain_beside`]), and zlib before
/// BCPack also holds the inflated source alongside the input, whatever the
/// source.
fn ported_staging_bytes(request: &Request) -> u64 {
    let file = request.options & MEMORY_SOURCE == 0;
    let two_stages = request.options & ZLIB != 0 && request.options & BCPACK != 0;
    u64::from(file) * u64::from(request.source_size) + u64::from(two_stages) * u64::from(request.intermediate_size)
}

/// Ends a queue: what was not started is dropped, and this waits for the
/// reads already running (they write title memory).
fn close_lane(id: u64) {
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        return;
    };
    lane.closed = true;
    lane.unsubmitted.clear();
    lane.reads.clear();
    lane.statuses.clear(); // releases their arrays and fences
    while lanes.lanes.get(&id).is_some_and(|l| !l.running.is_empty()) {
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    lanes.lanes.remove(&id);
    scheduler.finished.notify_all();
}

/// A read request as the title builds it, 0x48 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct Request {
    options: u64,
    /// An address, or with `PAGE_DESTINATION` an array of 64 KiB page
    /// numbers.
    destination: *mut c_void,
    /// With `PAGE_DESTINATION`, the low 16 bits are where in the first page
    /// the destination starts.
    page_offset: u64,
    destination_size: u32,
    /// Our file object, or with `MEMORY_SOURCE` an address.
    source: *const c_void,
    offset: u64,
    source_size: u32,
    /// Compressed size between two decompression stages; unused here.
    intermediate_size: u32,
    /// Matched by cancellation; the title leaves it 0.
    tag: u64,
    name: *const c_char,
}

// Request options.
/// Inflate zlib (RFC 1950) data.
const ZLIB: u64 = 1;
/// Bits 1-4: decode BCPack data of this BC format number (0: none).
const BCPACK: u64 = 0xf << 1;
const PAGE_DESTINATION: u64 = 1 << 21;
const MEMORY_SOURCE: u64 = 1 << 22;
// Bits 5-20 select a further transform, bit 23 a source in physical pages;
// The title's packages need neither, so requests with them fail.

const PAGE: usize = 64 * 1024;

enum Command {
    Read(Read),
    Status(Status),
    Signal(Signal),
    /// `EnqueueSetEvent`: an event handle, as an integer.
    Event(usize),
}

/// What a queue does once every read enqueued before it has finished.
enum Mark {
    Status(Status),
    Signal(Signal),
    Event(usize),
}

/// `EnqueueSignal`: a fence (`ID3D12Fence`) to set to a value, held with a
/// reference until then.
struct Signal {
    fence: *mut c_void,
    value: u64,
}

impl Signal {
    /// `ID3D12Fence` slots: `AddRef`, `Release`, `Signal`.
    const ADD_REF: usize = 0x08;
    const RELEASE: usize = 0x10;
    const SIGNAL: usize = 0x50;

    /// The method at `offset` in the fence's table.
    fn method(&self, offset: usize) -> *const () {
        // SAFETY: a COM object the title passed, its table first.
        unsafe { *(*self.fence.cast::<*const *const ()>()).byte_add(offset) }
    }

    fn new(fence: *mut c_void, value: u64) -> Signal {
        let signal = Signal { fence, value };
        // SAFETY: `AddRef` has this signature.
        let add_ref: extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(signal.method(Self::ADD_REF)) };
        add_ref(fence);
        signal
    }

    fn fire(&self) {
        // SAFETY: `Signal` has this signature.
        let signal: extern "system" fn(*mut c_void, u64) -> HRESULT =
            unsafe { std::mem::transmute(self.method(Self::SIGNAL)) };
        let hr = signal(self.fence, self.value);
        if hr < 0 {
            tracing::warn!(hr = format_args!("{:#010x}", hr as u32), "dstorage: a fence signal failed");
        }
    }
}

// SAFETY: the fence is a COM object, which D3D12 lets any thread call.
unsafe impl Send for Signal {}

/// Fences are signalled on a thread of ours, in the order their turns come,
/// not under the scheduler's lock: a signal runs what GPU queues held behind
/// the fence.
fn signal_later(signal: Signal) {
    static LINE: OnceLock<std::sync::mpsc::Sender<Signal>> = OnceLock::new();
    let line = LINE.get_or_init(|| {
        let (line, signals) = std::sync::mpsc::channel::<Signal>();
        let _ = std::thread::Builder::new().name("dstorage signals".into()).spawn(move || {
            for signal in signals {
                // The reference goes with `signal`, once it has fired.
                signal.fire();
            }
        });
        line
    });
    // Without the thread the signal is dropped, and its reference with it.
    let _ = line.send(signal);
}

impl Drop for Signal {
    fn drop(&mut self) {
        // SAFETY: `Release` has this signature; ours since `new`.
        let release: extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(self.method(Self::RELEASE)) };
        release(self.fence);
    }
}

/// Owns a COM reference to a file-backed request's `Instance<File>` until the
/// queued or running read drops.
struct HeldFile(Option<NonNull<Instance<File>>>);

impl HeldFile {
    fn new(request: &Request) -> Self {
        let file = if request.options & MEMORY_SOURCE == 0 {
            NonNull::new(request.source.cast_mut().cast::<Instance<File>>())
        } else {
            None
        };
        if let Some(file) = file {
            add_ref_instance(file.as_ptr());
        }
        Self(file)
    }
}

impl Drop for HeldFile {
    fn drop(&mut self) {
        if let Some(file) = self.0 {
            release(file.as_ptr());
        }
    }
}

/// An enqueued request, and what the trace knows of it. Owns a reference to
/// its file, and its destination's entry in [`DESTINATIONS`], until the read
/// finishes or is dropped.
struct Read {
    request: Request,
    note: Note,
    file: HeldFile,
    destined: Destined,
    /// From the port source: where its address destination lies, asked at its enqueue
    /// (`darner_gpu::mips::destination`; none for page destinations). One
    /// in a mip handle's transient buffer holds the buffer's memory until
    /// the request has run (`darner_gpu::mips::landed`) or is dropped unrun.
    into: Option<Destination>,
    /// When it was enqueued, then submitted ([`stats`]).
    queued: Stamp,
}

impl Read {
    fn new(request: Request, note: Note) -> Self {
        let file = HeldFile::new(&request);
        let destined = Destined::new(&request);
        // Where an address destination lies (the port source's
        // `darner_gpu::mips::destination`): title memory but with the mip
        // streaming replacements placed.
        let into = (request.options & PAGE_DESTINATION == 0).then(|| {
            if darner_gpu::mips::installed() {
                darner_gpu::mips::destination(request.destination as usize, request.destination_size as usize)
            } else {
                Destination::Title
            }
        });
        Self {
            request,
            note,
            file,
            destined,
            into,
            queued: Stamp::now(),
        }
    }
}

/// The streaming trace (`DARNER_DSTORAGE_TRACE`): 0 or unset: off; 1: a
/// line for every batch, and for every request whose page list, or whose
/// pages' mapping, changed when it should not have, or whose bytes another
/// running request writes too; 2: a line for every request.
fn trace() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("DARNER_DSTORAGE_TRACE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
    })
}

/// When a request was enqueued and submitted, and what its page list held
/// then (a hash; 0 without a list). Only filled in for the trace, but for
/// `early`.
#[derive(Clone, Copy, Default)]
struct Note {
    enqueued: Option<std::time::Instant>,
    at_enqueue: u64,
    submitted: Option<std::time::Instant>,
    at_submit: u64,
    /// Started before the title's submit.
    early: bool,
}

impl Note {
    fn enqueued(request: &Request) -> Note {
        match trace() {
            0 if stream_log::on() || stuck::on() || darner_gpu::stagetimes::on() => Note { enqueued: Some(std::time::Instant::now()), ..Note::default() },
            0 => Note::default(),
            _ => Note {
                enqueued: Some(std::time::Instant::now()),
                at_enqueue: list_hash(request),
                ..Note::default()
            },
        }
    }

    fn submitted(&mut self, request: &Request, early: bool) {
        self.early = early;
        if trace() > 0 || stream_log::on() || stuck::on() {
            self.submitted = Some(std::time::Instant::now());
        }
        if trace() > 0 {
            self.at_submit = list_hash(request);
        }
    }
}

/// A hash of the page numbers a request's list holds now; 0 without one.
fn list_hash(request: &Request) -> u64 {
    list_of(request).map_or(0, |pages| {
        // FNV-1a; never 0.
        pages.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &p| (h ^ p as u64).wrapping_mul(0x100_0000_01b3)) | 1
    })
}

/// The page numbers a request's list holds now.
fn list_of(request: &Request) -> Option<Vec<usize>> {
    (request.options & PAGE_DESTINATION != 0 && !request.destination.is_null()).then(|| {
        let (offset, len) = Traced::bytes(request);
        read_list(request.destination.cast(), offset, len)
    })
}

/// The trace's line for a batch: how much of it goes to pages, and how many
/// of those lists the title filled in since it enqueued them (its protocol:
/// most of them; a batch started `early` runs on what they held before).
fn trace_batch(queue: u64, commands: &[Command], early: bool) {
    if trace() == 0 {
        return;
    }
    let reads = || {
        commands.iter().filter_map(|c| match c {
            Command::Read(read) => Some(read),
            Command::Status(_) | Command::Signal(_) | Command::Event(_) => None,
        })
    };
    let (mut to_pages, mut filled, mut empty) = (0, 0, 0);
    for read in reads().filter(|r| r.request.options & PAGE_DESTINATION != 0) {
        to_pages += 1;
        filled += usize::from(list_hash(&read.request) != read.note.at_enqueue);
        empty += usize::from(list_of(&read.request).is_some_and(|l| l.contains(&0)));
    }
    tracing::info!(
        queue,
        early,
        commands = commands.len(),
        to_pages,
        lists_filled_since_enqueued = filled,
        lists_not_filled = empty,
        oldest_ms = reads().next().and_then(|r| r.note.enqueued).map_or(0, |t| t.elapsed().as_millis() as u64),
        "dstorage trace: a batch"
    );
}

/// The bytes of pages that running requests write, for the trace: by page
/// number, the request and its bytes in the page.
type Writers = HashMap<usize, Vec<(u64, usize, usize)>>;
static WRITERS: Mutex<Option<Writers>> = Mutex::new(None);

/// A running request in the trace.
struct Traced {
    pages: Vec<usize>,
    at_start: u64,
    shown: Vec<(usize, usize)>,
}

impl Traced {
    fn start(job: &Job) -> Option<Traced> {
        if trace() == 0 {
            return None;
        }
        let at_start = list_hash(&job.request);
        let pages = list_of(&job.request).unwrap_or_default();
        let (offset, len) = Traced::bytes(&job.request);
        {
            let mut writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
            let writers = writers.get_or_insert_with(Writers::default);
            for (i, &page) in pages.iter().enumerate().filter(|(_, p)| **p != 0) {
                let from = offset.max(i * PAGE) - i * PAGE;
                let to = (offset + len).min((i + 1) * PAGE) - i * PAGE;
                let others = writers.entry(page).or_default();
                for &(other, a, b) in others.iter().filter(|&&(_, a, b)| a < to && from < b) {
                    tracing::warn!(
                        page,
                        from,
                        to,
                        seq = job.seq,
                        other,
                        other_from = a,
                        other_to = b,
                        "dstorage trace: two running requests write the same bytes of a page"
                    );
                }
                others.push((job.seq, from, to));
            }
        }
        let shown = super::xmem::pages_shown(&pages, offset, len);
        Some(Traced { pages, at_start, shown })
    }

    /// Where in its first page a request's destination starts, and its size.
    fn bytes(request: &Request) -> (usize, usize) {
        ((request.page_offset & 0xffff) as usize, request.destination_size as usize)
    }

    fn end(self, job: &Job, result: &Result<(), HRESULT>) {
        let (offset, len) = Traced::bytes(&job.request);
        let at_end = list_hash(&job.request);
        let moved = super::xmem::pages_shown(&self.pages, offset, len) != self.shown;
        {
            let mut writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
            let writers = writers.get_or_insert_with(Writers::default);
            for page in &self.pages {
                if let Some(others) = writers.get_mut(page) {
                    others.retain(|w| w.0 != job.seq);
                    if others.is_empty() {
                        writers.remove(page);
                    }
                }
            }
        }
        let note = &job.note;
        // A request of the title's submit: its list is filled in by then,
        // and stays.
        let late = note.at_submit != self.at_start || self.at_start != at_end;
        if trace() < 2 && !late && !moved && !note.early && result.is_ok() {
            return;
        }
        let since = |t: Option<std::time::Instant>| t.map_or(0, |t| t.elapsed().as_millis() as u64);
        tracing::info!(
            seq = job.seq,
            queue = job.lane,
            early = note.early,
            list = format_args!("{:p}", job.request.destination),
            page_offset = job.request.page_offset,
            size = len,
            enqueued_ms_ago = since(note.enqueued),
            submitted_ms_ago = since(note.submitted),
            at_enqueue = format_args!("{:016x}", note.at_enqueue),
            at_submit = format_args!("{:016x}", note.at_submit),
            at_start = format_args!("{:016x}", self.at_start),
            at_end = format_args!("{at_end:016x}"),
            list_changed_late = late,
            mapping_changed = moved,
            first_page = self.pages.first().copied().unwrap_or(0),
            ok = result.is_ok(),
            "dstorage trace: a request"
        );
    }
}

/// A status entry to write, holding a reference on its array.
struct Status {
    array: Array,
    index: u32,
    /// For the log.
    enqueued: u64,
    /// When the title submitted it ([`stats`]).
    submitted: Stamp,
}

impl Drop for Status {
    fn drop(&mut self) {
        release(self.array);
    }
}

impl Status {
    fn entry(&self) -> &AtomicI32 {
        // SAFETY: we hold a reference; the index was checked when enqueued.
        &unsafe { &*self.array }.state.entries[self.index as usize]
    }

    fn written(&self) -> &AtomicU64 {
        // SAFETY: as above.
        &unsafe { &*self.array }.state.written[self.index as usize]
    }
}

extern "system" fn enqueue_request(this: QueueRef, request: *const Request) {
    // SAFETY: the title passes its request (null tolerated).
    let Some(&request) = (unsafe { request.as_ref() }) else {
        return;
    };
    let note = Note::enqueued(&request);
    queue(this, Command::Read(Read::new(request, note)));
}

extern "system" fn enqueue_status(this: QueueRef, array: Array, index: u32) {
    // SAFETY: the title passes an array we created (null tolerated).
    let Some(entries) = (unsafe { array.as_ref() }).map(|a| &a.state.entries) else {
        return;
    };
    let Some(entry) = entries.get(index as usize) else {
        tracing::warn!(index, "dstorage: status entry out of range");
        return;
    };
    entry.store(E_PENDING, Ordering::Release);
    add_ref_instance(array);
    let enqueued = stream_log::now();
    queue(this, Command::Status(Status { array, index, enqueued, submitted: Stamp::now() }));
}

/// Whether a queue submits itself once half of it is enqueued
/// (`DARNER_DSTORAGE_HALF=1`), as DirectStorage for the PC does and as ours
/// did. The title's batches (up to 4,095 requests, in queues of 4,159) hold
/// more than half now and then, and it maps the pages they go to and fills
/// in their page lists in its own submit, after it has enqueued them all
/// (image +0xe88f0: the batch's mapping list first, at +0xf2c470, which
/// writes the page lists at +0x55aa6a0; then the status entry; then our
/// submit). So 2,079 requests, three or four times a load, ran on lists of
/// page 0, or, worse, of the pages the addresses had shown before: their
/// data went into whatever those pages belonged to by then, and the pages it
/// was for stayed as they were.
fn half_submits() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_DSTORAGE_HALF").is_some_and(|v| v == "1"))
}

/// Adds a command to the queue; blocks while the queue is full. A queue
/// that is full of commands nobody submitted submits itself, since nothing
/// else could make room.
fn queue(this: QueueRef, command: Command) {
    // SAFETY: a queue we created and the title still holds.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let full = stuck::on().then(std::time::Instant::now);
    loop {
        let Some(lane) = lanes.lanes.get(&id).filter(|l| !l.closed) else {
            return; // closed: the command drops its reference
        };
        // One slot stays free, as the console's count of empty slots says.
        if lane.entries() + 1 < lane.capacity.max(2) {
            break;
        }
        if !lane.unsubmitted.is_empty() && lane.reads.is_empty() && lane.running.is_empty() {
            tracing::warn!(
                queue = id,
                commands = lane.unsubmitted.len(),
                "dstorage: a queue full of commands that are not submitted submits itself"
            );
            lanes.submit(id, true);
            scheduler.work.notify_all();
            continue;
        }
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    if let Some(ms) = full.map(|t| t.elapsed().as_millis() as u64).filter(|&ms| ms >= stuck::limit()) {
        tracing::warn!(queue = id, ms, "dstorage stuck: an enqueue waited for room in a full queue");
    }
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        return;
    };
    lane.unsubmitted.push(command);
    let auto = half_submits() || lane.auto_submit;
    if auto && lane.unsubmitted.len() >= (lane.capacity / 2).max(1) {
        lanes.submit(id, true);
        scheduler.work.notify_all();
    }
}

/// The title's submit, where its page lists become valid ([`half_submits`]):
/// the pages are mapped just before, also those under addresses without a
/// list (memory only the CPU sees).
extern "system" fn submit(this: QueueRef) {
    let _called = darner_gpu::timeline::span("the title's DirectStorage Submit");
    let _zone = darner_tracy::zone!("dstorage: the title submits");
    // SAFETY: as above.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let pending = lanes.lanes.get(&id).map_or(0, |l| l.unsubmitted.len());
    tracing::debug!(commands = pending, "dstorage: submit");
    lanes.submit(id, false);
    scheduler.work.notify_all();
}

/// Ends the queue whatever its reference count: what was not started never
/// completes, and this returns once the reads already running have
/// finished. The title calls this, not `Release`.
extern "system" fn close(this: QueueRef) {
    // SAFETY: as above.
    close_lane(unsafe { &*this }.state.id);
}

/// `EnqueueSignal`: sets the fence to `value` once every read enqueued
/// before has finished.
extern "system" fn enqueue_signal(this: QueueRef, fence: *mut c_void, value: u64) {
    if fence.is_null() {
        return;
    }
    queue(this, Command::Signal(Signal::new(fence, value)));
}

/// `EnqueueSetEvent`: sets the event once every read enqueued before has
/// finished.
extern "system" fn enqueue_set_event(this: QueueRef, event: HANDLE) {
    if event.is_null() {
        return;
    }
    queue(this, Command::Event(event as usize));
}

/// `CancelRequestsWithTag`.
extern "system" fn cancel_with_tag(this: QueueRef, mask: u64, value: u64) {
    if this.is_null() {
        return;
    }
    // SAFETY: a queue we created and the title still holds.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        return;
    };
    let before_unsubmitted = lane.unsubmitted.len();
    lane.unsubmitted.retain(|cmd| match cmd {
        Command::Read(r) => (r.request.tag & mask) != value,
        _ => true,
    });
    let mut cancelled = before_unsubmitted.saturating_sub(lane.unsubmitted.len());
    let before_reads = lane.reads.len();
    lane.reads.retain(|(_, r)| (r.request.tag & mask) != value);
    cancelled += before_reads.saturating_sub(lane.reads.len());
    if cancelled > 0 {
        lane.flush();
        stats::depth(lanes.lanes.values().map(|l| l.reads.len()).sum());
        scheduler.finished.notify_all();
        tracing::debug!(
            queue = id,
            cancelled,
            mask = format_args!("{mask:#x}"),
            value = format_args!("{value:#x}"),
            "dstorage: cancelled unstarted requests by tag"
        );
    }
}

/// `GetErrorEvent`: the queue's event, set when one of its requests fails
/// ([`Lane::failed`]). Whether it resets itself is not known;
/// ours stays set until the record is retrieved, so a title that waits on
/// it and then retrieves, or polls it, sees each failure once.
extern "system" fn error_event(this: QueueRef) -> HANDLE {
    // SAFETY: a queue we created and the title still holds.
    unsafe { &*this }.state.error_event as HANDLE
}

/// `RetrieveErrorRecord`: the failures since the last call, how many and
/// the first in enqueue order, then none again (the event reset).
extern "system" fn error_record(this: QueueRef, out: *mut ErrorRecord) {
    if out.is_null() {
        return;
    }
    // SAFETY: as above.
    let queue = &unsafe { &*this }.state;
    let (count, first) = scheduler()
        .and_then(|s| {
            let mut lanes = s.lock();
            let lane = lanes.lanes.get_mut(&queue.id)?;
            if lane.error_event != 0 {
                // SAFETY: the queue's own event; under the lock, so a failure
                // now sets it again.
                unsafe { ResetEvent(lane.error_event as HANDLE) };
            }
            Some(std::mem::take(&mut lane.errors))
        })
        .unwrap_or_default();
    let mut record = first.map_or_else(ErrorRecord::none, |(_, r)| *r);
    record.failure_count = count;
    if count > 0 {
        tracing::warn!(
            count,
            hr = format_args!("{:#010x}", record.hresult as u32),
            "dstorage: the title retrieves its queue's failures"
        );
    }
    // SAFETY: checked non-null; the title passes room for the record.
    unsafe { out.write_unaligned(record) };
}

/// The queue's description and room, as `Query`/`Query1` report them:
/// the empty slots (one stays free) and the entries until it submits itself
/// (when full, if its options turned that off).
fn queue_info(this: QueueRef) -> (QueueDesc, u16, u16) {
    // SAFETY: a queue we created and the title still holds.
    let queue = &unsafe { &*this }.state;
    let (mut empty, mut until) = (0, 0);
    if let Some(scheduler) = scheduler()
        && let Some(lane) = scheduler.lock().lanes.get(&queue.id)
    {
        empty = lane.capacity.max(2).saturating_sub(lane.entries() + 1);
        until = if lane.auto_submit || half_submits() {
            (lane.capacity / 2).max(1).saturating_sub(lane.unsubmitted.len())
        } else {
            empty + 1
        };
    }
    let clamp = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
    (queue.desc, clamp(empty), clamp(until))
}

/// `Query`: `DSTORAGE_QUEUE_INFO` (a `DSTORAGE_QUEUE_DESC`, then the two
/// counts at 0x18 and 0x1a).
extern "system" fn query(this: QueueRef, out: *mut u8) {
    if out.is_null() {
        return;
    }
    let (desc, empty, until) = queue_info(this);
    // SAFETY: the title passes room for the 0x20-byte structure.
    unsafe {
        out.cast::<u64>().write(desc.source_type);
        out.add(8).cast::<u16>().write(desc.capacity);
        out.add(10).cast::<i8>().write(desc.priority);
        out.add(16).cast::<*const c_char>().write(desc.name);
        out.add(0x18).cast::<u16>().write(empty);
        out.add(0x1a).cast::<u16>().write(until);
    }
}

/// `Query1`: `DSTORAGE_QUEUE_INFO1` (a `DSTORAGE_QUEUE_DESC1`, then the two
/// counts at 0x20 and 0x22).
extern "system" fn query1(this: QueueRef, out: *mut u8) {
    if out.is_null() {
        return;
    }
    let (desc, empty, until) = queue_info(this);
    // SAFETY: the title passes room for the 0x28-byte structure.
    unsafe {
        out.cast::<QueueDesc>().write_unaligned(desc);
        out.add(0x20).cast::<u16>().write(empty);
        out.add(0x22).cast::<u16>().write(until);
    }
}

/// A compressed block of a game file that does not decompress: said once per file as an
/// ERROR a player sees. In every log of 2026-12-03 it was the same file and offset in each of
/// one player's runs and never another player's (heybaby, HakeSingapura, PineapplefishManx,
/// verinq), and the game crashed or froze after it: a damaged copy of the file, not our
/// decoder.
fn damaged_file(path: &str, offset: u64) {
    static TOLD: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut told = TOLD.lock().unwrap_or_else(|e| e.into_inner());
    if told.iter().any(|p| p == path) || told.len() >= 16 {
        return;
    }
    told.push(path.to_owned());
    tracing::error!(
        file = path,
        offset,
        "a game file looks damaged: a compressed part of it does not unpack (the same place fails every run).          Check or replace your copy of this file; the game can crash or freeze after this"
    );
}

/// Reads, inflates and/or unpacks, and writes one request.
/// `landed` is called once the source of a decoded read is read.
#[cfg_attr(not(test), allow(dead_code))]
fn execute(request: &Request, landed: impl FnOnce()) -> Result<(), HRESULT> {
    execute_into(request, None, landed).map(drop)
}

/// [`execute`], with where the destination lies ([`Read::into`]; `None`:
/// title memory or physical pages, as before the port source's mip buffers), and how
/// the request was served ([`stats`]).
fn execute_into(request: &Request, into: Option<&Destination>, landed: impl FnOnce()) -> Result<Served, HRESULT> {
    let _zone = darner_tracy::zone!("dstorage: request", "{} B", request.destination_size);
    let options = request.options;
    let fail = |hr: HRESULT, why: &str| {
        tracing::warn!(
            options = format_args!("{options:#x}"),
            offset = request.offset,
            source_size = request.source_size,
            destination_size = request.destination_size,
            intermediate_size = request.intermediate_size,
            tag = request.tag,
            name = text(request.name),
            path = source_path(request),
            hr = format_args!("{:#010x}", hr as u32),
            "dstorage: request failed: {why}"
        );
        if hr == INVALID_DATA {
            damaged_file(source_path(request), request.offset);
        }
        hr
    };
    if options & !(ZLIB | BCPACK | PAGE_DESTINATION | MEMORY_SOURCE) != 0 {
        return Err(fail(E_NOTIMPL, "unsupported options"));
    }
    if request.source.is_null() || request.destination.is_null() {
        return Err(fail(E_INVALIDARG, "no source or destination"));
    }
    let bc = ((options & BCPACK) >> 1) as u8;
    let size = request.destination_size as usize;
    if options & (ZLIB | BCPACK) == 0 {
        if request.source_size > request.destination_size {
            return Err(fail(E_INVALIDARG, "source larger than destination"));
        }
        let size = request.source_size as usize;
        // `DARNER_PORTED_PLAIN_BESIDE=1`: the ported way, a file read into title
        // memory is read into a buffer of ours first and copied in, so the
        // kernel never writes a guarded block.
        if ported_plain_beside() && options & (MEMORY_SOURCE | PAGE_DESTINATION) == 0 {
            let mut data = vec![0; size];
            read_into(request, &mut data).map_err(|hr| fail(hr, "reading the plain source"))?;
            return stats::timed(Phase::Write, || {
                into_destination_at(request, into, size, |out| {
                    out.copy_from_slice(&data[..out.len()]);
                    Ok(out.len())
                })
            })
            .map(|()| Served::Plain)
            .map_err(|hr| fail(hr, "copying"));
        }
        return stats::timed(Phase::Write, || {
            into_destination_at(request, into, size, |out| read_into(request, out).map(|()| size))
        })
        .map(|()| Served::Plain)
        .map_err(|hr| fail(hr, "copying"));
    }
    let tables = if bc != 0 { Some(bcpack_tables()?) } else { None };
    // The decoded-result store (`DARNER_DSTORAGE_CACHE=1`; `None` when off):
    // a BCPack request from a file it holds, checked, is written from there
    // through the same destination path as a decode.
    let wanted = store::global().and_then(|store| store.wanted(request, file_id(request)));
    if let Some(wanted) = &wanted
        && let Some(stored) = stats::timed(Phase::Store, || wanted.get())
    {
        landed();
        let bytes = stored.bytes();
        if store::check() {
            let decoded = tables.and_then(|tables| decode_for_check(request, bc, tables));
            wanted.checked(request, bytes, decoded.as_deref());
        }
        stats::timed(Phase::Write, || {
            into_destination_at(request, into, size, |out| {
                out.copy_from_slice(&bytes[..out.len()]);
                Ok(out.len())
            })
        })
        .map_err(|hr| fail(hr, "writing a stored result"))?;
        tracing::trace!(
            options = format_args!("{options:#x}"),
            offset = request.offset,
            size,
            "dstorage: request done from the cache"
        );
        return Ok(Served::Stored);
    }
    // `DARNER_GDEFLATE=count`: which side store would serve it; only counted.
    side::count(request, side_of(request));
    let source = read_source(request).map_err(|hr| fail(hr, "reading the source"))?;
    landed();
    // The console's order: zlib first, then BCPack.
    let source = if bc != 0 && options & ZLIB != 0 {
        let _decoding = darner_gpu::stagetimes::decoding();
        let mut packed = Scratch::zeroed(request.intermediate_size as usize);
        let n = inflate(&source, &mut packed).map_err(|hr| fail(hr, "zlib"))?;
        packed.truncate(n);
        Held::Scratch(packed)
    } else {
        source
    };
    let mut kept = None;
    stats::timed(Phase::Write, || {
        into_destination_at(request, into, size, |out| match tables {
            Some(tables) => {
                stats::timed(Phase::Unpack, || bcpack::decode(bc, &source, out, tables))
                    .map_err(|e| fail(INVALID_DATA, &e.to_string()))?;
                if let Some(wanted) = &wanted
                    && kept.is_none()
                {
                    kept = stats::timed(Phase::Store, || wanted.keep(out));
                }
                Ok(out.len())
            }
            None => inflate(&source, out).map_err(|hr| fail(hr, "zlib")),
        })
    })?;
    // Only a request whose decode and destination both went through.
    if let (Some(wanted), Some(kept)) = (wanted, kept) {
        wanted.put(kept);
    }
    tracing::trace!(
        options = format_args!("{options:#x}"),
        offset = request.offset,
        size,
        "dstorage: request done"
    );
    Ok(Served::Decoded)
}

/// `DARNER_PORTED_PLAIN_BESIDE=1` (off by default): a plain read of a file
/// into title memory is read into a buffer of ours and copied in, as the port source
/// does, instead of read into the destination with the guard opened and
/// tried again when the host refuses ([`READ_RETRIES`]).
fn ported_plain_beside() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("DARNER_PORTED_PLAIN_BESIDE").is_ok_and(|v| v.trim() == "1"))
}

/// A BCPack request decoded as without the store, into a buffer of its own
/// (`DARNER_DSTORAGE_CACHE_CHECK`); `None` if any stage fails.
fn decode_for_check(request: &Request, bc: u8, tables: &Tables) -> Option<Vec<u8>> {
    let source = read_source(request).ok()?;
    let mut packed;
    let source: &[u8] = if request.options & ZLIB != 0 {
        packed = vec![0; request.intermediate_size as usize];
        let n = inflate(&source, &mut packed).ok()?;
        &packed[..n]
    } else {
        &source
    };
    let mut out = vec![0; request.destination_size as usize];
    bcpack::decode(bc, source, &mut out, tables).ok()?;
    Some(out)
}

/// A request's source decoded on the CPU as `execute` decodes it (zlib, then
/// BCPack), for `darner repack`. `options` as in the request; `intermediate`
/// is the room for the zlib stage before BCPack. Returns the decoded length
/// and, with zlib before BCPack, the inflated length between the stages.
pub fn decode_on_cpu(options: u64, intermediate: usize, source: &[u8], out: &mut [u8]) -> Result<(usize, usize), String> {
    let bc = ((options & BCPACK) >> 1) as u8;
    if bc == 0 {
        return inflate(source, out).map(|n| (n, 0)).map_err(|_| "zlib".into());
    }
    let tables = bcpack_tables().map_err(|_| "no BCPack tables".to_string())?;
    let mut packed = Vec::new();
    let source = if options & ZLIB != 0 {
        packed.resize(intermediate, 0);
        let n = inflate(source, &mut packed).map_err(|_| "zlib".to_string())?;
        &packed[..n]
    } else {
        source
    };
    bcpack::decode(bc, source, out, tables).map_err(|e| e.to_string())?;
    Ok((out.len(), if options & ZLIB != 0 { source.len() } else { 0 }))
}

/// A request into physical pages kept to be run again
/// (`DARNER_TEX_DISCARD`, `xmem::texgive`): pages whose bytes it wrote may
/// be given up, and are made again by running it into a buffer of ours.
/// Holds its file open.
pub(crate) struct Replay {
    request: Request,
    _file: HeldFile,
}

// SAFETY: the request's pointers are a file object we hold a reference to
// and the title's destination list and name, which `decode` does not use.
unsafe impl Send for Replay {}
// SAFETY: as above; `decode` only reads.
unsafe impl Sync for Replay {}

impl Replay {
    /// `request`, if it reads a file into physical pages with only what
    /// [`execute`] knows how to do.
    fn of(request: &Request) -> Option<Replay> {
        let options = request.options;
        if options & MEMORY_SOURCE != 0
            || options & PAGE_DESTINATION == 0
            || options & !(ZLIB | BCPACK | PAGE_DESTINATION) != 0
            || request.source.is_null()
        {
            return None;
        }
        Some(Replay { request: *request, _file: HeldFile::new(request) })
    }

    /// What names the bytes it makes for the whole run
    /// (`DARNER_PORTED_CARD_ONLY_MIPS`, `xmem::texgive::content_name`): its
    /// file's path, where in the file, its sizes and its decoding.
    pub(crate) fn identity(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let r = &self.request;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        source_path(r).hash(&mut h);
        (r.offset, r.source_size, r.destination_size, r.options & (ZLIB | BCPACK)).hash(&mut h);
        h.finish()
    }

    /// The bytes it puts in its destination ([`execute`]).
    pub(crate) fn len(&self) -> usize {
        let r = &self.request;
        if r.options & (ZLIB | BCPACK) == 0 { r.source_size as usize } else { r.destination_size as usize }
    }

    /// Its destination's bytes made again into `out` ([`Replay::len`]
    /// bytes), as [`execute`] makes them; false if that failed.
    pub(crate) fn decode(&self, out: &mut [u8]) -> bool {
        let r = &self.request;
        let options = r.options;
        if out.len() < self.len() {
            return false;
        }
        let out = &mut out[..self.len()];
        if options & (ZLIB | BCPACK) == 0 {
            return read_into(r, out).is_ok();
        }
        let bc = ((options & BCPACK) >> 1) as u8;
        let tables = if bc != 0 {
            match bcpack_tables() {
                Ok(tables) => Some(tables),
                Err(_) => return false,
            }
        } else {
            None
        };
        let Ok(source) = read_source(r) else { return false };
        let source = if bc != 0 && options & ZLIB != 0 {
            let mut packed = Scratch::zeroed(r.intermediate_size as usize);
            let Ok(n) = inflate(&source, &mut packed) else { return false };
            packed.truncate(n);
            Held::Scratch(packed)
        } else {
            source
        };
        match tables {
            Some(tables) => bcpack::decode(bc, &source, out, tables).is_ok(),
            None => inflate(&source, out).is_ok(),
        }
    }
}

mod inflate_fast;

/// A raw deflate stream (no zlib header or check) inflated into `out` by
/// libdeflate: the bytes written. For the tools only (`darner-repack`'s
/// `.rpf` reader, whose unmapped entries are stored this way); nothing on
/// the game's path calls it.
pub fn inflate_raw(source: &[u8], out: &mut [u8]) -> Result<usize, String> {
    thread_local! {
        static DECOMPRESSOR: std::cell::RefCell<libdeflater::Decompressor> =
            std::cell::RefCell::new(libdeflater::Decompressor::new());
    }
    DECOMPRESSOR.with_borrow_mut(|d| d.deflate_decompress(source, out)).map_err(|e| format!("deflate: {e:?}"))
}

/// Inflates a zlib stream into `out`, returning the bytes written. A stream
/// that ends short of `out` passes: the title's chunks fill it exactly, and
/// nothing says that is required. `DARNER_INFLATE=libdeflate` tries
/// libdeflate first ([`inflate_fast`]); anything it does not take whole goes
/// through zlib-rs as before.
fn inflate(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    let _zone = darner_tracy::zone!("dstorage: inflate");
    stats::timed(Phase::Inflate, || inflate_into(source, out))
}

/// [`inflate`], untimed.
fn inflate_into(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    if inflate_fast::on()
        && let Some(n) = inflate_fast::inflate(source, out)
    {
        return Ok(n);
    }
    inflate_zlib_rs(source, out)
}

/// [`inflate`] through zlib-rs: the decoder every chunk ends in when
/// libdeflate is off or does not take it.
fn inflate_zlib_rs(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    thread_local! {
        static INFLATE: std::cell::RefCell<zlib_rs::Inflate> =
            std::cell::RefCell::new(zlib_rs::Inflate::new(true, 15));
    }
    INFLATE.with_borrow_mut(|state| {
        state.reset(true);
        // `Inflate::decompress` cannot distinguish a valid empty stream from
        // an insufficient buffer when `avail_out == 0`, so use a 1-byte scratch
        // destination and verify `written <= out_len` afterward.
        let out_len = out.len();
        let mut scratch = [0u8; 1];
        let dest = if out_len == 0 { &mut scratch[..] } else { out };
        let (mut in_pos, mut out_pos) = (0usize, 0usize);
        let status = loop {
            match state.decompress(
                &source[in_pos..],
                &mut dest[out_pos..],
                zlib_rs::InflateFlush::NoFlush,
            ) {
                Ok(zlib_rs::Status::StreamEnd) => break Ok(zlib_rs::Status::StreamEnd),
                Ok(zlib_rs::Status::Ok) => {
                    let next_in = state.total_in() as usize;
                    let next_out = state.total_out() as usize;
                    if next_in == in_pos && next_out == out_pos {
                        break Ok(zlib_rs::Status::BufError);
                    }
                    in_pos = next_in;
                    out_pos = next_out;
                }
                other => break other,
            }
        };
        let written = state.total_out() as usize;
        match status {
            Ok(zlib_rs::Status::StreamEnd) if written <= out_len => Ok(written),
            other => {
                tracing::debug!(?other, "dstorage: zlib stream");
                Err(INVALID_DATA)
            }
        }
    })
}

/// The BCPack format's constant tables, parsed once for the process. If
/// they do not parse every BCPack request fails: one warning, then debug.
fn bcpack_tables() -> Result<&'static Tables, HRESULT> {
    static TABLES: OnceLock<Result<Tables, String>> = OnceLock::new();
    static WARNED: AtomicBool = AtomicBool::new(false);
    match TABLES.get_or_init(load_bcpack_tables) {
        Ok(tables) => Ok(tables),
        Err(why) if !WARNED.swap(true, Ordering::Relaxed) => {
            tracing::warn!("dstorage: BCPack requests fail: {why} (more at debug)");
            Err(E_NOTIMPL)
        }
        Err(_) => {
            tracing::debug!("dstorage: BCPack request failed: no tables");
            Err(E_NOTIMPL)
        }
    }
}

/// The tables Darner ships with.
#[cfg(not(test))]
fn load_bcpack_tables() -> Result<Tables, String> {
    Tables::builtin().map_err(|e| format!("the built-in BCPack tables: {e}"))
}

/// Tests decode streams made against tables of their own, from this folder.
#[cfg(test)]
static BCPACK_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();

#[cfg(test)]
fn use_bcpack_tables(dir: std::path::PathBuf) {
    let _ = BCPACK_DIR.set(dir);
}

#[cfg(test)]
fn load_bcpack_tables() -> Result<Tables, String> {
    let dir = BCPACK_DIR.get().ok_or("no folder set for the test tables")?;
    let bytes = std::fs::read(dir.join("tables.bin")).map_err(|e| e.to_string())?;
    Tables::parse(&bytes).map_err(|e| e.to_string())
}

/// A compressed request's source: borrowed from memory, or read from the
/// file.
fn read_source(request: &Request) -> Result<Held, HRESULT> {
    let _zone = darner_tracy::zone!("dstorage: read the source");
    let size = request.source_size as usize;
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `size` bytes until completion.
        let bytes = unsafe { std::slice::from_raw_parts(request.source.cast(), size) };
        return Ok(Held::Borrowed(bytes));
    }
    let mut bytes = Scratch::zeroed(size);
    read_into_owned(request, &mut bytes.bytes)?;
    Ok(Held::Scratch(bytes))
}

/// A request's source bytes: the title's own memory, or a buffer.
enum Held {
    Borrowed(&'static [u8]),
    Scratch(Scratch),
}

impl std::ops::Deref for Held {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Held::Borrowed(bytes) => bytes,
            Held::Scratch(bytes) => bytes,
        }
    }
}

/// Buffers a worker keeps between requests (`DARNER_DSTORAGE_BUFFERS`, on
/// unless `0`). A request's source, its zlib intermediate and the buffer of a
/// write to scattered pages were each `vec![0; size]`: a new allocation of
/// the size of the read, which for megabytes Windows takes as fresh pages and
/// gives back at the end, so that every request faulted in all its pages
/// again. A buffer kept is already in the working set. It is zeroed again
/// before it is used, as `vec![0; size]` was, so what a request sees is the
/// same. Per thread, at most `SPARE_COUNT` buffers of at most `SPARE_MAX`
/// bytes; larger reads allocate as before and keep nothing (the budget is below).
struct Scratch {
    bytes: Vec<u8>,
    keep: bool,
}

const SPARE_COUNT: usize = 3;
const SPARE_MAX: usize = 32 << 20;

/// The bytes all workers together keep in spare buffers
/// (`DARNER_DSTORAGE_BUFFER_BUDGET`: megabytes, 256 unless set; `0`: no
/// bound). A worker per core (16 on a PC of 31 GB) keeping three buffers of
/// up to 32 MB is 1.5 GB held for the run, in a process the PC has little
/// memory left for; reuse past a few hundred megabytes between them saves
/// little (a request's buffer is faulted in again, as every buffer was before
/// the spare ones). A buffer that does not fit is freed at the end of its
/// request, as a larger read's is. What a request sees is the same: a buffer
/// is zeroed before it is used either way.
fn spare_budget() -> u64 {
    static MB: OnceLock<u64> = OnceLock::new();
    *MB.get_or_init(|| {
        let mb = std::env::var("DARNER_DSTORAGE_BUFFER_BUDGET").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(256);
        tracing::info!(mb, "dstorage: spare buffers kept by the workers, all together, at most (DARNER_DSTORAGE_BUFFER_BUDGET; 0: no bound)");
        mb
    }) << 20
}

/// The bytes of spare buffers the workers keep now, and the buffers a
/// request made that were let go for the budget (for the log).
static KEPT: AtomicU64 = AtomicU64::new(0);
static LET_GO: AtomicU64 = AtomicU64::new(0);

/// Whether `more` bytes fit under `budget` beside `kept` (0: no bound).
fn within(kept: u64, more: u64, budget: u64) -> bool {
    budget == 0 || kept.saturating_add(more) <= budget
}

/// A spare buffer of `capacity` bytes may be kept if that leaves at most
/// `budget` bytes kept in all (0: no bound). True: it is counted as kept and
/// the caller keeps it; [`scratch_left`] is called when it leaves the spare
/// ones.
fn scratch_keep(kept: &AtomicU64, capacity: u64, budget: u64) -> bool {
    let mut now = kept.load(Ordering::Relaxed);
    loop {
        if !within(now, capacity, budget) {
            return false;
        }
        match kept.compare_exchange_weak(now, now + capacity, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(seen) => now = seen,
        }
    }
}

/// A spare buffer of `capacity` bytes that [`scratch_keep`] counted is not
/// kept any more (taken for a request, or dropped with its thread).
fn scratch_left(kept: &AtomicU64, capacity: u64) {
    kept.fetch_sub(capacity, Ordering::Relaxed);
}

/// A worker's spare buffers; those it still holds when its thread ends are
/// let go of in the count of the bytes kept.
struct Spares(Vec<Vec<u8>>);

impl Drop for Spares {
    fn drop(&mut self) {
        for b in &self.0 {
            scratch_left(&KEPT, b.capacity() as u64);
        }
    }
}

thread_local! {
    static SPARE: std::cell::RefCell<Spares> = const { std::cell::RefCell::new(Spares(Vec::new())) };
}

fn buffers_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_DSTORAGE_BUFFERS").is_none_or(|v| v != "0"))
}

impl Scratch {
    /// `len` zero bytes.
    fn zeroed(len: usize) -> Scratch {
        if !buffers_on() || len > SPARE_MAX {
            return Scratch { bytes: vec![0; len], keep: false };
        }
        let spare = SPARE.with_borrow_mut(|spare| {
            let spare = &mut spare.0;
            let best = (0..spare.len()).filter(|&i| spare[i].capacity() >= len).min_by_key(|&i| spare[i].capacity());
            best.map(|i| spare.swap_remove(i))
        });
        if let Some(bytes) = &spare {
            scratch_left(&KEPT, bytes.capacity() as u64);
        }
        let mut bytes = if let Some(mut bytes) = spare {
            bytes.clear();
            bytes
        } else {
            // Room for the next larger request too.
            Vec::with_capacity(len.next_power_of_two().clamp(64 << 10, SPARE_MAX))
        };
        bytes.resize(len, 0);
        Scratch { bytes, keep: true }
    }

    fn truncate(&mut self, len: usize) {
        self.bytes.truncate(len);
    }
}

impl std::ops::Deref for Scratch {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl std::ops::DerefMut for Scratch {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.keep {
            let bytes = std::mem::take(&mut self.bytes);
            // A thread that is ending has nowhere to keep it: dropped.
            let _ = SPARE.try_with(|spare| {
                let mut spare = spare.borrow_mut();
                if spare.0.len() < SPARE_COUNT && scratch_keep(&KEPT, bytes.capacity() as u64, spare_budget()) {
                    spare.0.push(bytes);
                } else if spare.0.len() < SPARE_COUNT {
                    let n = LET_GO.fetch_add(1, Ordering::Relaxed) + 1;
                    if n == 1 || n.is_power_of_two() {
                        tracing::info!(
                            let_go = n,
                            kept_mb = KEPT.load(Ordering::Relaxed) >> 20,
                            "dstorage: a spare buffer was let go: the workers' spare buffers are at their budget (DARNER_DSTORAGE_BUFFER_BUDGET)"
                        );
                    }
                }
            });
        }
    }
}

/// Nanoseconds workers spent reading files, for the debug summary.
static READING: AtomicU64 = AtomicU64::new(0);
static NATIVE_READ_ATTEMPTS: AtomicU64 = AtomicU64::new(0);
static NATIVE_READ_COMPLETED: AtomicU64 = AtomicU64::new(0);
static NATIVE_READ_SUCCESSES: AtomicU64 = AtomicU64::new(0);
static NATIVE_READ_FALLBACKS: AtomicU64 = AtomicU64::new(0);
static NATIVE_READ_BUSY: AtomicU64 = AtomicU64::new(0);
static NATIVE_READ_TIMEOUTS: AtomicU64 = AtomicU64::new(0);
static NATIVE_READ_ABORTS: AtomicU64 = AtomicU64::new(0);
static NATIVE_READ_ERRORS: AtomicU64 = AtomicU64::new(0);
static GUEST_WIN32_READS: AtomicU64 = AtomicU64::new(0);

// Native attempts, rather than storage-job completions, trigger snapshots.
// Counter reads are approximate under concurrency and may include in-flight work.
fn log_native_completion() {
    let completed = NATIVE_READ_COMPLETED.fetch_add(1, Ordering::Relaxed) + 1;
    if matches!(completed, 1 | 16 | 64 | 256 | 1024 | 4096) || (completed >= 8192 && completed.is_multiple_of(8192)) {
        tracing::info!(native_completed_total = completed,
            native_attempts_total = NATIVE_READ_ATTEMPTS.load(Ordering::Relaxed),
            native_successes_total = NATIVE_READ_SUCCESSES.load(Ordering::Relaxed),
            native_fallbacks_total = NATIVE_READ_FALLBACKS.load(Ordering::Relaxed),
            native_busy_total = NATIVE_READ_BUSY.load(Ordering::Relaxed),
            native_timeouts_total = NATIVE_READ_TIMEOUTS.load(Ordering::Relaxed),
            native_aborts_total = NATIVE_READ_ABORTS.load(Ordering::Relaxed),
            native_errors_total = NATIVE_READ_ERRORS.load(Ordering::Relaxed),
            guest_win32_reads_total = GUEST_WIN32_READS.load(Ordering::Relaxed),
            "dstorage: native completed-attempt snapshot");
    }
}

/// How often a read the host refuses is tried again (about 0.25 s in all).
const READ_RETRIES: u32 = 8;

/// Only the owned Vec branch is eligible for the native bridge. Guest
/// destinations retain the existing Win32 guarded-memory retry behavior.
enum ReadBuffer<'a> { Guest(&'a mut [u8]), Owned(&'a mut Vec<u8>) }
impl ReadBuffer<'_> {
    fn slice(&mut self) -> &mut [u8] {
        match self { Self::Guest(out) => out, Self::Owned(out) => out.as_mut_slice() }
    }
}
fn read_into(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    let _zone = darner_tracy::zone!("dstorage: read");
    stats::timed(Phase::Read, || read_into_buffer(request, ReadBuffer::Guest(out)))
}
fn read_into_owned(request: &Request, out: &mut Vec<u8>) -> Result<(), HRESULT> {
    stats::timed(Phase::Read, || read_into_buffer(request, ReadBuffer::Owned(out)))
}
fn read_into_buffer(request: &Request, mut out: ReadBuffer<'_>) -> Result<(), HRESULT> {
    if request.source.is_null() {
        return Err(E_INVALIDARG);
    }
    if request.options & MEMORY_SOURCE != 0 {
        let bytes = out.slice();
        // SAFETY: the title's source holds `bytes.len()` bytes until completion.
        bytes.copy_from_slice(unsafe { std::slice::from_raw_parts(request.source.cast(), bytes.len()) });
        return Ok(());
    }
    // SAFETY: the queued request holds a reference to this file object.
    let file_state = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
    file_state.promote_if_cold();
    let files = &file_state.files;
    let started = std::time::Instant::now();
    let (mut done, mut tries) = (0, 0);
    let len = out.slice().len();
    let result = loop {
        if done == len { break Ok(()); }
        let read = match &mut out {
            ReadBuffer::Guest(bytes) => {
                GUEST_WIN32_READS.fetch_add(1, Ordering::Relaxed);
                files.read_at(&mut bytes[done..], request.offset + done as u64)
            }
            ReadBuffer::Owned(bytes) => files.read_owned_at(bytes, done, request.offset + done as u64),
        };
        let error = match read {
            Ok(0) => break Err(END_OF_FILE),
            Ok(n) => { done += n; continue; }
            Err(error) => error,
        };
        tracing::warn!(%error, offset = request.offset, size = len, done, tries,
            "dstorage: a read of the file failed");
        if tries == READ_RETRIES { break Err(from_win32(&error)); }
        std::thread::sleep(std::time::Duration::from_millis(1 << tries));
        tries += 1;
        darner_gpu::kernel_will_write(out.slice().as_ptr() as usize + done, len - done);
    };
    READING.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    result
}

/// Address destinations of every read from enqueue until it has landed or
/// is dropped ([`destinations`]); a leaf lock, taken under the scheduler's
/// and under the stream arena's.
static DESTINATIONS: Mutex<destinations::Destinations> = Mutex::new(destinations::Destinations::new());
/// [`DESTINATIONS`]' ranges now, the most at once, and removals of a range
/// not indexed, for the periodic line.
static DESTINED_NOW: AtomicU64 = AtomicU64::new(0);
static DESTINED_MOST: AtomicU64 = AtomicU64::new(0);
static DESTINED_STRAY: AtomicU64 = AtomicU64::new(0);

fn destinations() -> MutexGuard<'static, destinations::Destinations> {
    DESTINATIONS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A read's address destination in [`DESTINATIONS`] while this lives: it
/// goes with the read from the queue to the worker and drops when the read
/// finishes or is dropped, whatever the way out. `None` for physical-page
/// and null destinations.
struct Destined(Option<(usize, u32)>);

impl Destined {
    fn new(request: &Request) -> Destined {
        if request.options & PAGE_DESTINATION != 0 || request.destination.is_null() {
            return Destined(None);
        }
        let (at, len) = (request.destination as usize, request.destination_size);
        let mut index = destinations();
        index.add(at, len);
        DESTINED_NOW.store(index.entries, Ordering::Relaxed);
        DESTINED_MOST.store(index.most, Ordering::Relaxed);
        Destined(Some((at, len)))
    }
}

impl Drop for Destined {
    fn drop(&mut self) {
        let Some((at, len)) = self.0 else {
            return;
        };
        let mut index = destinations();
        index.remove(at, len);
        DESTINED_NOW.store(index.entries, Ordering::Relaxed);
        DESTINED_STRAY.store(index.stray, Ordering::Relaxed);
    }
}

/// Whether a storage read being written now, or enqueued and not yet
/// landed, meets `[at, at + len)`.
pub fn destination_in_flight(at: usize, len: usize) -> bool {
    destinations().writes_into(at, len)
}

/// Runs `fill` on the destination's first `len` bytes; `fill` returns how
/// many it produced. GPU-visible destinations are host memory like the
/// rest (GPU address = CPU address), so an address is written in place;
/// physical pages are too when they are consecutive pages of one
/// allocation, and otherwise go through a buffer.
#[cfg_attr(not(test), allow(dead_code))]
fn into_destination(
    request: &Request,
    len: usize,
    fill: impl FnMut(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    into_destination_at(request, None, len, fill)
}

/// [`into_destination`], with where an address destination lies, asked at
/// the request's enqueue ([`Read::into`], from the port source). One inside a mip
/// handle's transient buffer (`darner_gpu::mips::read_into`) is the layer's
/// own memory: written there, with nothing announced. One that is a handle,
/// or that runs past such a buffer, is no memory to write: the request
/// fails. Title memory (or `None`) is written as [`into_destination`] did.
fn into_destination_at(
    request: &Request,
    into: Option<&Destination>,
    len: usize,
    fill: impl FnMut(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    let _zone = darner_tracy::zone!("dstorage: into the destination");
    // `DARNER_STREAM_STAGES`: the fill is the decode, the rest the landing.
    let _landing = darner_gpu::stagetimes::landing();
    let mut fill = darner_gpu::stagetimes::timed_fill(fill);
    let audit = darner_gpu::touch_audit::on().then(|| darner_gpu::touch_audit::Stream {
        file: source_path(request),
        codec: match (request.options & ZLIB != 0, request.options & BCPACK != 0) {
            (true, true) => "zlib+bcpack",
            (true, false) => "zlib",
            (false, true) => "bcpack",
            (false, false) => "raw",
        },
        destination: if request.options & PAGE_DESTINATION == 0 { "address" } else { "physical" },
        kind: if request.options & BCPACK != 0 { darner_gpu::touch_audit::Kind::Texture } else { darner_gpu::touch_audit::Kind::Other },
    });
    if request.options & PAGE_DESTINATION == 0 {
        match into {
            None | Some(Destination::Title) => {}
            Some(Destination::Buffer(_)) => {
                // SAFETY: the buffer holds the request's `destination_size`
                // bytes, at least `len`, and the request's hold keeps them
                // until it has run.
                let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), len) };
                return fill(out).map(drop);
            }
            Some(Destination::Refused) => return Err(E_INVALIDARG),
        }
        // Raw reads land through the kernel, which does not fault into the
        // GPU side's guard on title buffers; open them first, and until the
        // bytes are there.
        let writing = darner_gpu::kernel_writing(request.destination as usize, len);
        // SAFETY: the title's destination holds `destination_size` bytes, at
        // least `len`, and nothing else writes it until completion.
        let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), len) };
        // A destination in card memory the CPU maps (`darner_gpu::rebar_pool`): decoded in the
        // PC's memory, then copied in whole. Inflating reads back what it wrote (its matches),
        // and a read of that memory costs about a microsecond (run `rebar-2`: eight workers at
        // their limit for 70 s of the start).
        let filled = if darner_gpu::rebar_pool::contains(request.destination as u64, len as u64) {
            let mut staged = vec![0u8; len];
            let filled = fill(&mut staged);
            if let Ok(n) = filled {
                out[..n.min(len)].copy_from_slice(&staged[..n.min(len)]);
            }
            filled
        } else {
            fill(out)
        };
        drop(writing);
        // Again now that the bytes are there: a texture looked at in between
        // was uploaded without them (`xmem::pages_written`).
        if super::xmem::stream_notice() {
            darner_gpu::stream_memory_written(request.destination as usize, len, false);
        } else {
            darner_gpu::title_memory_written(request.destination as usize, len, false);
        }
        // Counted by the pool census (`DARNER_POOL_CENSUS`).
        darner_gpu::poolcensus::directstorage(request.destination as usize, len);
        if let (Ok(bytes), Some(stream)) = (filled, audit) {
            let _mapping = darner_gpu::title_memory_reading();
            darner_gpu::touch_audit::landed(request.destination as usize, bytes, stream);
        }
        return filled.map(drop);
    }
    let offset = (request.page_offset & 0xffff) as usize;
    let list = request.destination.cast();
    let mut pages = page_list(list, offset, len);
    // The title sees its destination through the pages its list names: if
    // it names others by the time the data is written, they get it as well.
    // (Said aloud: by the title's protocol a submitted request's list stays
    // as it is.)
    let trim_texture = request.options & (ZLIB | BCPACK) != 0 && darner_gpu::stream_texture_trim::enabled();
    for _ in 0..3 {
        let written = into_pages(&pages, offset, len, &mut fill, trim_texture);
        // `DARNER_TEX_DISCARD`: the pages' bytes from here on are this
        // request's, and it can be run again to make them.
        if super::xmem::texgive::on() {
            super::xmem::texgive::written(&pages, offset, len, written.is_ok().then(|| Replay::of(request)).flatten());
        }
        let bytes = written?;
        if let Some(stream) = audit {
            super::xmem::audit_streamed_pages(&pages, offset, bytes, stream);
        }
        let now = read_list(list, offset, len);
        if now == pages || !super::xmem::pages_known(&now, offset, len) {
            break;
        }
        tracing::warn!(
            list = format_args!("{list:p}"),
            offset,
            len,
            first = pages.first(),
            first_now = now.first(),
            "dstorage: a destination's page list changed during the write; written to its new pages too"
        );
        pages = now;
    }
    Ok(())
}

/// Runs `fill` on `len` bytes of `pages`, from `offset` into the first.
fn into_pages(
    pages: &[usize],
    offset: usize,
    len: usize,
    mut fill: impl FnMut(&mut [u8]) -> Result<usize, HRESULT>,
    trim_texture: bool,
) -> Result<usize, HRESULT> {
    // Consecutive pages of one allocation (the usual case): written in
    // place through one view.
    if let Some(mut window) = super::xmem::page_window(pages, offset, len) {
        let filled = fill(window.bytes());
        if let Ok(bytes) = filled {
            if trim_texture {
                window.note_texture(bytes);
            }
            window.note_page_backing_write(bytes);
        }
        super::xmem::pages_written(pages, offset, len);
        return filled;
    }
    let mut data = Scratch::zeroed(len);
    let n = fill(&mut data)?;
    // A page the title has just made, or a view the host refuses for a moment (commit
    // or address space short while a load maps many at once), can come right a little
    // later: tried again before the request fails (`DARNER_DSTORAGE_RETRIES`, default 12,
    // about 1.5 s in all).
    static RETRIES: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let retries = *RETRIES.get_or_init(|| {
        std::env::var("DARNER_DSTORAGE_RETRIES").ok().and_then(|v| v.parse().ok()).unwrap_or(12)
    });
    let mut written = super::xmem::write_physical(pages, offset, &data[..n]);
    let mut tries = 0;
    while !written && tries < retries {
        std::thread::sleep(std::time::Duration::from_millis((2u64 << tries.min(6)).min(128)));
        tries += 1;
        written = super::xmem::write_physical(pages, offset, &data[..n]);
    }
    if written {
        if trim_texture {
            super::xmem::note_streamed_texture(pages, offset, n);
        }
        super::xmem::pages_written(pages, offset, n);
        if tries > 0 {
            tracing::info!(offset, len, tries, "dstorage: a destination's physical pages written after a retry");
        }
        Ok(n)
    } else {
        let known = super::xmem::pages_known(pages, offset, len);
        tracing::warn!(known, last_error = std::io::Error::last_os_error().raw_os_error(), "dstorage: retries used up");
        // Said aloud: the title never reads a request's result
        // (it only polls for completion), so a destination left unwritten
        // is a model or texture that silently holds whatever its pages
        // held before.
        tracing::warn!(
            offset,
            len,
            pages = pages.len(),
            "dstorage: a destination's physical pages could not be written (unknown page or a host failure); its request fails"
        );
        Err(E_INVALIDARG)
    }
}

/// The page numbers `list` holds now, one per 64 KiB of destination.
fn read_list(list: *const usize, offset: usize, len: usize) -> Vec<usize> {
    (0..(offset + len).div_ceil(PAGE))
        // SAFETY: the title passes a page number per 64 KiB of
        // destination, which holds at least `len` bytes from `offset`;
        // it may be writing them.
        .map(|i| unsafe { list.add(i).read_volatile() })
        .collect()
}

/// The request's page numbers. A list is the part of the title's own page
/// table (one number per 64 KiB of its address range) that describes the
/// destination, filled in when the title submits the batch, so it is valid
/// here. It is only ever overwritten: an address the title unmapped keeps
/// the number of the page it had, which the title maps elsewhere soon after,
/// so a number the title owns says nothing about whether it is the right
/// one ([`half_submits`]). Page 0 does (an address never mapped yet): a list
/// with a page the title does not own is read again for a while, up to
/// 1.5 s; what it holds then is used as it is.
fn page_list(list: *const usize, offset: usize, len: usize) -> Vec<usize> {
    let mut pages = read_list(list, offset, len);
    if super::xmem::pages_known(&pages, offset, len) {
        return pages;
    }
    // Timed from here: what took long before was the lock on the page table
    // (which the title's mapping calls hold), not the list.
    let started = std::time::Instant::now();
    let mut known = false;
    while !known && started.elapsed().as_millis() < 1500 {
        std::thread::sleep(std::time::Duration::from_millis(1));
        pages = read_list(list, offset, len);
        known = super::xmem::pages_known(&pages, offset, len);
    }
    tracing::warn!(
        ms = started.elapsed().as_millis() as u64,
        known,
        "dstorage: a destination's page list was not filled in yet"
    );
    pages
}

/// Slots by the 2020 order, which the argument shapes at
/// the title's call sites match (0x18, 0x20, 0x30 and 0x40 are called).
/// `IDStorageQueueX`, then `X1` (`EnqueueSetEvent`) and `X2` (`Query1`):
/// one object answers for all three, whatever id the queue was asked for.
/// Padded as `FILE_VTABLE`.
static QUEUE_VTABLE: Methods<16> = Methods([
    query_instance::<Queue> as *const (),
    add_ref_instance::<Queue> as *const (),
    release::<Queue> as *const (),
    enqueue_request as *const (),   // 0x18
    enqueue_status as *const (),    // 0x20
    enqueue_signal as *const (),    // 0x28
    submit as *const (),            // 0x30
    cancel_with_tag as *const (),   // 0x38
    close as *const (),             // 0x40
    error_event as *const (),       // 0x48
    error_record as *const (),      // 0x50
    query as *const (),             // 0x58
    enqueue_set_event as *const (), // 0x60
    query1 as *const (),            // 0x68
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dstorage",
        dlls: &["xcrdapi.dll"],
        exports: vec![hle_export!(DStorageGetFactory)],
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::modules::xgameruntime::method;

    #[test]
    fn workers_that_share_the_frames_processors_are_a_quarter_of_them() {
        // 8 cores of 2 threads: 4. Never fewer than 2, never more than 8.
        assert_eq!(shared_workers(16), 4);
        assert_eq!(shared_workers(12), 3);
        assert_eq!(shared_workers(4), 2);
        assert_eq!(shared_workers(1), 2);
        assert_eq!(shared_workers(64), 8);
    }

    fn call<F: Copy>(object: *mut c_void, slot: usize) -> F {
        // SAFETY: every object here starts with the runtime header.
        method(unsafe { &*object.cast::<Object>() }, slot)
    }

    fn factory() -> *mut c_void {
        let mut factory = std::ptr::null_mut();
        assert_eq!(DStorageGetFactory(&FACTORY, &mut factory), S_OK);
        factory
    }

    fn open(path: &std::path::Path) -> *mut c_void {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let open: extern "system" fn(*mut c_void, *const u16, *const Guid, Out) -> HRESULT =
            call(factory(), 0x20);
        let mut file = std::ptr::null_mut();
        assert_eq!(
            open(factory(), wide.as_ptr(), std::ptr::null(), &mut file),
            S_OK
        );
        file
    }

    fn status_array(capacity: u32) -> *mut c_void {
        let create: extern "system" fn(
            *mut c_void,
            u32,
            *const c_char,
            *const Guid,
            Out,
        ) -> HRESULT = call(factory(), 0x28);
        let mut array = std::ptr::null_mut();
        let name = c"test".as_ptr();
        assert_eq!(
            create(factory(), capacity, name, std::ptr::null(), &mut array),
            S_OK
        );
        array
    }

    fn new_queue(source_type: u64) -> *mut c_void {
        let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x50);
        let desc = QueueDesc {
            source_type,
            capacity: 0x80,
            priority: 0,
            name: c"test".as_ptr(),
            options: 1,
        };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        queue
    }

    fn request(
        options: u64,
        destination: *mut c_void,
        destination_size: usize,
        source: *const c_void,
        offset: u64,
        source_size: usize,
    ) -> Request {
        Request {
            options,
            destination,
            page_offset: 0,
            destination_size: destination_size as u32,
            source,
            offset,
            source_size: source_size as u32,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    /// Ported from the port source; a plain file read is
    /// read straight into its destination here, so it holds nothing.
    #[test]
    fn the_staging_gate_charges_the_overlapping_decode_buffers() {
        let size = |options| {
            let mut read = request(options, std::ptr::null_mut(), 64 << 20, std::ptr::null(), 0, 8 << 20);
            read.intermediate_size = 24 << 20;
            staging_bytes(&read)
        };
        assert_eq!(size(0), 0);
        assert_eq!(size(MEMORY_SOURCE), 0);
        assert_eq!(size(ZLIB), 8 << 20);
        assert_eq!(size(ZLIB | 2), STAGING);
        assert_eq!(size(MEMORY_SOURCE | ZLIB | 2), 24 << 20);
        assert_eq!(size(PAGE_DESTINATION), 8 << 20);
    }

    fn enqueue(queue: *mut c_void, request: &Request) {
        let f: extern "system" fn(*mut c_void, *const Request) = call(queue, 0x18);
        f(queue, request);
    }

    fn enqueue_status(queue: *mut c_void, array: *mut c_void, index: u32) {
        let f: extern "system" fn(*mut c_void, *mut c_void, u32) = call(queue, 0x20);
        f(queue, array, index);
    }

    fn void(object: *mut c_void, slot: usize) {
        let f: extern "system" fn(*mut c_void) = call(object, slot);
        f(object);
    }

    fn result(array: *mut c_void, index: u32) -> HRESULT {
        let f: extern "system" fn(*mut c_void, u32) -> HRESULT = call(array, 0x20);
        f(array, index)
    }

    /// Polls as the title does, then returns the entry's result.
    fn wait(array: *mut c_void, index: u32) -> HRESULT {
        let done: extern "system" fn(*mut c_void, u32) -> bool = call(array, 0x18);
        let start = Instant::now();
        while !done(array, index) {
            assert!(start.elapsed() < Duration::from_secs(10), "never completed");
            std::thread::sleep(Duration::from_millis(1));
        }
        result(array, index)
    }

    fn file_with(bytes: &[u8]) -> (tempfile::TempDir, *mut c_void) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        std::fs::write(&path, bytes).unwrap();
        let file = open(&path);
        (dir, file)
    }

    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    #[test]
    fn request_layout_is_the_titles() {
        assert_eq!(size_of::<Request>(), 0x48);
        assert_eq!(std::mem::offset_of!(Request, destination_size), 0x18);
        assert_eq!(std::mem::offset_of!(Request, source), 0x20);
        assert_eq!(std::mem::offset_of!(Request, source_size), 0x30);
        assert_eq!(std::mem::offset_of!(Request, name), 0x40);
        assert_eq!(std::mem::offset_of!(QueueDesc, options), 0x18);
    }

    fn compress_zlib(plain: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; zlib_rs::compress_bound(plain.len())];
        let (packed, rc) =
            zlib_rs::compress_slice(&mut buf, plain, zlib_rs::DeflateConfig::new(6));
        assert_eq!(rc, zlib_rs::ReturnCode::Ok);
        packed.to_vec()
    }

    #[test]
    fn raw_and_zlib_reads_from_a_file() {
        let plain = pattern(300_000);
        let packed = compress_zlib(&plain);
        let mut contents = plain.clone();
        contents.extend_from_slice(&packed);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(1));

        let mut raw = vec![0u8; 1000];
        let mut inflated = vec![0u8; plain.len()];
        let at = |b: &mut Vec<u8>| b.as_mut_ptr().cast();
        enqueue(queue, &request(0, at(&mut raw), 1000, file, 5000, 1000));
        let offset = plain.len() as u64;
        let zlib = request(
            ZLIB,
            at(&mut inflated),
            plain.len(),
            file,
            offset,
            packed.len(),
        );
        enqueue(queue, &zlib);
        enqueue_status(queue, array, 0);
        assert_eq!(result(array, 0), E_PENDING, "pending until done");
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(raw, plain[5000..6000]);
        assert_eq!(inflated, plain);
        void(queue, 0x40);
    }

    /// `DARNER_GDEFLATE=count`: a request from an archive with a side store
    /// (opened by a path of other letter case) reads the same bytes as one
    /// from a file without, and counts one hit.
    #[test]
    fn a_side_store_only_counts() {
        use std::os::windows::fs::MetadataExt;
        let plain = pattern(100_000);
        let packed = compress_zlib(&plain);
        let mut contents = vec![0u8; 512];
        contents.extend_from_slice(&packed);
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("Game");
        std::fs::create_dir_all(game.join("Data")).unwrap();
        let archive = game.join("Data").join("one.rpf");
        std::fs::write(&archive, &contents).unwrap();
        let elsewhere = root.path().join("other.rpf");
        std::fs::write(&elsewhere, &contents).unwrap();

        let stores = root.path().join("Game-GDeflate");
        let store = side::dir(&stores, std::path::Path::new(r"Data\one.rpf"));
        std::fs::create_dir_all(&store).unwrap();
        let meta = std::fs::metadata(&archive).unwrap();
        let header = side::Header { size: meta.file_size(), time: meta.last_write_time(), path: r"Data\one.rpf".into() };
        let range = side::Range { offset: 512, source: packed.len() as u32, destination: plain.len() as u32, options: ZLIB };
        let entry = side::Entry { range, intermediate: 0, decoded: plain.len() as u32, at: 0, len: 16, sum: 0 };
        std::fs::write(store.join("index.tsv"), header.line() + &entry.line()).unwrap();
        std::fs::write(store.join("streams.bin"), [0u8; 16]).unwrap();
        std::fs::write(stores.join("stats.tsv"), "").unwrap();
        side::install_for_test(std::path::absolute(&game).unwrap(), stores);

        let file = open(&root.path().join("GAME").join("data").join("ONE.RPF"));
        let other = open(&elsewhere);
        // SAFETY: a file object `open` made.
        let held = unsafe { &*file.cast::<Instance<File>>() }.state.side_store().cloned().unwrap();
        let start = Instant::now();
        while held.get().is_none() {
            assert!(start.elapsed() < Duration::from_secs(10), "never loaded");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(matches!(held.get(), Some(side::State::Ready(slots)) if slots.len() == 1));

        let hits = side::hits();
        let (queue, array) = (new_queue(0), status_array(1));
        let mut with = vec![0u8; plain.len()];
        let mut without = vec![0u8; plain.len()];
        let at = |b: &mut Vec<u8>| b.as_mut_ptr().cast();
        enqueue(queue, &request(ZLIB, at(&mut with), plain.len(), file, 512, packed.len()));
        enqueue(queue, &request(ZLIB, at(&mut without), plain.len(), other, 512, packed.len()));
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(with, plain);
        assert_eq!(without, plain);
        assert_eq!(side::hits() - hits, 1);
        void(queue, 0x40);
    }

    /// A request names the file it reads, for its failure's warning; one
    /// whose bytes are no zlib stream fails as bad data; a memory source
    /// names no file.
    #[test]
    fn a_request_names_the_file_it_reads() {
        let (dir, file) = file_with(b"these bytes are no zlib stream");
        let mut out = vec![0u8; 64];
        let r = request(ZLIB, out.as_mut_ptr().cast(), out.len(), file, 0, 30);
        assert_eq!(source_path(&r), dir.path().join("data.bin").to_string_lossy());
        let mut landed = false;
        assert_eq!(execute(&r, || landed = true), Err(INVALID_DATA));
        assert!(landed, "the source was read before zlib failed");
        let source = [0u8; 4];
        let memory = request(ZLIB | MEMORY_SOURCE, out.as_mut_ptr().cast(), out.len(), source.as_ptr().cast(), 0, 4);
        assert_eq!(source_path(&memory), "");
    }

    #[test]
    fn memory_sources_inflate_too() {
        let plain = pattern(70_000);
        let packed = compress_zlib(&plain);
        let (queue, array) = (new_queue(1), status_array(1));
        let mut out = vec![0u8; plain.len()];
        let options = ZLIB | MEMORY_SOURCE;
        let r = request(
            options,
            out.as_mut_ptr().cast(),
            out.len(),
            packed.as_ptr().cast(),
            0,
            packed.len(),
        );
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, plain);
    }

    #[test]
    fn statuses_complete_in_order_with_the_first_failure() {
        let contents = pattern(4096);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(3));
        // Requests in flight together run in any order, so none of them
        // shares a destination (failed ones leave theirs undefined).
        let mut buffers = [[0u8; 16]; 5];
        let [failed, failed_too, out, other, bcpack] = buffers.each_mut().map(|b| b.as_mut_ptr().cast());

        // Segment 0: a read past the end, then a bad stream; the first wins.
        enqueue(queue, &request(0, failed, 16, file, 4090, 16));
        enqueue(queue, &request(ZLIB, failed_too, 16, file, 0, 16));
        enqueue_status(queue, array, 0);
        // Segment 1: two reads.
        enqueue(queue, &request(0, other, 16, file, 0, 16));
        enqueue(queue, &request(0, out, 16, file, 100, 16));
        enqueue_status(queue, array, 1);
        void(queue, 0x30);
        // Segment 2: a BCPack request (BC7) whose stream is empty fails.
        with_test_tables();
        enqueue(queue, &request(7 << 1, bcpack, 16, file, 0, 0));
        enqueue_status(queue, array, 2);
        void(queue, 0x30);

        assert_eq!(wait(array, 2), INVALID_DATA);
        assert_eq!(result(array, 0), END_OF_FILE);
        assert_eq!(result(array, 1), S_OK);
        assert_eq!(buffers[2], contents[100..116]);
        assert_eq!(buffers[3], contents[..16]);
    }

    fn error_event(queue: *mut c_void) -> HANDLE {
        let f: extern "system" fn(*mut c_void) -> HANDLE = call(queue, 0x48);
        let event = f(queue);
        assert!(!event.is_null());
        event
    }

    fn signaled(event: HANDLE) -> bool {
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        // SAFETY: the queue's event, open while the queue is.
        unsafe { WaitForSingleObject(event, 0) == 0 }
    }

    /// `RetrieveErrorRecord` into a record filled with garbage first.
    fn retrieve(queue: *mut c_void) -> (u32, ErrorRecord) {
        let f: extern "system" fn(*mut c_void, *mut ErrorRecord) = call(queue, 0x50);
        let mut bytes = [0xa5u8; size_of::<ErrorRecord>()];
        let record = bytes.as_mut_ptr().cast::<ErrorRecord>();
        f(queue, record);
        // SAFETY: written whole above.
        let record = unsafe { record.read_unaligned() };
        (record.failure_count, record)
    }

    /// A failed request sets the queue's error event; the record counts
    /// the failures since the last retrieval and names the first enqueued,
    /// then is empty again.
    #[test]
    fn a_failed_request_is_in_the_error_record() {
        let contents = pattern(4096);
        let (dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(2));
        let event = error_event(queue);
        let mut buffers = [[0u8; 16]; 3];
        let [past_end, bad_stream, fine] = buffers.each_mut().map(|b| b.as_mut_ptr().cast());
        let mut past = request(0, past_end, 16, file, 4090, 16);
        past.tag = 0x1234;
        past.name = c"past the end".as_ptr();
        enqueue(queue, &request(0, fine, 16, file, 0, 16));
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert!(!signaled(event), "nothing failed yet");

        enqueue(queue, &past);
        enqueue(queue, &request(ZLIB, bad_stream, 16, file, 0, 16));
        enqueue_status(queue, array, 1);
        void(queue, 0x30);
        assert_eq!(wait(array, 1), END_OF_FILE);
        // Failed requests leave the index of destinations too.
        for at in [past_end, bad_stream] {
            assert!(!destination_in_flight(at as usize, 16));
        }
        assert!(signaled(event));
        let (count, record) = retrieve(queue);
        assert_eq!(count, 2);
        let failure = (record.hresult, record.command_type);
        assert_eq!(failure, (END_OF_FILE, COMMAND_REQUEST));
        assert_eq!(record.options, 0);
        assert_eq!(record.destination, past_end);
        assert_eq!((record.destination_size, record.source_size), (16, 16));
        assert_eq!((record.file_offset, record.tag), (4090, 0x1234));
        assert!(record.source.is_null());
        let len = record.filename.iter().position(|&c| c == 0).unwrap();
        let path = String::from_utf16(&record.filename[..len]).unwrap();
        assert_eq!(std::path::Path::new(&path), dir.path().join("data.bin"));
        let name = CStr::from_bytes_until_nul(&record.name).unwrap();
        assert_eq!(name, c"past the end");

        // Retrieved: no failures, the event reset.
        assert!(!signaled(event));
        let (count, record) = retrieve(queue);
        let none = (count, record.command_type, record.hresult);
        assert_eq!(none, (0, COMMAND_NONE, 0));
        void(queue, 0x40);
    }

    #[test]
    fn half_a_queue_waits_for_the_submit() {
        use crate::modules::xmem;
        // Two pages the title owns: the one its list still names from
        // earlier, and the one it maps for this batch when it submits.
        let mut pages = [0usize; 2];
        let mut n = 2;
        assert_eq!(xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        let [stale, right] = pages;
        let plain = pattern(64);
        let mut list = [stale];
        let (queue, array) = (new_queue(1), status_array(1));
        // More than half of the queue's 128.
        for i in 0..100 {
            let mut r = request(
                PAGE_DESTINATION | MEMORY_SOURCE,
                list.as_mut_ptr().cast(),
                plain.len(),
                plain.as_ptr().cast(),
                0,
                plain.len(),
            );
            r.page_offset = i * 64;
            enqueue(queue, &r);
        }
        std::thread::sleep(Duration::from_millis(50));
        // SAFETY: our own list, which a worker may be reading.
        unsafe { std::ptr::write_volatile(list.as_mut_ptr(), right) };
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        let bytes = |page: usize| -> Vec<u8> {
            xmem::page_window(&[page], 0, 6400).unwrap().bytes().to_vec()
        };
        assert!(bytes(stale) == [0; 6400], "written to the page the list named before");
        assert!(bytes(right) == plain.repeat(100), "not written to the page the list names");
    }

    #[test]
    fn a_full_queue_submits_itself() {
        let (_dir, file) = file_with(&pattern(64));
        let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x50);
        let desc = QueueDesc {
            source_type: 0,
            capacity: 4,
            priority: 1,
            name: c"small".as_ptr(),
            options: 1,
        };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        let array = status_array(1);
        let mut outs = [[0u8; 16]; 4];
        for out in &mut outs[..2] {
            enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
        }
        enqueue_status(queue, array, 0);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(result(array, 0), E_PENDING, "three of four: not submitted");
        // One more than fits: would wait for good.
        for out in &mut outs[2..] {
            enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
        }
        assert_eq!(wait(array, 0), S_OK);
        void(queue, 0x40);
        assert!(outs[..2].iter().all(|out| out[..] == pattern(64)[8..24]));
    }

    /// A stand-in `ID3D12Fence`: its references and the value signalled.
    #[repr(C)]
    struct TestFence {
        vtable: *const Methods<11>,
        refs: AtomicU32,
        value: AtomicU64,
    }

    extern "system" fn fence_add_ref(this: *const TestFence) -> u32 {
        // SAFETY: the test's fence.
        unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
    }
    extern "system" fn fence_release(this: *const TestFence) -> u32 {
        // SAFETY: as above.
        unsafe { &*this }.refs.fetch_sub(1, Ordering::Relaxed) - 1
    }
    extern "system" fn fence_signal(this: *const TestFence, value: u64) -> HRESULT {
        // SAFETY: as above.
        unsafe { &*this }.value.store(value, Ordering::Release);
        S_OK
    }

    static TEST_FENCE_TABLE: Methods<11> = Methods({
        let mut table = [std::ptr::null::<()>(); 11];
        table[1] = fence_add_ref as *const ();
        table[2] = fence_release as *const ();
        table[10] = fence_signal as *const ();
        table
    });

    #[test]
    fn signals_and_events_come_after_the_reads_before_them() {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
        let (_dir, file) = file_with(&pattern(64));
        let queue = new_queue(0);
        let fence = TestFence {
            vtable: &TEST_FENCE_TABLE,
            refs: AtomicU32::new(1),
            value: AtomicU64::new(0),
        };
        let fence_ptr = (&raw const fence).cast_mut().cast::<c_void>();
        // SAFETY: an unnamed manual-reset event.
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        let mut out = [0u8; 16];
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
        let signal: extern "system" fn(*mut c_void, *mut c_void, u64) = call(queue, 0x28);
        signal(queue, fence_ptr, 5);
        let set_event: extern "system" fn(*mut c_void, HANDLE) = call(queue, 0x60);
        set_event(queue, event);
        assert_eq!(fence.refs.load(Ordering::Relaxed), 2, "held while queued");
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(fence.value.load(Ordering::Acquire), 0, "signalled before the submit");
        void(queue, 0x30);
        // SAFETY: our event.
        assert_eq!(unsafe { WaitForSingleObject(event, 10_000) }, WAIT_OBJECT_0);
        // The fence is signalled on the signal thread, so it may come a little after.
        let start = std::time::Instant::now();
        while fence.refs.load(Ordering::Acquire) != 1 {
            assert!(start.elapsed() < Duration::from_secs(10), "never signalled");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(fence.value.load(Ordering::Acquire), 5);
        assert_eq!(out[..], pattern(64)[8..24], "the event came before the read finished");
        void(queue, 0x40);
        // SAFETY: our event.
        unsafe { CloseHandle(event) };
    }

    #[test]
    fn older_factory_ids_and_file_handles() {
        for iid in [FACTORY_X, FACTORY_X1] {
            let mut f = std::ptr::null_mut();
            assert_eq!(DStorageGetFactory(&iid, &mut f), S_OK, "{iid}");
            assert_eq!(f, factory());
        }
        let (_dir, file) = file_with(&pattern(1234));
        let get: extern "system" fn(*mut c_void) -> HANDLE = call(file, 0x20);
        let handle = get(file);
        assert!(!handle.is_null());
        let mut size = 0i64;
        // SAFETY: the handle we were given, ours to close.
        unsafe {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::Storage::FileSystem::GetFileSizeEx;
            assert_ne!(GetFileSizeEx(handle, &mut size), 0);
            assert_ne!(CloseHandle(handle), 0);
        }
        assert_eq!(size, 1234);
        // Close, then the last reference.
        void(file, 0x18);
        void(file, 0x10);
    }

    #[test]
    fn a_queue_without_options_submits_itself_at_half() {
        /// `DSTORAGE_QUEUE_DESC`: no options.
        #[repr(C)]
        struct Desc {
            source_type: u64,
            capacity: u16,
            priority: i8,
            name: *const c_char,
        }
        assert_eq!(size_of::<Desc>(), 0x18);
        let (_dir, file) = file_with(&pattern(64));
        let create: extern "system" fn(*mut c_void, *const Desc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x18);
        let desc = Desc {
            source_type: 0,
            capacity: 4,
            priority: 0,
            name: c"auto".as_ptr(),
        };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        let array = status_array(1);
        let mut out = [0u8; 16];
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
        enqueue_status(queue, array, 0);
        // Two of four: submitted without the title's submit.
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out[..], pattern(64)[8..24]);
        void(queue, 0x40);
    }

    #[test]
    fn query_reports_the_description_and_room() {
        let queue = new_queue(1);
        let mut info1 = [0u8; 0x28];
        let query1: extern "system" fn(*mut c_void, *mut u8) = call(queue, 0x68);
        query1(queue, info1.as_mut_ptr());
        let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
        assert_eq!(info1[0], 1, "source type");
        assert_eq!(u16_at(&info1, 8), 0x80, "capacity");
        assert_eq!(info1[0x18], 1, "options: auto-submit disabled");
        assert_eq!(u16_at(&info1, 0x20), 0x7f, "empty slots, one kept free");
        let mut info = [0u8; 0x20];
        let query: extern "system" fn(*mut c_void, *mut u8) = call(queue, 0x58);
        query(queue, info.as_mut_ptr());
        assert_eq!(u16_at(&info, 8), 0x80);
        assert_eq!(u16_at(&info, 0x18), 0x7f);
        let (count, _) = retrieve(queue);
        assert_eq!(count, 0, "no failures");
        assert!(!signaled(error_event(queue)));
        void(queue, 0x40);
    }

    #[test]
    fn a_list_that_changes_during_the_write_has_its_new_pages_written() {
        use crate::modules::xmem;
        let mut pages = [0usize; 4];
        let mut n = 4;
        assert_eq!(xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        // In place (consecutive pages) and through a buffer.
        for old in [[pages[0], pages[1]], [pages[1], pages[0]]] {
            let new = [pages[3], pages[2]];
            let mut list = old;
            let at = list.as_mut_ptr();
            let len = PAGE + 100;
            let r = request(PAGE_DESTINATION, at.cast(), len, std::ptr::null(), 0, len);
            let mut runs = 0;
            let written = into_destination(&r, len, |out| {
                runs += 1;
                out.fill(0xa5);
                // SAFETY: our own list.
                unsafe { at.cast::<[usize; 2]>().write_volatile(new) };
                Ok(out.len())
            });
            assert_eq!((written, runs), (Ok(()), 2));
            assert!(xmem::page_window(&new[..1], 0, PAGE).unwrap().bytes().iter().all(|&b| b == 0xa5));
            assert!(xmem::page_window(&new[1..], 0, 100).unwrap().bytes().iter().all(|&b| b == 0xa5));
            for page in new {
                xmem::page_window(&[page], 0, PAGE).unwrap().bytes().fill(0);
            }
        }
    }

    #[test]
    fn a_read_into_memory_guarded_for_a_moment_is_tried_again() {
        use darner_gpu::memcalls::sys::{
            MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, PAGE_READONLY, VirtualAlloc, VirtualProtect,
        };
        let plain = pattern(3 * 4096);
        let (_dir, file) = file_with(&plain);
        // SAFETY: a fresh allocation; its middle page is read-only until the
        // thread opens it, as a guard of the GPU side's would be.
        let at = unsafe {
            VirtualAlloc(std::ptr::null(), plain.len(), MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)
        } as usize;
        assert_ne!(at, 0);
        let protect = move |to| {
            let mut old = 0;
            // SAFETY: as above.
            unsafe { VirtualProtect((at + 4096) as *const _, 4096, to, &mut old) }
        };
        assert_ne!(protect(PAGE_READONLY), 0);
        let opener = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            protect(PAGE_READWRITE)
        });
        let r = request(0, at as *mut c_void, plain.len(), file, 0, plain.len());
        assert_eq!(execute(&r, || ()), Ok(()));
        assert_ne!(opener.join().unwrap(), 0);
        // SAFETY: as above, all of it readable.
        assert_eq!(unsafe { std::slice::from_raw_parts(at as *const u8, plain.len()) }, plain);
    }

    /// What ways of reading a file give, at `DARNER_BENCH_FILE` (a file of
    /// the title's, only read): 24 threads, requests of 48 KiB at random,
    /// first from places nobody read lately, then the same once more.
    /// `DARNER_BENCH_FILE=... cargo test --release -p darner-hle --lib
    /// read_bench -- --ignored --nocapture`
    #[test]
    #[ignore = "a benchmark"]
    fn read_bench() {
        const THREADS: usize = 24;
        const SIZE: usize = 48 << 10;
        const READS: usize = 12_000;
        let path = std::env::var("DARNER_BENCH_FILE").expect("DARNER_BENCH_FILE");
        let len = std::fs::metadata(&path).unwrap().len();
        let mut seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64 | 1;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..2 {
            for mode in [Io::One, Io::Handles, Io::Overlapped, Io::Direct, Io::Windows] {
                let file = Files::open_for_test(&path, mode);
                let at: Vec<u64> = (0..READS).map(|_| (random() % (len - SIZE as u64)) & !15).collect();
                for pass in ["cold", "again"] {
                    let next = std::sync::atomic::AtomicUsize::new(0);
                    let busy = AtomicU64::new(0);
                    let start = Instant::now();
                    std::thread::scope(|s| {
                        for _ in 0..THREADS {
                            s.spawn(|| {
                                let mut out = vec![0u8; SIZE];
                                while let Some(&at) = at.get(next.fetch_add(1, Ordering::Relaxed)) {
                                    let began = Instant::now();
                                    let mut done = 0;
                                    while done < SIZE {
                                        done += file.read_at(&mut out[done..], at + done as u64).unwrap();
                                    }
                                    busy.fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
                                }
                            });
                        }
                    });
                    let took = start.elapsed().as_secs_f64();
                    println!(
                        "{round} {mode:?} {pass}: {:.0} MB/s, {:.2} ms a read",
                        (READS * SIZE) as f64 / took / 1e6,
                        busy.load(Ordering::Relaxed) as f64 / READS as f64 / 1e3
                    );
                }
            }
        }
    }

    /// Inflate and BCPack speed on one worker, over chunks taken from a
    /// title's packs: `DARNER_BENCH_CHUNKS` names a folder with
    /// `chunks.bin` and `chunks.tsv` (kind, offset, packed size, size; kind
    /// 32 zlib, else BCPack with the BC number in kind >> 2).
    /// `cargo test -p darner-hle --release decode_bench -- --ignored --nocapture`
    #[test]
    #[ignore = "a benchmark"]
    fn decode_bench() {
        let dir = std::path::PathBuf::from(std::env::var("DARNER_BENCH_CHUNKS").expect("DARNER_BENCH_CHUNKS"));
        let blob = std::fs::read(dir.join("chunks.bin")).unwrap();
        let index = std::fs::read_to_string(dir.join("chunks.tsv")).unwrap();
        let tables = Tables::builtin().unwrap();
        let mut kinds: BTreeMap<u32, Vec<(usize, usize, usize)>> = BTreeMap::new();
        for line in index.lines() {
            let v: Vec<usize> = line.split('\t').map(|f| f.parse().unwrap()).collect();
            kinds.entry(v[0] as u32).or_default().push((v[1], v[2], v[3]));
        }
        let mut out = Vec::new();
        for (kind, chunks) in &kinds {
            let (mut failed, mut bytes, mut packed) = (0, 0, 0);
            let start = Instant::now();
            for &(at, len, size) in chunks {
                out.resize(size, 0);
                let source = &blob[at..at + len];
                let ok = if *kind == 32 {
                    inflate(source, &mut out).is_ok()
                } else {
                    bcpack::decode((kind >> 2) as u8, source, &mut out, &tables).is_ok()
                };
                failed += usize::from(!ok);
                (bytes, packed) = (bytes + size, packed + len);
            }
            let took = start.elapsed().as_secs_f64();
            println!(
                "kind {kind}: {} chunks, {} failed, {:.1} MB packed, {:.1} MB out, {:.0} MB/s out, {:.1} us a chunk",
                chunks.len(),
                failed,
                packed as f64 / 1e6,
                bytes as f64 / 1e6,
                bytes as f64 / took / 1e6,
                took * 1e6 / chunks.len() as f64
            );
        }
    }

    /// A file another handle holds open for writing, with delete access, is
    /// opened again for the workers (refused, os error 32, while the reopened
    /// handle shared reading alone), and reads its bytes.
    #[test]
    fn a_file_another_handle_writes_and_may_delete_is_opened_again() {
        use std::os::windows::fs::{FileExt, OpenOptionsExt};
        use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
        use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};
        let every = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.bin");
        std::fs::write(&path, pattern(8192)).unwrap();
        // A writer that may also delete, and lets every other handle in.
        let _writer = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
            .share_mode(every)
            .open(&path)
            .unwrap();
        let first = std::fs::OpenOptions::new().read(true).share_mode(every).open(&path).unwrap();
        let again = reopen(&first, 0).expect("opened again beside a writer");
        let mut out = [0u8; 16];
        assert_eq!(again.seek_read(&mut out, 100).unwrap(), 16);
        assert_eq!(out[..], pattern(8192)[100..116]);
    }

    /// Every way of reading a file gives its bytes, also past its end.
    #[test]
    fn every_way_of_reading_gives_the_same_bytes() {
        let plain = pattern(300_001);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        std::fs::write(&path, &plain).unwrap();
        for mode in [Io::One, Io::Handles, Io::Overlapped, Io::Direct, Io::Windows] {
            let file = Files::open_for_test(path.to_str().unwrap(), mode);
            for (at, len) in [(0, 4096), (1, 100), (4095, 2), (8192, 200_000), (12_345, 250_000), (299_990, 11), (300_000, 1)] {
                let mut out = vec![0u8; len];
                let mut done = 0;
                while done < len {
                    let n = file.read_at(&mut out[done..], (at + done) as u64).unwrap();
                    assert_ne!(n, 0, "{mode:?} {at} {len}");
                    done += n;
                }
                assert!(out == plain[at..at + len], "{mode:?} {at} {len}");
            }
            let mut out = [0u8; 16];
            assert_eq!(file.read_at(&mut out, 299_999).unwrap(), 2, "{mode:?}");
            assert_eq!(file.read_at(&mut out, 300_001).unwrap(), 0, "{mode:?}");
            assert_eq!(file.read_at(&mut out, 400_000).unwrap(), 0, "{mode:?}");
        }
    }

    /// Exercises the real dispatch with the optional native runtime available.
    #[test]
    #[ignore = "requires experimental bridge and Microsoft runtime beside test executable"]
    fn native_dispatch_reads_and_falls_back_on_end_of_file() {
        let data = pattern(300_001);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native-data.bin");
        std::fs::write(&path, &data).unwrap();
        let file = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
        assert!(file.native.get().is_none(), "native must open lazily");
        let mut valid = vec![0u8; 100];
        assert_eq!(file.read_owned_at(&mut valid, 0, 239).unwrap(), valid.len());
        assert!(file.native.get().is_some_and(Option::is_some), "native bridge did not load");
        assert_eq!(&valid[..], &data[239..339]);
        let mut eof = vec![0u8; 16];
        assert_eq!(file.read_owned_at(&mut eof, 0, 299_999).unwrap(), 2);
        assert_eq!(&eof[..2], &data[299_999..]);
        assert_eq!(file.read_owned_at(&mut eof, 0, 300_001).unwrap(), 0);
    }

    #[test]
    fn oversized_native_staging_request_reads_through_win32() {
        let data = pattern(16 * 1024 * 1024 + 1);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversized-staging.bin");
        std::fs::write(&path, &data).unwrap();
        let file = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
        let mut actual = vec![0; data.len()];
        assert_eq!(file.read_owned_at(&mut actual, 0, 0).unwrap(), data.len());
        assert!(actual == data, "Win32 read changed the bytes");
        assert!(file.native.get().is_none(), "oversized read must not open the native bridge");
    }

    #[test]
    #[ignore = "requires experimental bridge and Microsoft runtime beside test executable"]
    fn native_dispatch_concurrent_reads_match() {
        let data = pattern(1_000_000);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native-concurrent.bin");
        std::fs::write(&path, &data).unwrap();
        let file = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
        assert!(file.native.get().is_none(), "native must open lazily");
        std::thread::scope(|scope| {
            for worker in 0..4usize {
                let file = &file;
                let data = &data;
                scope.spawn(move || {
                    for i in 0..50 {
                        let at = worker * 50_000 + i * 239;
                        let mut actual = vec![0; 8193];
                        assert_eq!(file.read_owned_at(&mut actual, 0, at as u64).unwrap(), actual.len());
                        assert_eq!(&actual[..], &data[at..at + actual.len()]);
                    }
                });
            }
        });
        assert!(file.native.get().is_some_and(Option::is_some), "native bridge did not load");
    }

    #[test]
    #[ignore = "requires test-only simulated-stall bridge, never use in production"]
    fn native_dispatch_falls_back_after_simulated_stall() {
        let path = std::env::temp_dir().join(format!("darner-files-timeout-{}", std::process::id()));
        let data = pattern(300_001);
        std::fs::write(&path, &data).unwrap();
        println!("FILE={}", path.display());
        let file = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
        assert!(file.native.get().is_none(), "native must open lazily");
        let mut actual = vec![0u8; 100];
        let start = std::time::Instant::now();
        assert_eq!(file.read_owned_at(&mut actual, 0, 239).unwrap(), 100);
        assert!(start.elapsed().as_millis() >= 90 && start.elapsed().as_secs() < 3);
        assert!(file.native.get().is_some_and(Option::is_some), "test bridge did not load");
        assert_eq!(&actual[..], &data[239..339]);
        let start = std::time::Instant::now();
        assert_eq!(file.read_owned_at(&mut actual, 0, 239).unwrap(), 100);
        assert!(start.elapsed().as_millis() < 90, "native must disable after a timeout");
        assert_eq!(&actual[..], &data[239..339]);
        let reopened = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
        assert!(reopened.native.get().is_none(), "native must open lazily");
        assert_eq!(reopened.read_owned_at(&mut actual, 0, 239).unwrap(), 100);
        assert!(reopened.native.get().is_some_and(Option::is_none), "new native opens must stop after a timeout");
        assert_eq!(&actual[..], &data[239..339]);
        // The process invoking this test cleans up after exit; the quarantine
        // intentionally retains the file while a queued request may be live.
    }

    #[test]
    #[ignore = "requires bridge and DARNER_DSTORAGE_IO=windows in a fresh test process"]
    fn native_only_reads_owned_compressed_source() {
        let plain = pattern(80_000);
        let packed = compress_zlib(&plain);
        let mut contents = plain.clone();
        contents.extend_from_slice(&packed);
        let (_dir, source) = file_with(&contents);
        let files = &unsafe { &*source.cast::<Instance<File>>() }.state.files;
        assert!(files.native.get().is_none(), "raw-only file must not open native bridge");
        let attempts = NATIVE_READ_ATTEMPTS.load(Ordering::Relaxed);
        let guest_reads = GUEST_WIN32_READS.load(Ordering::Relaxed);
        let mut raw = vec![0u8; 1000];
        let r = request(0, raw.as_mut_ptr().cast(), raw.len(), source, 5000, raw.len());
        assert_eq!(execute(&r, || ()), Ok(()));
        assert_eq!(&raw[..], &plain[5000..6000]);
        assert_eq!(NATIVE_READ_ATTEMPTS.load(Ordering::Relaxed), attempts,
            "raw guest destination must never use native memcpy");
        assert!(GUEST_WIN32_READS.load(Ordering::Relaxed) > guest_reads);
        assert!(files.native.get().is_none(), "raw guest read must not initialize native bridge");
        let mut inflated = vec![0u8; plain.len()];
        let r = request(ZLIB, inflated.as_mut_ptr().cast(), inflated.len(), source,
            plain.len() as u64, packed.len());
        let successes = NATIVE_READ_SUCCESSES.load(Ordering::Relaxed);
        assert_eq!(execute(&r, || ()), Ok(()));
        assert_eq!(inflated, plain);
        assert!(files.native.get().is_some_and(Option::is_some), "native bridge not loaded");
        assert!(NATIVE_READ_ATTEMPTS.load(Ordering::Relaxed) > attempts);
        assert!(NATIVE_READ_SUCCESSES.load(Ordering::Relaxed) > successes,
            "compressed owned source must actually use native reads");
    }

    #[test]
    #[ignore = "requires test-only busy-then-fail bridge, never use in production"]
    fn native_busy_does_not_hide_later_failures() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        #[derive(Clone)]
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().write(bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let captured = Arc::new(Mutex::new(Vec::new()));
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt().without_time().with_ansi(false)
            .with_max_level(tracing::Level::INFO).with_writer(move || Sink(writer.clone())).finish();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native-errors.bin");
        let data = pattern(4096);
        std::fs::write(&path, &data).unwrap();
        let file = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
        let before = [NATIVE_READ_BUSY.load(Ordering::Relaxed), NATIVE_READ_ERRORS.load(Ordering::Relaxed),
            NATIVE_READ_TIMEOUTS.load(Ordering::Relaxed), NATIVE_READ_ABORTS.load(Ordering::Relaxed),
            NATIVE_READ_FALLBACKS.load(Ordering::Relaxed)];
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..4 {
                let mut out = vec![0; 100];
                assert_eq!(file.read_owned_at(&mut out, 0, 239).unwrap(), 100);
                assert_eq!(&out[..], &data[239..339]);
            }
        });
        assert!(file.native.get().is_some_and(Option::is_some));
        let after = [NATIVE_READ_BUSY.load(Ordering::Relaxed), NATIVE_READ_ERRORS.load(Ordering::Relaxed),
            NATIVE_READ_TIMEOUTS.load(Ordering::Relaxed), NATIVE_READ_ABORTS.load(Ordering::Relaxed),
            NATIVE_READ_FALLBACKS.load(Ordering::Relaxed)];
        assert_eq!(after, [before[0]+1, before[1]+1, before[2]+1, before[3]+1, before[4]+4]);
        let log = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        assert!(log.contains("INFO") && log.contains("native staging busy"), "{log}");
        assert!(log.contains("WARN") && log.contains("native staging read failed"), "{log}");
        assert!(log.contains("WARN") && log.contains("native staging timed out"), "{log}");
        assert!(log.contains("WARN") && log.contains("native staging aborted or disabled"), "{log}");
    }

    #[test]
    #[ignore = "synthetic cache-hot native-read benchmark; requires native bridge"]
    fn native_staging_saturation_benchmark() {
        use std::sync::{Arc, Barrier, Mutex};
        let data = pattern(4 * 1024 * 1024);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native-bench.bin");
        std::fs::write(&path, &data).unwrap();
        let file = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
        let barrier = Arc::new(Barrier::new(13));
        let durations = Mutex::new(Vec::with_capacity(1200));
        let started = std::time::Instant::now();
        std::thread::scope(|scope| {
            for worker in 0..12usize {
                let file = &file;
                let data = &data;
                let durations = &durations;
                let barrier = barrier.clone();
                scope.spawn(move || {
                    let mut out = vec![0; 65_536];
                    barrier.wait();
                    for i in 0..100usize {
                        let at = (worker * 71_113 + i * 47_119) % (data.len() - out.len());
                        let start = std::time::Instant::now();
                        assert_eq!(file.read_owned_at(&mut out, 0, at as u64).unwrap(), out.len());
                        durations.lock().unwrap().push(start.elapsed().as_micros() as u64);
                        assert_eq!(&out[..], &data[at..at+out.len()]);
                    }
                });
            }
            barrier.wait();
        });
        let elapsed_ms = started.elapsed().as_millis();
        let mut samples = durations.into_inner().unwrap();
        samples.sort_unstable();
        assert_eq!(samples.len(), 1200);
        assert!(file.native.get().is_some_and(Option::is_some), "native bridge unavailable");
        println!("BENCH elapsed_ms={elapsed_ms} p50_us={} p95_us={} attempts={} success={} busy={} other_errors={}",
            samples[600], samples[1140], NATIVE_READ_ATTEMPTS.load(Ordering::Relaxed),
            NATIVE_READ_SUCCESSES.load(Ordering::Relaxed), NATIVE_READ_BUSY.load(Ordering::Relaxed),
            NATIVE_READ_ERRORS.load(Ordering::Relaxed));
    }

    #[test]
    #[ignore = "requires native bridge in a fresh test process"]
    fn native_snapshots_and_effective_limits_are_reported() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        #[derive(Clone)]
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().write(bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let captured = Arc::new(Mutex::new(Vec::new()));
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt().without_time().with_ansi(false)
            .with_max_level(tracing::Level::INFO).with_writer(move || Sink(writer.clone())).finish();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native-snapshots.bin");
        let data = pattern(4096);
        std::fs::write(&path, &data).unwrap();
        let file = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..256 {
                let mut out = vec![0; 100];
                assert_eq!(file.read_owned_at(&mut out, 0, 239).unwrap(), 100);
                assert_eq!(&out[..], &data[239..339]);
            }
        });
        assert!(file.native.get().is_some_and(Option::is_some));
        let log = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        for threshold in [1, 16, 64, 256] {
            assert!(log.contains(&format!("native_completed_total={threshold}")), "{log}");
        }
        if std::env::var("DARNER_DS_EXPECT_LIMITS").as_deref() == Ok("1") {
            assert!(log.contains("slots=12") && log.contains("wait_ms=0") && log.contains("staging_bytes=67108864"), "{log}");
        } else {
            assert!(log.contains("effective limits unavailable"), "{log}");
        }
    }

    /// Lanes without workers: what `start` picks, and when statuses land.
    fn lanes(staging: u64) -> Lanes {
        Lanes {
            lanes: HashMap::default(),
            next_id: 0,
            next_seq: 0,
            staged: 0,
            staging,
            running_count: 0,
            adaptive: AdaptiveQueue::new(false),
            starved: false,
            bypass: false,
            blocked: None,
            clock: [0; 3],
            now: 0,
            lane_now: [0; 3],
            done: Default::default(),
            refused: 0,
            bcpack: Default::default(),
            since: None,
            running_since: HashMap::default(),
        }
    }

    fn read(lanes: &mut Lanes, id: u64, options: u64, size: u32) {
        let mut r = request(options, std::ptr::null_mut(), 0, std::ptr::null(), 0, 0);
        (r.destination_size, r.source_size) = (size, size);
        let lane = lanes.lanes.get_mut(&id).unwrap();
        let note = Note::default();
        lane.unsubmitted.push(Command::Read(Read::new(r, note)));
    }

    #[test]
    fn queued_reads_keep_the_file_open_until_completion() {
        let contents = pattern(64);
        let (dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(1));
        let mut buffers = [[0u8; 16]; 2];
        for (i, out) in buffers.iter_mut().enumerate() {
            enqueue(
                queue,
                &request(
                    0,
                    out.as_mut_ptr().cast(),
                    out.len(),
                    file,
                    (i * out.len()) as u64,
                    out.len(),
                ),
            );
        }
        enqueue_status(queue, array, 0);
        // The queue has auto-submit disabled, so both queued reads retain the file.
        assert_eq!(release(file.cast::<Instance<File>>()), 2);
        // Queued, not running: their destinations are known to be written.
        let at = buffers.as_ptr() as usize;
        assert!(destination_in_flight(at, 16) && destination_in_flight(at + 16, 16));
        assert!(!destination_in_flight(at + 32, 16), "touching the second read is not meeting it");

        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert!(!destination_in_flight(at, 32), "landed reads leave the index");
        std::fs::remove_file(dir.path().join("data.bin")).unwrap();
        assert_eq!(buffers[0], contents[..16]);
        assert_eq!(buffers[1], contents[16..32]);
        assert_eq!(release(queue.cast::<Instance<Queue>>()), 0);
        assert_eq!(release(array.cast::<Instance<StatusArray>>()), 0);
    }

    #[test]
    fn closing_a_queue_releases_unsubmitted_file_reads() {
        let (dir, file) = file_with(&pattern(64));
        let queue = new_queue(0);
        let mut out = [0u8; 16];
        enqueue(
            queue,
            &request(0, out.as_mut_ptr().cast(), out.len(), file, 0, out.len()),
        );
        assert_eq!(release(file.cast::<Instance<File>>()), 1);
        assert!(destination_in_flight(out.as_ptr() as usize, 16));

        void(queue, 0x40);
        assert!(!destination_in_flight(out.as_ptr() as usize, 16), "dropped reads leave the index");
        std::fs::remove_file(dir.path().join("data.bin")).unwrap();
        assert_eq!(out, [0; 16]);
        assert_eq!(release(queue.cast::<Instance<Queue>>()), 0);
    }

    #[test]
    fn a_destination_is_in_flight_from_enqueue_until_its_read_has_run_or_is_dropped() {
        let mut l = lanes(STAGING);
        l.lanes.insert(1, Lane::new(1, 64));
        l.lanes.insert(2, Lane::new(1, 64));
        let mut buf = [0u8; 96];
        let at = buf.as_mut_ptr() as usize;
        for (lane, from) in [(1, 0), (2, 0), (2, 64)] {
            let r = request(
                MEMORY_SOURCE,
                buf[from..].as_mut_ptr().cast(),
                32,
                buf.as_ptr().cast(),
                0,
                32,
            );
            let lane = l.lanes.get_mut(&lane).unwrap();
            lane.unsubmitted.push(Command::Read(Read::new(r, Note::default())));
        }
        assert!(destination_in_flight(at, 32) && destination_in_flight(at + 64, 32));
        l.submit(1, false);
        let job = l.start().unwrap();
        assert_eq!(job.lane, 1);
        // Lane 2 is not submitted: dropping its commands drops the reads.
        l.lanes.get_mut(&2).unwrap().unsubmitted.clear();
        assert!(!destination_in_flight(at + 64, 32));
        assert!(!destination_in_flight(at + 32, 64));
        // Lane 1's running read still holds the first 32 bytes.
        assert!(destination_in_flight(at, 32) && destination_in_flight(at + 31, 1));
        l.finish(job, Ok(()));
        assert!(!destination_in_flight(at, 96));
    }

    #[test]
    fn a_queued_destination_is_in_flight_until_the_queue_closes() {
        let queue = new_queue(0);
        let mut out = [0u8; 16];
        let src = [7u8; 16];
        let at = out.as_mut_ptr() as usize;
        enqueue(
            queue,
            &request(MEMORY_SOURCE, out.as_mut_ptr().cast(), 16, src.as_ptr().cast(), 0, 16),
        );
        assert!(destination_in_flight(at, 16));
        void(queue, 0x40);
        assert!(!destination_in_flight(at, 16));
        assert_eq!(out, [0; 16]);
        assert_eq!(release(queue.cast::<Instance<Queue>>()), 0);
    }

    #[test]
    fn a_destination_is_not_in_flight_once_its_status_is_signalled() {
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        let src = [7u8; 16];
        let at = out.as_mut_ptr() as usize;
        enqueue(
            queue,
            &request(MEMORY_SOURCE, out.as_mut_ptr().cast(), 16, src.as_ptr().cast(), 0, 16),
        );
        enqueue_status(queue, array, 0);
        assert!(destination_in_flight(at, 16));
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert!(!destination_in_flight(at, 16));
        assert_eq!(out, src);
        assert_eq!(release(queue.cast::<Instance<Queue>>()), 0);
        assert_eq!(release(array.cast::<Instance<StatusArray>>()), 0);
    }

    #[test]
    fn a_page_destination_is_not_indexed() {
        let mut out = [0u8; 16];
        let r = request(PAGE_DESTINATION, out.as_mut_ptr().cast(), 16, std::ptr::null(), 0, 16);
        assert!(Destined::new(&r).0.is_none());
        let plain = request(0, out.as_mut_ptr().cast(), 16, std::ptr::null(), 0, 16);
        assert_eq!(Destined::new(&plain).0, Some((out.as_ptr() as usize, 16)));
    }

    #[test]
    fn read_into_rejects_a_null_source() {
        let mut out = [0u8; 1];
        for options in [0, MEMORY_SOURCE] {
            let r = request(options, out.as_mut_ptr().cast(), 1, std::ptr::null(), 0, 1);
            assert_eq!(read_into(&r, &mut out), Err(E_INVALIDARG));
        }
    }

    #[test]
    fn a_head_too_big_for_staging_lets_the_next_lane_start() {
        for next in [false, true] {
            let mut l = lanes(100);
            l.bypass = next;
            l.lanes.insert(0, Lane::new(1, 64));
            l.lanes.insert(1, Lane::new(1, 64));
            read(&mut l, 0, ZLIB, 50);
            read(&mut l, 0, ZLIB, 80);
            read(&mut l, 1, ZLIB, 30);
            l.submit(0, false);
            l.submit(1, false);
            let first = l.start().unwrap();
            assert_eq!((first.lane, l.staged), (0, 50));
            // Lane 0 has started more bytes, but lane 1's clock is
            // pushed ahead so that lane 0 stays the pick by weight.
            l.lanes.get_mut(&1).unwrap().clock = 1000;
            match l.start() {
                None => assert!(!next && l.refused == 1, "50 + 80 > 100"),
                Some(job) => {
                    assert!(next);
                    assert_eq!((job.lane, job.staging, l.staged, l.refused), (1, 30, 80, 0));
                    assert!(l.starved);
                    l.finish(job, Ok(()));
                }
            }
            l.finish(first, Ok(()));
            assert_eq!(l.start().unwrap().lane, 0);
        }
    }

    // The bounded bypass: ported from the port source.
    // Adapted: reads are zlib (a plain read holds no staging here), and a
    // bypass marks the lanes starved (so a finish wakes the other workers).
    fn bypassing(staging: u64) -> Lanes {
        let mut l = lanes(staging);
        l.bypass = true;
        l.lanes.insert(1, Lane::new(1, 64));
        l.lanes.insert(2, Lane::new(0, 64));
        l
    }

    fn push_read(l: &mut Lanes, id: u64, size: u32) {
        read(l, id, ZLIB, size);
        l.submit(id, false);
    }

    #[test]
    fn start_bypasses_head_of_line_blocking_across_lanes_and_allows_first_large_request() {
        let mut lanes = bypassing(16 << 20);

        // First large request (> staging) is still allowed when staged == 0.
        push_read(&mut lanes, 1, 20 << 20);
        let large = lanes.start().expect("first large request allowed");
        assert_eq!(large.lane, 1);
        assert_eq!(lanes.staged, 20 << 20);
        lanes.finish(large, Ok(()));
        assert_eq!(lanes.staged, 0);

        // Hold 10 MiB in flight; high-priority lane 1 wants 12 MiB (doesn't fit),
        // normal-priority lane 2 wants 4 MiB (fits) -> lane 2 starts instead of HoL blocking.
        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB request fits");
        assert_eq!(lanes.staged, 10 << 20);

        push_read(&mut lanes, 1, 12 << 20);
        push_read(&mut lanes, 2, 4 << 20);

        let small = lanes.start().expect("smaller lane 2 request bypasses HoL");
        assert_eq!(small.lane, 2);
        assert_eq!(lanes.staged, 14 << 20);

        // Now only lane 1's 12 MiB remains and doesn't fit -> starved.
        lanes.starved = false;
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(hold, Ok(()));
        lanes.finish(small, Ok(()));
        assert_eq!(lanes.staged, 0);
        let now_fits = lanes.start().expect("lane 1 fits once staging freed");
        assert_eq!(now_fits.lane, 1);
        lanes.finish(now_fits, Ok(()));
    }

    #[test]
    fn start_prevents_hol_starvation_under_sustained_small_requests() {
        // 1. Sustained stream of small requests while a holding job keeps staging > 0.
        let mut lanes = bypassing(16 << 20);

        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB hold starts");
        assert_eq!(lanes.staged, 10 << 20);

        push_read(&mut lanes, 1, 12 << 20);
        for _ in 0..8 {
            push_read(&mut lanes, 2, 2 << 20);
        }

        let mut bypasses = 0usize;
        for _ in 0..(MAX_HOL_BYPASS + 4) {
            if let Some(job) = lanes.start() {
                assert_eq!(job.lane, 2, "only small fitting requests may bypass hold");
                bypasses += 1;
                lanes.finish(job, Ok(()));
                push_read(&mut lanes, 2, 2 << 20);
            } else {
                assert!(lanes.starved);
                break;
            }
        }
        assert_eq!(bypasses, MAX_HOL_BYPASS);

        lanes.finish(hold, Ok(()));
        assert_eq!(lanes.staged, 0);
        let large = lanes.start().expect("blocked large winner starts immediately after drain");
        assert_eq!(large.lane, 1);
        assert_eq!(large.staging, 12 << 20);
        lanes.finish(large, Ok(()));

        // 2. Partial drain where hold finishes while a 6 MiB bypass stays in flight:
        //    subsequent 6 MiB requests cannot keep staged >= 6 MiB forever.
        let mut lanes = bypassing(16 << 20);

        push_read(&mut lanes, 2, 8 << 20);
        let hold = lanes.start().expect("8 MiB hold starts");
        push_read(&mut lanes, 1, 12 << 20);
        push_read(&mut lanes, 2, 6 << 20);
        push_read(&mut lanes, 2, 6 << 20);

        let mut in_flight = lanes.start().expect("first 6 MiB bypasses hold");
        assert_eq!(in_flight.lane, 2);
        lanes.finish(hold, Ok(()));
        assert_eq!(lanes.staged, 6 << 20);

        let mut total_bypasses = 1usize;
        for _ in 0..MAX_HOL_BYPASS {
            push_read(&mut lanes, 2, 6 << 20);
            if let Some(next) = lanes.start() {
                assert_eq!(next.lane, 2);
                total_bypasses += 1;
                lanes.finish(in_flight, Ok(()));
                in_flight = next;
            } else {
                assert!(lanes.starved);
                break;
            }
        }
        assert_eq!(total_bypasses, MAX_HOL_BYPASS);
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(in_flight, Ok(()));
        assert_eq!(lanes.staged, 0);
        let large = lanes.start().expect("12 MiB winner starts once remaining bypass drains");
        assert_eq!(large.lane, 1);
        lanes.finish(large, Ok(()));

        // 3. Oversized winner (> staging) still starts at staged == 0 even with small stream.
        let mut lanes = bypassing(16 << 20);

        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB hold starts");
        push_read(&mut lanes, 1, 20 << 20);
        for _ in 0..8 {
            push_read(&mut lanes, 2, 2 << 20);
        }

        for _ in 0..MAX_HOL_BYPASS {
            let job = lanes.start().expect("bypass within budget");
            assert_eq!(job.lane, 2);
            lanes.finish(job, Ok(()));
            push_read(&mut lanes, 2, 2 << 20);
        }
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(hold, Ok(()));
        assert_eq!(lanes.staged, 0);
        let oversized = lanes.start().expect("oversized request starts when staged == 0");
        assert_eq!(oversized.lane, 1);
        assert_eq!(lanes.staged, 20 << 20);
        lanes.finish(oversized, Ok(()));

        let resumed = lanes.start().expect("small stream resumes once oversized finishes");
        assert_eq!(resumed.lane, 2);
        lanes.finish(resumed, Ok(()));
    }

    #[test]
    fn priorities_share_by_bytes_about_tenfold() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 4096));
        l.lanes.insert(1, Lane::new(1, 4096));
        l.lanes.insert(2, Lane::new(2, 4096)); // real-time: as high
        for _ in 0..400 {
            for id in 0..3 {
                read(&mut l, id, 0, 4096);
            }
        }
        (0..3).for_each(|id| l.submit(id, false));
        let mut started = [0u32; 3];
        for _ in 0..330 {
            let job = l.start().unwrap();
            started[job.lane as usize] += 1;
            l.finish(job, Ok(()));
        }
        // Normal gets about a tenth of what high and real-time get together.
        assert_eq!(started[1] + started[2], 300, "{started:?}");
        assert_eq!(started[0], 30, "{started:?}");
        assert!(started[1].abs_diff(started[2]) <= 1, "{started:?}");
    }

    #[test]
    fn staging_bounds_compressed_bytes_in_flight() {
        let mut l = lanes(100);
        l.lanes.insert(0, Lane::new(0, 64));
        read(&mut l, 0, ZLIB, 60);
        read(&mut l, 0, ZLIB, 60);
        read(&mut l, 0, 0, 1000); // raw: straight to its destination
        l.submit(0, false);
        let first = l.start().unwrap();
        assert!(l.start().is_none(), "60 + 60 > 100");
        l.finish(first, Ok(()));
        let second = l.start().unwrap();
        let raw = l.start().unwrap();
        assert_eq!((second.staging, raw.staging), (60, 0));
        // Alone, a request larger than the buffer still runs.
        read(&mut l, 0, ZLIB, 500);
        l.submit(0, false);
        assert!(l.start().is_none());
        l.finish(second, Ok(()));
        assert!(l.start().is_some());
    }

    #[test]
    fn a_poll_sees_an_entry_written_while_it_waits() {
        let array = status_array(1).cast::<Instance<StatusArray>>();
        // SAFETY: an array we created.
        let entry = || &unsafe { &*array }.state.entries[0];
        entry().store(E_PENDING, Ordering::Release);
        assert!(!wait_written(array, 0, 100), "nothing writes it");
        let at = array as usize;
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2));
            // SAFETY: as above, held until the join.
            unsafe { &*(at as Array) }.state.entries[0].store(S_OK, Ordering::Release);
            wake_pollers();
        });
        assert!(wait_written(array, 0, 5_000_000));
        writer.join().unwrap();
        void(array.cast(), 0x10);
    }

    #[test]
    fn a_status_waits_for_every_earlier_read() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 64));
        let array = status_array(2).cast::<Instance<StatusArray>>();
        let status = |index| {
            add_ref_instance(array);
            Command::Status(Status { array, index, enqueued: 0, submitted: Stamp::now() })
        };
        read(&mut l, 0, 0, 16);
        read(&mut l, 0, 0, 16);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(0));
        read(&mut l, 0, 0, 16);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(1));
        // SAFETY: an array we created.
        for entry in unsafe { &(*array).state.entries }.iter() {
            entry.store(E_PENDING, Ordering::Release);
        }
        l.submit(0, false);
        let [first, second, last] = std::array::from_fn(|_| l.start().unwrap());
        // The last read and the first finish; the second then fails.
        l.finish(last, Ok(()));
        l.finish(first, Ok(()));
        let results = || (result(array.cast(), 0), result(array.cast(), 1));
        assert_eq!(results(), (E_PENDING, E_PENDING));
        l.finish(second, Err(INVALID_DATA));
        assert_eq!(results(), (INVALID_DATA, S_OK));
    }

    #[test]
    fn zlib_then_bcpack() {
        with_test_tables();
        let packed = compress_zlib(&BC4_STREAM);
        let (_dir, file) = file_with(&packed);
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        let options = ZLIB | 4 << 1;
        let mut r = request(options, out.as_mut_ptr().cast(), 16, file, 0, packed.len());
        r.intermediate_size = BC4_STREAM.len() as u32;
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, bc4_blocks());
    }

    /// With the decoded-result store on, a zlib+BCPack request decoded once
    /// is served from the store the next time, with the same bytes. (The
    /// store is the process's: files other tests open after this one may be
    /// served from it too, with their own decoded bytes.)
    #[test]
    fn a_decoded_request_is_served_from_the_cache_the_second_time() {
        with_test_tables();
        let cache = tempfile::tempdir().unwrap().keep();
        use_cache(cache.join("dstorage"));
        let store = store::global().unwrap();
        store.ready_for_test();
        let packed = compress_zlib(&BC4_STREAM);
        let (_dir, file) = file_with(&packed);
        let mut out = [0u8; 16];
        let mut r = request(ZLIB | 4 << 1, out.as_mut_ptr().cast(), 16, file, 0, packed.len());
        r.intermediate_size = BC4_STREAM.len() as u32;
        let (hits, entries) = store.counts_for_test();
        assert_eq!(execute(&r, || ()), Ok(()));
        assert_eq!(out, bc4_blocks());
        let began = std::time::Instant::now();
        while store.counts_for_test().1 == entries {
            assert!(began.elapsed() < Duration::from_secs(10), "never stored");
            std::thread::sleep(Duration::from_millis(5));
        }
        out = [0; 16];
        let mut landed = false;
        assert_eq!(execute(&r, || landed = true), Ok(()));
        assert!(landed);
        assert_eq!(out, bc4_blocks());
        assert!(store.counts_for_test().0 > hits);
    }

    /// BCPack tables we made (uniform models; BC4 index pairs: low 3 bits,
    /// next 3 bits), in a folder kept for the test process.
    fn with_test_tables() {
        static DIR: OnceLock<()> = OnceLock::new();
        DIR.get_or_init(|| {
            let mut t = Vec::new();
            for m in 0..128 {
                let g = m / 16;
                for b in 0..9 {
                    let f: u16 = if b < g + 2 { 1 << (15 - g) } else { 0 };
                    t.extend_from_slice(&f.to_le_bytes());
                }
            }
            t.extend([0; 256 + 64 + 256]);
            t.extend((0..64u8).map(|v| (v & 7) | (v >> 3) << 4));
            t.resize(bcpack::TABLES_SIZE, 0);
            let dir = tempfile::tempdir().unwrap().keep();
            std::fs::write(dir.join("tables.bin"), t).unwrap();
            use_bcpack_tables(dir);
        });
    }

    /// Two BC4 blocks from the format's test encoder: endpoints 10, -3 with
    /// indices p -> p & 7, then the same block plus 1 everywhere.
    const BC4_STREAM: [u8; 88] = [
        0, 0, 0, 0, 0, 0, 0, 0, 5, 5, 5, 5, 4, 4, 4, 4, 1, 1, 1, 1, 0x10, 0x10, 0x10, 0x10, 2, 1,
        0, 0, 0, 0, 0, 0, 0, 0, 0x14, 5, 0x20, 0x68, 0xb0, 0xf8, 3, 3, 2, 2, 0x24, 0x24, 0x24,
        0x24, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 4, 4, 0x10, 0x10, 0x10, 0x10, 0, 0, 0, 0,
        0x20, 0x68, 0xb0, 0xf8, 0x24, 0x24, 0x24, 0x24, 0, 0, 0, 0, 0, 0, 0, 0,
    ];

    /// What `BC4_STREAM` unpacks to.
    fn bc4_blocks() -> [u8; 16] {
        let code = [0u64, 2, 3, 4, 5, 6, 7, 1];
        let block = |e0: u64, e1: u64, add: usize| {
            let bits = (0..16).fold(0, |a, p| a | code[(p + add) & 7] << (16 + 3 * p));
            (e0 | e1 << 8 | bits).to_le_bytes()
        };
        let mut out = [0; 16];
        out[..8].copy_from_slice(&block(138, 125, 0));
        out[8..].copy_from_slice(&block(139, 126, 1));
        out
    }

    #[test]
    fn bcpack_requests_unpack_into_the_destination() {
        with_test_tables();
        let mut contents = pattern(100);
        contents.extend_from_slice(&BC4_STREAM);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        enqueue(queue, &request(4 << 1, out.as_mut_ptr().cast(), 16, file, 100, 88));
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, bc4_blocks());
    }

    /// One synthetic BC2 block: zero predictor/residuals, explicit alpha 8,
    /// black endpoints and rank-zero colour indices (code 2 for every pixel).
    /// Encoded with uniform test models, independently of the built-in tables.
    #[test]
    fn bc2_requests_support_file_memory_and_zlib_sources() {
        with_test_tables();
        let packed = [
            0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 4, 4, 4, 4, 4, 4,
            1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0,
            2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1,
            2, 2, 2, 2, 2, 2, 2, 2, 0, 0, 0, 0, 0, 0, 0, 4,
            4, 4, 4, 4, 5, 5, 1, 1, 4, 16, 4, 1, 1, 0, 0, 1,
            8, 1, 2, 2, 2, 2, 0, 0, 0, 0, 0, 1, 1, 2, 9, 2,
            3, 3, 2, 2, 5, 17, 5, 2, 2, 0, 0,
        ];
        let expected = [0x88u8, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
                        0, 0, 0, 0, 0xaa, 0xaa, 0xaa, 0xaa];
        for memory in [false, true] {
            for zlib in [false, true] {
                let source = if zlib { compress_zlib(&packed) } else { packed.to_vec() };
                let (_dir, file) = file_with(&source);
                let (queue, array) = (new_queue(u64::from(memory)), status_array(1));
                let mut out = [0xa5u8; 16];
                let options = (2 << 1) | if memory { MEMORY_SOURCE } else { 0 }
                    | if zlib { ZLIB } else { 0 };
                let origin = if memory { source.as_ptr().cast() } else { file };
                let mut r = request(options, out.as_mut_ptr().cast(), out.len(), origin, 0, source.len());
                r.intermediate_size = packed.len() as u32;
                enqueue(queue, &r);
                enqueue_status(queue, array, 0);
                void(queue, 0x30);
                assert_eq!(wait(array, 0), S_OK, "memory={memory} zlib={zlib}");
                assert_eq!(out, expected, "memory={memory} zlib={zlib}");
            }
        }
    }

    #[test]
    fn a_closed_queue_completes_nothing() {
        let (_dir, file) = file_with(&pattern(64));
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 0, 16));
        enqueue_status(queue, array, 0);
        void(queue, 0x40);
        void(queue, 0x30);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(result(array, 0), E_PENDING);
        assert_eq!(out, [0; 16]);
    }

    #[test]
    fn physical_page_destinations() {
        use crate::modules::xmem;
        let mut pages = [0usize; 2];
        let mut n = 2;
        assert_eq!(
            xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()),
            1
        );
        // Where the title would see them: a reservation of 64 KiB pages.
        let mapped = xmem::XMemVirtualAlloc(
            std::ptr::null_mut(),
            2 * PAGE,
            0x2000 | 0x2040_0000, // reserve, 64 KiB pages
            0,
            0x04,
        );
        assert!(!mapped.is_null());
        assert_eq!(
            xmem::XMemMapPhysicalPages(mapped, 2, pages.as_ptr()),
            mapped
        );

        let plain = pattern(100);
        let (queue, array) = (new_queue(1), status_array(1));
        let mut r = request(
            PAGE_DESTINATION | MEMORY_SOURCE,
            pages.as_mut_ptr().cast(),
            plain.len(),
            plain.as_ptr().cast(),
            0,
            plain.len(),
        );
        r.page_offset = (PAGE - 40) as u64; // across the page boundary
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        // SAFETY: both pages are mapped read-write.
        let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>().add(PAGE - 40), 100) };
        assert_eq!(seen, plain);
    }
    #[test]
    fn zlib_into_pages_in_place_and_across_allocations() {
        use crate::modules::xmem;
        let allocate = |n: usize| {
            let (mut pages, mut given) = (vec![0usize; n], n);
            assert_eq!(
                xmem::XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()),
                1
            );
            pages
        };
        let (a, b) = (allocate(3), allocate(1));
        let plain = pattern(2 * PAGE + 100);
        let packed = compress_zlib(&plain);
        // One allocation's pages in order (one window), then pages of two
        // (through a buffer), both from 50 bytes into the first.
        let mut destinations = [a.clone(), vec![a[0], a[1], b[0]]];
        let (queue, array) = (new_queue(1), status_array(1));
        for pages in &mut destinations {
            let mut r = request(
                ZLIB | PAGE_DESTINATION | MEMORY_SOURCE,
                pages.as_mut_ptr().cast(),
                plain.len(),
                packed.as_ptr().cast(),
                0,
                packed.len(),
            );
            r.page_offset = 50;
            enqueue(queue, &r);
        }
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        for pages in &destinations {
            let mapped = xmem::XMemVirtualAlloc(
                std::ptr::null_mut(),
                3 * PAGE,
                0x2000 | 0x2040_0000, // reserve, 64 KiB pages
                0,
                0x04,
            );
            assert!(!mapped.is_null());
            assert_eq!(
                xmem::XMemMapPhysicalPages(mapped, 3, pages.as_ptr()),
                mapped
            );
            // SAFETY: all three pages are mapped read-write.
            let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), 3 * PAGE) };
            assert!(seen[..50].iter().all(|&b| b == 0));
            assert_eq!(seen[50..50 + plain.len()], plain);
            assert_eq!(
                xmem::XMemMapPhysicalPages(mapped, 3, std::ptr::null()),
                mapped
            );
        }
        assert_eq!(xmem::XMemFreePhysicalPages(3, a.as_ptr()), 1);
        assert_eq!(xmem::XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }

    #[test]
    fn zlib_inflate_handles_short_exact_empty_and_bad_streams() {
        let plain = pattern(65_537);
        let packed = compress_zlib(&plain);

        // Exact fit.
        let mut exact = vec![0u8; plain.len()];
        assert_eq!(inflate(&packed, &mut exact), Ok(plain.len()));
        assert_eq!(exact, plain);

        // Short stream into a larger buffer passes and returns bytes written;
        // guard bytes outside the slice passed to `inflate` stay untouched.
        let mut larger = vec![0xAA; plain.len() + 64];
        assert_eq!(
            inflate(&packed, &mut larger[..plain.len() + 32]),
            Ok(plain.len())
        );
        assert_eq!(&larger[..plain.len()], &plain[..]);
        assert!(larger[plain.len() + 32..].iter().all(|&b| b == 0xAA));

        // Empty valid stream passes for empty or non-empty destinations.
        let empty = compress_zlib(&[]);
        assert_eq!(inflate(&empty, &mut []), Ok(0));
        let mut scratch = [0x55u8; 4];
        assert_eq!(inflate(&empty, &mut scratch), Ok(0));

        // Oversized stream (destination too small, including empty) fails.
        let mut small = vec![0u8; plain.len() - 1];
        assert_eq!(inflate(&packed, &mut small), Err(INVALID_DATA));
        assert_eq!(inflate(&packed, &mut []), Err(INVALID_DATA));

        // Truncated stream (missing trailer or payload bytes) fails.
        let mut out = vec![0u8; plain.len()];
        assert_eq!(
            inflate(&packed[..packed.len() - 1], &mut out),
            Err(INVALID_DATA)
        );
        assert_eq!(
            inflate(&packed[..packed.len() / 2], &mut out),
            Err(INVALID_DATA)
        );
        assert_eq!(inflate(&[], &mut out), Err(INVALID_DATA));

        // Corrupt Adler-32 trailer fails.
        let mut bad_adler = packed.clone();
        *bad_adler.last_mut().unwrap() ^= 1;
        assert_eq!(inflate(&bad_adler, &mut out), Err(INVALID_DATA));

        // Corrupt header/payload fails, and subsequent valid inflate on the
        // same thread still succeeds (verifies thread-local state reset).
        let mut bad_body = packed.clone();
        bad_body[2] ^= 0xFF;
        assert_eq!(inflate(&bad_body, &mut out), Err(INVALID_DATA));
        assert_eq!(inflate(&packed, &mut out), Ok(plain.len()));
        assert_eq!(out, plain);
    }

    /// The legacy CreateQueue (factory 0x18) takes the description without
    /// options; QueryInterface answers for IUnknown and nulls `*out`
    /// otherwise, and so does DStorageGetFactory for an unknown id.
    #[test]
    fn the_legacy_queue_creation_and_query_interface() {
        let data = pattern(64);
        let (_dir, file) = file_with(&data);
        let create: extern "system" fn(*mut c_void, *const u8, *const Guid, Out) -> HRESULT = call(factory(), 0x18);
        // DSTORAGE_QUEUE_DESC: source type, capacity, priority, name.
        let mut desc = [0u8; 0x18];
        desc[8..10].copy_from_slice(&64u16.to_le_bytes());
        desc[16..].copy_from_slice(&(c"old".as_ptr() as usize).to_le_bytes());
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), desc.as_ptr(), std::ptr::null(), &mut queue), S_OK);
        let array = status_array(1);
        let mut out = [0u8; 16];
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 0, 16));
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, data[..16]);

        type Query = extern "system" fn(*mut c_void, *const Guid, Out) -> HRESULT;
        let other = Guid::new(1, 2, 3, [4; 8]);
        for object in [factory(), queue, array] {
            let mut found = std::ptr::null_mut();
            assert_eq!(call::<Query>(object, 0)(object, &IUNKNOWN, &mut found), S_OK);
            assert_eq!(found, object);
            let mut found = object;
            assert_eq!(call::<Query>(object, 0)(object, &other, &mut found), E_NOINTERFACE);
            assert!(found.is_null());
        }
        let mut found = factory();
        assert_eq!(call::<Query>(found, 0)(found, &FACTORY, &mut found), S_OK);
        assert_eq!(found, factory());
        let mut f = factory();
        assert_eq!(DStorageGetFactory(&other, &mut f), E_NOINTERFACE);
        assert!(f.is_null());
        void(queue, 0x40);
        void(queue, 0x10); // the reference QueryInterface took
    }

    /// Spare buffers are kept while the bytes kept
    /// stay within the budget, counted again when one leaves, and not bounded
    /// at all with none.
    #[test]
    fn spare_buffers_are_kept_within_the_budget() {
        assert!(within(0, 100, 0), "no budget: no bound");
        assert!(within(900, 100, 1000));
        assert!(!within(901, 100, 1000));
        assert!(!within(u64::MAX, 100, 1000), "no wraparound");
        let kept = AtomicU64::new(10);
        let budget = 260;
        assert!(scratch_keep(&kept, 100, budget));
        assert!(scratch_keep(&kept, 100, budget));
        assert!(!scratch_keep(&kept, 100, budget), "a third does not fit");
        assert_eq!(kept.load(Ordering::Relaxed), 210, "and is not counted");
        scratch_left(&kept, 100);
        assert!(scratch_keep(&kept, 100, budget), "room again");
        assert!(scratch_keep(&kept, 1 << 40, 0), "no budget, no bound");
        scratch_left(&kept, 1 << 40);
        scratch_left(&kept, 200);
        assert_eq!(kept.load(Ordering::Relaxed), 10);
    }

    /// A buffer a request is done with is the next request's (the pages are
    /// already in the working set), zeroed again as `vec![0; len]` was; one
    /// larger than the spare ones is made, and one past the most a worker
    /// keeps is not kept.
    #[test]
    fn a_spare_buffer_is_reused_zeroed_and_counted_while_kept() {
        let spare = || SPARE.with_borrow(|s| s.0.len());
        // On a thread of its own: the spare buffers are the thread's. (The
        // total kept is shared with the other tests' workers, so it is only
        // bounded from below here.)
        std::thread::spawn(move || {
            let mut first = Scratch::zeroed(100_000);
            first.fill(0xAB);
            let at = first.as_ptr();
            let capacity = first.bytes.capacity();
            drop(first);
            assert_eq!(spare(), 1, "kept");
            assert!(KEPT.load(Ordering::Relaxed) >= capacity as u64, "and counted");
            let second = Scratch::zeroed(90_000);
            assert_eq!(second.as_ptr(), at, "the same memory");
            assert_eq!(second.len(), 90_000);
            assert!(second.iter().all(|&b| b == 0), "zeroed again");
            assert_eq!(spare(), 0, "in use, not spare");
            drop(second);
            // Larger than any spare one: another buffer, and both are kept.
            let big = Scratch::zeroed(capacity + 1);
            assert!(big.iter().all(|&b| b == 0));
            drop(big);
            assert_eq!(spare(), 2);
            // Past the most a worker keeps: made and let go, never kept.
            let huge = Scratch::zeroed(SPARE_MAX + 1);
            assert!(!huge.keep);
            drop(huge);
            assert_eq!(spare(), 2);
        })
        .join()
        .expect("the worker");
    }

    /// A worker keeps three spare buffers at most; the rest are let go at the
    /// end of their requests (the budget's own rules are tested above).
    #[test]
    fn a_worker_keeps_three_spare_buffers_at_most() {
        std::thread::spawn(|| {
            let held: Vec<Scratch> = (0..SPARE_COUNT + 2).map(|_| Scratch::zeroed(70_000)).collect();
            drop(held);
            assert_eq!(SPARE.with_borrow(|s| s.0.len()), SPARE_COUNT);
        })
        .join()
        .expect("the worker");
    }

    /// From the port source: the queue's table has spare slots past the ones the title
    /// calls, each its own logging stub, so a newer method never jumps past
    /// the table.
    #[test]
    fn the_queue_table_has_room_after_its_last_method() {
        let table = &QUEUE_VTABLE.0;
        assert!(table.len() >= 16, "{} slots", table.len());
        let spares = &table[12..];
        assert!(spares.iter().all(|f| !f.is_null()));
        for (i, f) in spares.iter().enumerate() {
            assert!(!spares[..i].contains(f), "slot {} repeats", 12 + i);
        }
    }

    /// From the port source: its staging charge (`DARNER_PORTED_STAGING_CHARGE`) counts
    /// plain file reads and the overlapping decode buffers.
    #[test]
    fn the_ported_staging_gate_charges_plain_files_and_the_overlapping_decode_buffers() {
        let base = Request {
            options: 0,
            destination: std::ptr::null_mut(),
            page_offset: 0,
            destination_size: 64 << 20,
            source: std::ptr::null(),
            offset: 0,
            source_size: 8 << 20,
            intermediate_size: 24 << 20,
            tag: 0,
            name: std::ptr::null(),
        };
        let size = |options| ported_staging_bytes(&Request { options, ..base });
        assert_eq!(size(0) * 4, STAGING);
        assert_eq!(size(MEMORY_SOURCE), 0);
        assert_eq!(size(ZLIB), 8 << 20);
        assert_eq!(size(ZLIB | 2), STAGING);
        assert_eq!(size(MEMORY_SOURCE | ZLIB | 2), 24 << 20);
    }

    #[test]
    fn adaptive_queue_clamps_on_spike_and_fast_recovers() {
        let profile = DriveProfile { l_base_us: 400.0, safe_ceiling: 96, spike_threshold_us: 3500.0 };
        let mut q = AdaptiveQueue::with_profile(profile);
        assert_eq!(q.limit(), 96);

        // Baseline batch near L_base stays at safe_ceiling.
        for _ in 0..4 {
            q.observe(420.0);
        }
        assert_eq!(q.limit(), 96);

        // Rising derivative (ΔL > 0.4 * 400) triggers immediate pre-saturation clamp.
        for _ in 0..4 {
            q.observe(700.0);
        }
        assert_eq!(q.limit(), 48);

        // 1 calm batch is not enough; 2 consecutive calm batches fast-recover to safe_ceiling.
        for _ in 0..4 {
            q.observe(450.0);
        }
        assert_eq!(q.limit(), 48);
        for _ in 0..4 {
            q.observe(450.0);
        }
        assert_eq!(q.limit(), 96);

        // Sustained low latency opens probe window up to 128.
        for _ in 0..16 {
            q.observe(380.0);
        }
        assert_eq!(q.limit(), 128);
    }
}

/// Sizes and offsets as the console lays them out.
#[cfg(test)]
mod abi {
    use super::*;

    #[test]
    fn layouts_match_the_console() {
        assert_layout!(QueueDesc, 32, {
            source_type: 0, capacity: 8, priority: 10, name: 16, options: 24,
        });
        assert_layout!(Request, 72, {
            options: 0, destination: 8, page_offset: 16, destination_size: 24, source: 32,
            offset: 40, source_size: 48, intermediate_size: 52, tag: 56, name: 64,
        });
        // DSTORAGE_ERROR_RECORD: FirstFailure at 8, its request arm at 16.
        assert_layout!(ErrorRecord, 656, {
            failure_count: 0, hresult: 8, command_type: 12, options: 16, destination: 24,
            destination_size: 32, filename: 36, file_offset: 560, source: 568,
            source_size: 576, tag: 584, name: 592,
        });
    }
}
