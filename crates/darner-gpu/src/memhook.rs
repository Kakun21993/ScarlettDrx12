//! Who owns the D3D12 memory (`DARNER_MEM_OWNERS=1`, a diagnostic, off by
//! default): the device's resource and heap creation methods are patched in
//! its vtable to note each block's size, heap type and call stack (raw
//! addresses in darner.exe), and the Release of resources and heaps to take
//! a block off when its last reference goes. Every 30 s the live bytes by
//! call stack are logged, largest first, with the stacks as darner.exe
//! offsets (resolved afterwards against darner.pdb).
//!
//! With `DARNER_RAM_CENSUS=1` the same creation entries (and
//! `CreatePlacedResource`) are patched to reach each new resource's vtable,
//! whose `Map`, `Unmap` and `Release` are patched in turn to tell
//! `crate::ramcensus` where resources are mapped for the CPU. The owners'
//! book is kept only with `DARNER_MEM_OWNERS=1`.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, Interface};

const FRAMES: usize = 10;
type Stack = [u32; FRAMES];

#[derive(Default)]
struct Owner {
    live: u64,
    live_n: u64,
    made: u64,
    made_n: u64,
}

#[derive(Default)]
struct Book {
    /// (stack, heap type) -> what it holds.
    owners: HashMap<(Stack, i32), Owner>,
    /// object -> (stack, heap type, bytes).
    objects: HashMap<usize, (Stack, i32, u64)>,
}

static BOOK: Mutex<Option<Book>> = Mutex::new(None);
static BASE: AtomicUsize = AtomicUsize::new(0);
static LOGGED: AtomicU64 = AtomicU64::new(0);

/// Original entries: CreateCommittedResource, CreateHeap, CreateCommittedResource1,
/// CreateHeap1, CreateCommittedResource2, CreateCommittedResource3, CreatePlacedResource.
static ORIG: [AtomicUsize; 7] = [const { AtomicUsize::new(0) }; 7];
/// Patched Release entries: (vtable, original Release).
static RELEASES: [(AtomicUsize, AtomicUsize); 16] = [const { (AtomicUsize::new(0), AtomicUsize::new(0)) }; 16];
/// Patched Map and Unmap entries of resources (census): (vtable, original
/// Map, original Unmap).
static MAPS: [(AtomicUsize, AtomicUsize, AtomicUsize); 16] = [const { (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0)) }; 16];
/// Whether the owners' book is kept (`DARNER_MEM_OWNERS=1`).
static OWNERS: AtomicBool = AtomicBool::new(false);
/// Whether resources' mappings are told the census (`DARNER_RAM_CENSUS=1`).
static MAPPINGS: AtomicBool = AtomicBool::new(false);

fn stack() -> Stack {
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    let mut raw = [std::ptr::null_mut::<c_void>(); FRAMES + 2];
    // SAFETY: a writable array of that many pointers.
    let n = unsafe { RtlCaptureStackBackTrace(2, raw.len() as u32, raw.as_mut_ptr(), std::ptr::null_mut()) } as usize;
    let base = BASE.load(Relaxed);
    let mut s = [0u32; FRAMES];
    for (i, f) in raw[..n.min(FRAMES)].iter().enumerate() {
        s[i] = (*f as usize).wrapping_sub(base).min(u32::MAX as usize) as u32;
    }
    s
}

/// Patches the Release (IUnknown slot 2) of `object`'s vtable once.
unsafe fn hook_release(object: *mut c_void) {
    // SAFETY: a live COM object: its first word is its vtable.
    let vtable = unsafe { *(object as *const usize) };
    if RELEASES.iter().any(|(v, _)| v.load(Relaxed) == vtable) {
        return;
    }
    static PATCHING: Mutex<()> = Mutex::new(());
    let _held = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
    if RELEASES.iter().any(|(v, _)| v.load(Relaxed) == vtable) {
        return;
    }
    let Some((v, o)) = RELEASES.iter().find(|(v, _)| v.load(Relaxed) == 0) else { return };
    let slot = (vtable + 2 * size_of::<usize>()) as *mut usize;
    // SAFETY: the vtable's Release slot. The original is noted, and the
    // vtable listed, before the slot points at `release`.
    unsafe {
        o.store(*slot, Relaxed);
        v.store(vtable, Relaxed);
        patch(slot, release as *const () as usize);
    }
}

