//! Who reserved the large regions (with `DARNER_RAM_CENSUS=1` only): the
//! launcher puts detours (`darner_loader::detour`) over ntdll's
//! `NtAllocateVirtualMemory` and `NtAllocateVirtualMemoryEx`, through which
//! `VirtualAlloc`, `VirtualAlloc2` and the system heap's large blocks go,
//! before the game or the host device is loaded. A call that reserves
//! (`MEM_RESERVE`) 1 MiB or more in our own process leaves its base, size,
//! type, protection and return addresses in a ring; nothing else is done in
//! the hook (no lock, no allocation, no module lookup: it can run inside
//! the allocator or the loader). The census matches a region's allocation
//! base with the newest record of that base and names the module then.
//!
//! The ring holds the last [`RING`] such reservations; older ones are
//! overwritten (`lost` in the line counts them). Releases are not seen: a
//! base reused later has a newer record. Memory mapped from sections, and
//! what the kernel allocates for us (D3D12 mappings of driver memory),
//! does not come through here.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// Reservations smaller than this are not recorded.
const LEAST: usize = 1 << 20;
/// Records kept.
const RING: usize = 4096;
/// Return addresses kept per record.
pub(crate) const FRAMES: usize = 12;
const MEM_RESERVE: u32 = 0x2000;
/// ntdll's system-call stubs begin `mov r10, rcx; mov eax, <number>`.
const STUB: [u8; 4] = [0x4C, 0x8B, 0xD1, 0xB8];

struct Record {
    /// The write's number + 1 when complete, 0 while written.
    seq: AtomicU64,
    base: AtomicUsize,
    size: AtomicUsize,
    /// Type (low half) and protection (high half).
    how: AtomicU64,
    frames: [AtomicUsize; FRAMES],
}

static RINGS: [Record; RING] = [const {
    Record { seq: AtomicU64::new(0), base: AtomicUsize::new(0), size: AtomicUsize::new(0), how: AtomicU64::new(0), frames: [const { AtomicUsize::new(0) }; FRAMES] }
}; RING];
static NEXT: AtomicU64 = AtomicU64::new(0);
static PLACED: AtomicBool = AtomicBool::new(false);

static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static ORIGINAL_EX: AtomicUsize = AtomicUsize::new(0);

/// Never inlined: the walk skips its frame and the hook's, so the first
/// return address kept is in the hook's caller (`VirtualAlloc` and such).
#[inline(never)]
fn record(base: usize, size: usize, kind: u32, protect: u32) {
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    let mut raw = [std::ptr::null_mut::<c_void>(); FRAMES];
    // SAFETY: a writable array of that many pointers.
    let n = unsafe { RtlCaptureStackBackTrace(2, FRAMES as u32, raw.as_mut_ptr(), std::ptr::null_mut()) } as usize;
    let k = NEXT.fetch_add(1, Ordering::Relaxed);
    let r = &RINGS[(k % RING as u64) as usize];
    r.seq.store(0, Ordering::Relaxed);
    std::sync::atomic::fence(Ordering::Release);
    r.base.store(base, Ordering::Relaxed);
    r.size.store(size, Ordering::Relaxed);
    r.how.store(u64::from(kind) | u64::from(protect) << 32, Ordering::Relaxed);
    for (i, f) in r.frames.iter().enumerate() {
        f.store(if i < n { raw[i] as usize } else { 0 }, Ordering::Relaxed);
    }
    r.seq.store(k + 1, Ordering::Release);
}

fn ours(process: *mut c_void) -> bool {
    // `GetCurrentProcess()`'s pseudo-handle.
    process as isize == -1
}

type Allocate = unsafe extern "system" fn(*mut c_void, *mut *mut c_void, usize, *mut usize, u32, u32) -> i32;
type AllocateEx = unsafe extern "system" fn(*mut c_void, *mut *mut c_void, *mut usize, u32, u32, *mut c_void, u32) -> i32;

/// In place of `NtAllocateVirtualMemory`.
unsafe extern "system" fn allocate(process: *mut c_void, base: *mut *mut c_void, zero_bits: usize, size: *mut usize, kind: u32, protect: u32) -> i32 {
    // SAFETY: the original entry, same signature, placed before the detour.
    let status = unsafe { std::mem::transmute::<usize, Allocate>(ORIGINAL.load(Ordering::Acquire))(process, base, zero_bits, size, kind, protect) };
    if status >= 0 && kind & MEM_RESERVE != 0 && ours(process) && !base.is_null() && !size.is_null() {
        // SAFETY: the caller's in/out values, written by the call on success.
        let (b, s) = unsafe { (*base as usize, *size) };
        if s >= LEAST {
            record(b, s, kind, protect);
        }
    }
    status
}

