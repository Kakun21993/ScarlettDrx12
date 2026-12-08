//! Who owns the D3D12 memory (`DARNER_MEM_OWNERS=1`, a diagnostic, off by
//! default): the device's resource and heap creation methods are patched in
//! its vtable to note each block's size, heap type and call stack (raw
//! addresses in darner.exe), and the Release of resources and heaps to take
//! a block off when its last reference goes. Every 30 s the live bytes by
//! call stack are logged, largest first, with the stacks as darner.exe
//! offsets (resolved afterwards against darner.pdb).

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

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
    note(out, hr, kind_of(props), resource_bytes(this, desc));
    hr
}

unsafe extern "system" fn heap(this: Ptr, desc: *const D3D12_HEAP_DESC, iid: *const GUID, out: *mut Ptr) -> HRESULT {
    type F = unsafe extern "system" fn(Ptr, *const D3D12_HEAP_DESC, *const GUID, *mut Ptr) -> HRESULT;
    let hr = unsafe { std::mem::transmute::<usize, F>(ORIG[1].load(Relaxed))(this, desc, iid, out) };
    // SAFETY: the caller's heap description.
    let (k, n) = unsafe { (kind_of(&(*desc).Properties), (*desc).SizeInBytes) };
    note(out, hr, 100 + k, n);
    hr
}

unsafe extern "system" fn committed1(this: Ptr, props: *const D3D12_HEAP_PROPERTIES, flags: u32, desc: *const D3D12_RESOURCE_DESC, state: i32, clear: Ptr, session: Ptr, iid: *const GUID, out: *mut Ptr) -> HRESULT {
    type F = unsafe extern "system" fn(Ptr, *const D3D12_HEAP_PROPERTIES, u32, *const D3D12_RESOURCE_DESC, i32, Ptr, Ptr, *const GUID, *mut Ptr) -> HRESULT;
    let hr = unsafe { std::mem::transmute::<usize, F>(ORIG[2].load(Relaxed))(this, props, flags, desc, state, clear, session, iid, out) };
    note(out, hr, kind_of(props), resource_bytes(this, desc));
    hr
}

unsafe extern "system" fn heap1(this: Ptr, desc: *const D3D12_HEAP_DESC, session: Ptr, iid: *const GUID, out: *mut Ptr) -> HRESULT {
    type F = unsafe extern "system" fn(Ptr, *const D3D12_HEAP_DESC, Ptr, *const GUID, *mut Ptr) -> HRESULT;
    let hr = unsafe { std::mem::transmute::<usize, F>(ORIG[3].load(Relaxed))(this, desc, session, iid, out) };
    let (k, n) = unsafe { (kind_of(&(*desc).Properties), (*desc).SizeInBytes) };
    note(out, hr, 100 + k, n);
    hr
}

/// CreateCommittedResource2: a RESOURCE_DESC1 begins with a RESOURCE_DESC.
unsafe extern "system" fn committed2(this: Ptr, props: *const D3D12_HEAP_PROPERTIES, flags: u32, desc: *const D3D12_RESOURCE_DESC, state: i32, clear: Ptr, session: Ptr, iid: *const GUID, out: *mut Ptr) -> HRESULT {
    type F = unsafe extern "system" fn(Ptr, *const D3D12_HEAP_PROPERTIES, u32, *const D3D12_RESOURCE_DESC, i32, Ptr, Ptr, *const GUID, *mut Ptr) -> HRESULT;
    let hr = unsafe { std::mem::transmute::<usize, F>(ORIG[4].load(Relaxed))(this, props, flags, desc, state, clear, session, iid, out) };
    note(out, hr, kind_of(props), resource_bytes(this, desc));
    hr
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn committed3(this: Ptr, props: *const D3D12_HEAP_PROPERTIES, flags: u32, desc: *const D3D12_RESOURCE_DESC, layout: i32, clear: Ptr, session: Ptr, n: u32, formats: Ptr, iid: *const GUID, out: *mut Ptr) -> HRESULT {
    type F = unsafe extern "system" fn(Ptr, *const D3D12_HEAP_PROPERTIES, u32, *const D3D12_RESOURCE_DESC, i32, Ptr, Ptr, u32, Ptr, *const GUID, *mut Ptr) -> HRESULT;
    let hr = unsafe { std::mem::transmute::<usize, F>(ORIG[5].load(Relaxed))(this, props, flags, desc, layout, clear, session, n, formats, iid, out) };
    note(out, hr, kind_of(props), resource_bytes(this, desc));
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

/// Patches `device`'s vtable (shared by every device of the driver) if
/// `DARNER_MEM_OWNERS=1`.
pub fn install(device: &ID3D12Device) {
    if std::env::var_os("DARNER_MEM_OWNERS").is_none_or(|v| v != "1") {
        return;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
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
        for (offset, i, to) in slots {
            // SAFETY: a slot of the device's vtable, within the interface the device answers to.
            unsafe {
                ORIG[i].store(*at(offset), Relaxed);
                patch(at(offset), to);
            }
        }
        tracing::info!(base = format_args!("{:#x}", BASE.load(Relaxed)), "D3D12 memory owners counted (DARNER_MEM_OWNERS=1): creation and release patched");
    });
}