unsafe fn patch(slot: *mut usize, to: usize) {
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
    let mut old = 0;
    // SAFETY: one pointer-sized slot of a vtable in a loaded module.
    unsafe {
        VirtualProtect(slot as *const c_void, size_of::<usize>(), PAGE_READWRITE, &mut old);
        *slot = to;
        VirtualProtect(slot as *const c_void, size_of::<usize>(), old, &mut old);
    }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as in `hook_release`.
    let vtable = unsafe { *(this as *const usize) };
    let orig = RELEASES.iter().find(|(v, _)| v.load(Relaxed) == vtable).map_or(0, |(_, o)| o.load(Relaxed));
    // SAFETY: the original Release of this vtable.
    let f: unsafe extern "system" fn(*mut c_void) -> u32 = unsafe { std::mem::transmute(orig) };
    let n = unsafe { f(this) };
    if n == 0 && MAPPINGS.load(Relaxed) {
        crate::ramcensus::maps::gone(this as usize);
    }
    if n == 0
        && let Ok(mut book) = BOOK.lock()
        && let Some(book) = book.as_mut()
        && let Some((s, t, bytes)) = book.objects.remove(&(this as usize))
        && let Some(o) = book.owners.get_mut(&(s, t))
    {
        o.live = o.live.saturating_sub(bytes);
        o.live_n = o.live_n.saturating_sub(1);
    }
    n
}

fn note(out: *mut *mut c_void, hr: HRESULT, kind: i32, bytes: u64) {
    if hr.is_err() || out.is_null() {
        return;
    }
    // SAFETY: the created object's out pointer, written on success.
    let object = unsafe { *out };
    if object.is_null() {
        return;
    }
    unsafe { hook_release(object) };
    let s = stack();
    {
        let mut held = BOOK.lock().unwrap_or_else(|e| e.into_inner());
        let book = held.get_or_insert_with(Book::default);
        let o = book.owners.entry((s, kind)).or_default();
        o.live += bytes;
        o.live_n += 1;
        o.made += bytes;
        o.made_n += 1;
        book.objects.insert(object as usize, (s, kind, bytes));
    }
    log();
}

/// A creation call returned: into the owners' book (`what` gives its kind
/// and bytes, asked only then) and, for a resource, its vtable's `Map` and
/// `Unmap` patched for the census.
fn seen(out: *mut *mut c_void, hr: HRESULT, resource: bool, what: impl FnOnce() -> (i32, u64)) {
    if OWNERS.load(Relaxed) {
        let (kind, bytes) = what();
        note(out, hr, kind, bytes);
    }
    if resource {
        mapped_later(out, hr);
    }
}

/// A resource made: its vtable's `Map`, `Unmap` and `Release` patched for
/// the census, if it is on.
fn mapped_later(out: *mut *mut c_void, hr: HRESULT) {
    if MAPPINGS.load(Relaxed) && hr.is_ok() && !out.is_null() {
        // SAFETY: the created object's out pointer, written on success.
        let object = unsafe { *out };
        if !object.is_null() {
            // SAFETY: a live resource just made.
            unsafe {
                hook_release(object);
                hook_map(object);
            }
        }
    }
}

/// Patches `Map` and `Unmap` of `object`'s vtable (an `ID3D12Resource`'s)
/// once.
unsafe fn hook_map(object: *mut c_void) {
    // SAFETY: a live COM object: its first word is its vtable.
    let vtable = unsafe { *(object as *const usize) };
    if MAPS.iter().any(|(v, _, _)| v.load(Relaxed) == vtable) {
        return;
    }
    static PATCHING: Mutex<()> = Mutex::new(());
    let _held = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
    if MAPS.iter().any(|(v, _, _)| v.load(Relaxed) == vtable) {
        return;
    }
    let Some((v, m, u)) = MAPS.iter().find(|(v, _, _)| v.load(Relaxed) == 0) else { return };
    let map_slot = (vtable + std::mem::offset_of!(ID3D12Resource_Vtbl, Map)) as *mut usize;
    let unmap_slot = (vtable + std::mem::offset_of!(ID3D12Resource_Vtbl, Unmap)) as *mut usize;
    // SAFETY: the vtable's Map and Unmap slots. The originals are noted, and
    // the vtable listed, before the slots point at ours.
    unsafe {
        m.store(*map_slot, Relaxed);
        u.store(*unmap_slot, Relaxed);
        v.store(vtable, Relaxed);
        patch(map_slot, map as *const () as usize);
        patch(unmap_slot, unmap as *const () as usize);
    }
}