/// In place of `NtAllocateVirtualMemoryEx`.
unsafe extern "system" fn allocate_ex(process: *mut c_void, base: *mut *mut c_void, size: *mut usize, kind: u32, protect: u32, params: *mut c_void, count: u32) -> i32 {
    // SAFETY: as in `allocate`.
    let status = unsafe { std::mem::transmute::<usize, AllocateEx>(ORIGINAL_EX.load(Ordering::Acquire))(process, base, size, kind, protect, params, count) };
    if status >= 0 && kind & MEM_RESERVE != 0 && ours(process) && !base.is_null() && !size.is_null() {
        // SAFETY: as in `allocate`.
        let (b, s) = unsafe { (*base as usize, *size) };
        if s >= LEAST {
            record(b, s, kind, protect);
        }
    }
    status
}

/// One detour for the launcher to place.
pub struct AllocHook {
    pub name: &'static str,
    /// The function's start.
    pub target: usize,
    /// Its first instructions as they are (the stub's two moves), compared
    /// again by the detour before anything is written.
    pub entry: [u8; 8],
    pub hook: usize,
    pub original: &'static AtomicUsize,
}

/// The detours to place, those whose stub has the expected shape; the
/// others are named in the error list.
pub fn alloc_hooks() -> (Vec<AllocHook>, Vec<String>) {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    let mut out = Vec::new();
    let mut refused = Vec::new();
    let ntdll: Vec<u16> = "ntdll.dll".encode_utf16().chain([0]).collect();
    // SAFETY: a loaded system module by name.
    let module = unsafe { GetModuleHandleW(ntdll.as_ptr()) };
    if module.is_null() {
        refused.push("ntdll.dll not found".into());
        return (out, refused);
    }
    let wanted: [(&'static str, &'static std::ffi::CStr, usize, &'static AtomicUsize); 2] = [
        ("NtAllocateVirtualMemory", c"NtAllocateVirtualMemory", allocate as *const () as usize, &ORIGINAL),
        ("NtAllocateVirtualMemoryEx", c"NtAllocateVirtualMemoryEx", allocate_ex as *const () as usize, &ORIGINAL_EX),
    ];
    for (name, symbol, hook, original) in wanted {
        // SAFETY: an export of the module by name.
        let Some(target) = (unsafe { GetProcAddress(module, symbol.as_ptr().cast()) }) else {
            refused.push(format!("{name}: no such export"));
            continue;
        };
        let target = target as usize;
        let mut entry = [0u8; 8];
        // SAFETY: the start of an exported function in mapped code.
        entry.copy_from_slice(unsafe { std::slice::from_raw_parts(target as *const u8, 8) });
        if entry[..4] != STUB {
            refused.push(format!("{name}: its first bytes {entry:02x?} are not a system-call stub"));
            continue;
        }
        out.push(AllocHook { name, target, entry, hook, original });
    }
    (out, refused)
}

/// The launcher placed at least one of them.
pub fn alloc_hook_placed() {
    PLACED.store(true, Ordering::Relaxed);
}

pub(crate) fn placed() -> bool {
    PLACED.load(Ordering::Relaxed)
}

/// One complete record.
#[derive(Clone, Copy)]
pub(crate) struct Made {
    pub seq: u64,
    pub base: usize,
    pub size: usize,
    /// The call's type and protection: read by the test only so far.
    #[allow(dead_code)]
    pub kind: u32,
    #[allow(dead_code)]
    pub protect: u32,
    pub frames: [usize; FRAMES],
}

/// The records in the ring now, and how many were overwritten.
pub(crate) fn records() -> (Vec<Made>, u64) {
    let mut out = Vec::new();
    for r in &RINGS {
        let seq = r.seq.load(Ordering::Acquire);
        if seq == 0 {
            continue;
        }
        let base = r.base.load(Ordering::Relaxed);
        let size = r.size.load(Ordering::Relaxed);
        let how = r.how.load(Ordering::Relaxed);
        let frames: [usize; FRAMES] = std::array::from_fn(|i| r.frames[i].load(Ordering::Relaxed));
        std::sync::atomic::fence(Ordering::Acquire);
        if r.seq.load(Ordering::Relaxed) != seq {
            continue;
        }
        out.push(Made { seq, base, size, kind: how as u32, protect: (how >> 32) as u32, frames });
    }
    (out, NEXT.load(Ordering::Relaxed).saturating_sub(RING as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record comes back as written, and the stubs of this system have
    /// the shape the detours expect.
    #[test]
    fn ram_census_allocation_records() {
        record(0x1234_0000, 32 << 20, MEM_RESERVE, 4);
        let (made, _) = records();
        let r = made.iter().find(|m| m.base == 0x1234_0000).expect("the record");
        assert_eq!((r.size, r.kind, r.protect), (32 << 20, MEM_RESERVE, 4));
        let (hooks, refused) = alloc_hooks();
        assert_eq!(hooks.len(), 2, "refused: {refused:?}");
    }
}