/// The original entries of `this`'s vtable: Map and Unmap.
fn map_originals(this: *mut c_void) -> (usize, usize) {
    // SAFETY: a live resource whose vtable was patched.
    let vtable = unsafe { *(this as *const usize) };
    MAPS.iter().find(|(v, _, _)| v.load(Relaxed) == vtable).map_or((0, 0), |(_, m, u)| (m.load(Relaxed), u.load(Relaxed)))
}

/// What the census is told of a resource's first mapping: its heap kind
/// (`ramcensus::maps::KINDS`) and the bytes the pointer covers (a buffer's
/// width; a texture's whole allocation, an upper bound).
fn map_shape(this: *mut c_void) -> (u8, usize) {
    // SAFETY: a live resource.
    let Some(resource) = (unsafe { ID3D12Resource::from_raw_borrowed(&this) }) else { return (5, 0) };
    let mut props = D3D12_HEAP_PROPERTIES::default();
    // SAFETY: plain queries of a live resource.
    let kind = match unsafe { resource.GetHeapProperties(Some(&mut props), None) } {
        Ok(()) => match props.Type {
            D3D12_HEAP_TYPE_UPLOAD => 0,
            D3D12_HEAP_TYPE_READBACK => 1,
            D3D12_HEAP_TYPE_GPU_UPLOAD => 2,
            D3D12_HEAP_TYPE_CUSTOM if props.CPUPageProperty == D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE => 3,
            D3D12_HEAP_TYPE_CUSTOM if props.CPUPageProperty == D3D12_CPU_PAGE_PROPERTY_WRITE_BACK => 4,
            _ => 5,
        },
        Err(_) => 5,
    };
    let desc = unsafe { resource.GetDesc() };
    let len = if desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        desc.Width as usize
    } else {
        // SAFETY: the resource's own device and description.
        let mut device: Option<ID3D12Device> = None;
        match unsafe { resource.GetDevice(&mut device) } {
            Ok(()) => device.map_or(0, |d| unsafe { d.GetResourceAllocationInfo(0, &[desc]) }.SizeInBytes as usize),
            Err(_) => 0,
        }
    };
    (kind, len)
}

/// In place of `ID3D12Resource::Map`.
unsafe extern "system" fn map(this: Ptr, subresource: u32, range: *const D3D12_RANGE, data: *mut Ptr) -> HRESULT {
    type F = unsafe extern "system" fn(Ptr, u32, *const D3D12_RANGE, *mut Ptr) -> HRESULT;
    let (orig, _) = map_originals(this);
    // SAFETY: the original Map of this vtable.
    let hr = unsafe { std::mem::transmute::<usize, F>(orig)(this, subresource, range, data) };
    if hr.is_ok() {
        // SAFETY: written by the call on success where asked for.
        let at = if data.is_null() { 0 } else { unsafe { *data as usize } };
        let (kind, len, site) = if crate::ramcensus::maps::known(this as usize, subresource) {
            (0, 0, [0; crate::ramcensus::maps::FRAMES])
        } else {
            let (kind, len) = map_shape(this);
            (kind, len, call_site())
        };
        crate::ramcensus::maps::mapped(this as usize, subresource, at, len, kind, site);
    }
    hr
}

/// In place of `ID3D12Resource::Unmap`.
unsafe extern "system" fn unmap(this: Ptr, subresource: u32, range: *const D3D12_RANGE) {
    type F = unsafe extern "system" fn(Ptr, u32, *const D3D12_RANGE);
    let (_, orig) = map_originals(this);
    // SAFETY: the original Unmap of this vtable.
    unsafe { std::mem::transmute::<usize, F>(orig)(this, subresource, range) };
    crate::ramcensus::maps::unmapped(this as usize, subresource);
}

/// The return addresses of `map`'s caller and theirs (raw).
#[inline(never)]
fn call_site() -> [usize; crate::ramcensus::maps::FRAMES] {
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    let mut raw = [std::ptr::null_mut::<c_void>(); crate::ramcensus::maps::FRAMES];
    // SAFETY: a writable array of that many pointers; skips this function
    // and `map`.
    let n = unsafe { RtlCaptureStackBackTrace(2, raw.len() as u32, raw.as_mut_ptr(), std::ptr::null_mut()) } as usize;
    std::array::from_fn(|i| if i < n { raw[i] as usize } else { 0 })
}

fn resource_bytes(this: *mut c_void, desc: *const D3D12_RESOURCE_DESC) -> u64 {
    // SAFETY: the device the call was made on; the description the caller gave.
    unsafe {
        let Some(device) = ID3D12Device::from_raw_borrowed(&this) else { return 0 };
        device.GetResourceAllocationInfo(0, &[*desc]).SizeInBytes
    }
}

fn kind_of(props: *const D3D12_HEAP_PROPERTIES) -> i32 {
    if props.is_null() {
        return 0;
    }
    // SAFETY: the caller's heap properties.
    let p = unsafe { &*props };
    if p.Type == D3D12_HEAP_TYPE_CUSTOM {
        // 40 + page property (WRITE_COMBINE 2, WRITE_BACK 3) + 10 * pool (L0 1, L1 2)
        40 + p.CPUPageProperty.0 + 10 * p.MemoryPoolPreference.0
    } else {
        p.Type.0
    }
}

type Ptr = *mut c_void;

unsafe extern "system" fn committed(this: Ptr, props: *const D3D12_HEAP_PROPERTIES, flags: u32, desc: *const D3D12_RESOURCE_DESC, state: i32, clear: Ptr, iid: *const GUID, out: *mut Ptr) -> HRESULT {
    type F = unsafe extern "system" fn(Ptr, *const D3D12_HEAP_PROPERTIES, u32, *const D3D12_RESOURCE_DESC, i32, Ptr, *const GUID, *mut Ptr) -> HRESULT;
    // SAFETY: the original entry, same signature.
    let hr = unsafe { std::mem::transmute::<usize, F>(ORIG[0].load(Relaxed))(this, props, flags, desc, state, clear, iid, out) };
    seen(out, hr, true, || (kind_of(props), resource_bytes(this, desc)));
    hr
}

unsafe extern "system" fn heap(this: Ptr, desc: *const D3D12_HEAP_DESC, iid: *const GUID, out: *mut Ptr) -> HRESULT {
    type F = unsafe extern "system" fn(Ptr, *const D3D12_HEAP_DESC, *const GUID, *mut Ptr) -> HRESULT;
    let hr = unsafe { std::mem::transmute::<usize, F>(ORIG[1].load(Relaxed))(this, desc, iid, out) };
    // SAFETY: the caller's heap description.
    seen(out, hr, false, || unsafe { (100 + kind_of(&(*desc).Properties), (*desc).SizeInBytes) });
    hr
}

unsafe extern "system" fn committed1(this: Ptr, props: *const D3D12_HEAP_PROPERTIES, flags: u32, desc: *const D3D12_RESOURCE_DESC, state: i32, clear: Ptr, session: Ptr, iid: *const GUID, out: *mut Ptr) -> HRESULT {
    type F = unsafe extern "system" fn(Ptr, *const D3D12_HEAP_PROPERTIES, u32, *const D3D12_RESOURCE_DESC, i32, Ptr, Ptr, *const GUID, *mut Ptr) -> HRESULT;
    let hr = unsafe { std::mem::transmute::<usize, F>(ORIG[2].load(Relaxed))(this, props, flags, desc, state, clear, session, iid, out) };
    seen(out, hr, true, || (kind_of(props), resource_bytes(this, desc)));
    hr
}

unsafe extern "system" fn heap1(this: Ptr, desc: *const D3D12_HEAP_DESC, session: Ptr, iid: *const GUID, out: *mut Ptr) -> HRESULT {
    type F = unsafe extern "system" fn(Ptr, *const D3D12_HEAP_DESC, Ptr, *const GUID, *mut Ptr) -> HRESULT;
    let hr = unsafe { std::mem::transmute::<usize, F>(ORIG[3].load(Relaxed))(this, desc, session, iid, out) };
    // SAFETY: the caller's heap description.
    seen(out, hr, false, || unsafe { (100 + kind_of(&(*desc).Properties), (*desc).SizeInBytes) });
    hr
}

/// CreatePlacedResource: patched for the census's mappings only (the owners'
/// book counts placed resources in their heaps).
unsafe extern "system" fn placed(this: Ptr, heap: Ptr, offset: u64, desc: *const D3D12_RESOURCE_DESC, state: i32, clear: Ptr, iid: *const GUID, out: *mut Ptr) -> HRESULT {
    type F = unsafe extern "system" fn(Ptr, Ptr, u64, *const D3D12_RESOURCE_DESC, i32, Ptr, *const GUID, *mut Ptr) -> HRESULT;
    let hr = unsafe { std::mem::transmute::<usize, F>(ORIG[6].load(Relaxed))(this, heap, offset, desc, state, clear, iid, out) };
    mapped_later(out, hr);
    hr
}

/// CreateCommittedResource2: a RESOURCE_DESC1 begins with a RESOURCE_DESC.
unsafe extern "system" fn committed2(this: Ptr, props: *const D3D12_HEAP_PROPERTIES, flags: u32, desc: *const D3D12_RESOURCE_DESC, state: i32, clear: Ptr, session: Ptr, iid: *const GUID, out: *mut Ptr) -> HRESULT {
    type F = unsafe extern "system" fn(Ptr, *const D3D12_HEAP_PROPERTIES, u32, *const D3D12_RESOURCE_DESC, i32, Ptr, Ptr, *const GUID, *mut Ptr) -> HRESULT;
    let hr = unsafe { std::mem::transmute::<usize, F>(ORIG[4].load(Relaxed))(this, props, flags, desc, state, clear, session, iid, out) };
    seen(out, hr, true, || (kind_of(props), resource_bytes(this, desc)));
    hr
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn committed3(this: Ptr, props: *const D3D12_HEAP_PROPERTIES, flags: u32, desc: *const D3D12_RESOURCE_DESC, layout: i32, clear: Ptr, session: Ptr, n: u32, formats: Ptr, iid: *const GUID, out: *mut Ptr) -> HRESULT {
    type F = unsafe extern "system" fn(Ptr, *const D3D12_HEAP_PROPERTIES, u32, *const D3D12_RESOURCE_DESC, i32, Ptr, Ptr, u32, Ptr, *const GUID, *mut Ptr) -> HRESULT;
    let hr = unsafe { std::mem::transmute::<usize, F>(ORIG[5].load(Relaxed))(this, props, flags, desc, layout, clear, session, n, formats, iid, out) };
    seen(out, hr, true, || (kind_of(props), resource_bytes(this, desc)));
    hr
}

fn kind_name(k: i32) -> String {
    let (heap, k) = if k >= 100 { ("heap ", k - 100) } else { ("", k) };
    let t = match k {
        1 => "DEFAULT".to_owned(),
        2 => "UPLOAD".to_owned(),
        3 => "READBACK".to_owned(),
        5 => "GPU_UPLOAD".to_owned(),
        k if k >= 40 => format!("CUSTOM page {} pool L{}", (k - 40) % 10, (k - 40) / 10 - 1),
        k => format!("type {k}"),
    };
    format!("{heap}{t}")
}

fn log() {
    let now = crate::host::now_ms();
    let last = LOGGED.load(Relaxed);
    if now < last + 30_000 || LOGGED.compare_exchange(last, now, Relaxed, Relaxed).is_err() {
        return;
    }
    let book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(book) = book.as_ref() else { return };
    let mut by_kind: HashMap<i32, (u64, u64)> = HashMap::new();
    for ((_, k), o) in &book.owners {
        let e = by_kind.entry(*k).or_default();
        e.0 += o.live;
        e.1 += o.live_n;
    }
    let mut kinds: Vec<_> = by_kind.into_iter().collect();
    kinds.sort_by_key(|(_, (b, _))| std::cmp::Reverse(*b));
    let kinds: Vec<String> = kinds.iter().map(|(k, (b, n))| format!("{} {} MB in {n}", kind_name(*k), b >> 20)).collect();
    tracing::info!(kinds = %kinds.join("; "), "D3D12 memory by heap type, live (DARNER_MEM_OWNERS)");
    let mut owners: Vec<_> = book.owners.iter().filter(|(_, o)| o.live >= 16 << 20).collect();
    owners.sort_by_key(|(_, o)| std::cmp::Reverse(o.live));
    for (i, ((s, k), o)) in owners.iter().take(25).enumerate() {
        let frames: Vec<String> = s.iter().filter(|&&f| f != 0 && f != u32::MAX).map(|f| format!("{f:x}")).collect();
        tracing::info!(
            rank = i + 1,
            kind = %kind_name(*k),
            live_mb = o.live >> 20,
            live_n = o.live_n,
            made_mb = o.made >> 20,
            made_n = o.made_n,
            stack = %frames.join(","),
            "D3D12 memory owner (DARNER_MEM_OWNERS; stack = darner.exe offsets)"
        );
    }
}

/// For `crate::ramcensus`: live bytes of committed resources and heaps in
/// the PC's memory, write-combined (UPLOAD, custom L0 write-combined) and
/// write-back (READBACK, custom L0 write-back), and of GPU_UPLOAD (card
/// memory the CPU maps); `None` unless `DARNER_MEM_OWNERS=1`. Placed
/// resources are in their heaps' bytes.
pub(crate) fn cpu_side_bytes() -> Option<[u64; 3]> {
    let book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
    let book = book.as_ref()?;
    let mut out = [0u64; 3];
    for (&(_, kind), owner) in &book.owners {
        let k = if kind >= 100 { kind - 100 } else { kind };
        let slot = match k {
            // UPLOAD; custom (40 + page + 10 * pool) in L0, write-combined.
            2 | 52 => 0,
            // READBACK; custom in L0, write-back.
            3 | 53 => 1,
            5 => 2,
            _ => continue,
        };
        out[slot] += owner.live;
    }
    Some(out)
}

/// Patches `device`'s vtable (shared by every device of the driver) if
/// `DARNER_MEM_OWNERS=1` or `DARNER_RAM_CENSUS=1`.
pub fn install(device: &ID3D12Device) {
    let owners = std::env::var_os("DARNER_MEM_OWNERS").is_some_and(|v| v == "1");
    let census = crate::ramcensus::on();
    if !owners && !census {
        return;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        OWNERS.store(owners, Relaxed);
        MAPPINGS.store(census, Relaxed);
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        // SAFETY: the exe's own module.
        BASE.store(unsafe { GetModuleHandleW(std::ptr::null()) } as usize, Relaxed);
        let vtable = unsafe { *(device.as_raw() as *const usize) };
        let at = |offset: usize| (vtable + offset) as *mut usize;
        let mut slots: Vec<(usize, usize, usize)> = vec![
            (std::mem::offset_of!(ID3D12Device_Vtbl, CreateCommittedResource), 0, committed as *const () as usize),
            (std::mem::offset_of!(ID3D12Device_Vtbl, CreateHeap), 1, heap as *const () as usize),
        ];
        if device.cast::<ID3D12Device4>().is_ok() {
            slots.push((std::mem::offset_of!(ID3D12Device4_Vtbl, CreateCommittedResource1), 2, committed1 as *const () as usize));
            slots.push((std::mem::offset_of!(ID3D12Device4_Vtbl, CreateHeap1), 3, heap1 as *const () as usize));
        }
        if device.cast::<ID3D12Device8>().is_ok() {
            slots.push((std::mem::offset_of!(ID3D12Device8_Vtbl, CreateCommittedResource2), 4, committed2 as *const () as usize));
        }
        if device.cast::<ID3D12Device10>().is_ok() {
            slots.push((std::mem::offset_of!(ID3D12Device10_Vtbl, CreateCommittedResource3), 5, committed3 as *const () as usize));
        }
        if census {
            slots.push((std::mem::offset_of!(ID3D12Device_Vtbl, CreatePlacedResource), 6, placed as *const () as usize));
        }
        for (offset, i, to) in slots {
            // SAFETY: a slot of the device's vtable, within the interface the device answers to.
            unsafe {
                ORIG[i].store(*at(offset), Relaxed);
                patch(at(offset), to);
            }
        }
        if owners {
            tracing::info!(base = format_args!("{:#x}", BASE.load(Relaxed)), "D3D12 memory owners counted (DARNER_MEM_OWNERS=1): creation and release patched");
        }
        if census {
            tracing::info!("ram census: D3D12 resources' Map, Unmap and Release patched as they are made (DARNER_RAM_CENSUS=1)");
        }
    });
}
