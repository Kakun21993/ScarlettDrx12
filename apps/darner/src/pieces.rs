//! The title's functions that give a buffer object its GPU address or read
//! one, replaced whole at their boundary, the title's lines in the title's
//! order, with a piece of the layer's buffers where the title had the
//! buffer's memory (`darner_gpu::pieces`, whose comment says what a piece
//! is, when it is made, filled and released). Placed two ways, both off by
//! default (and then nothing here is placed):
//! - [`install`] (the port source's title hooks, `crate::hooks`, with
//!   `DARNER_PORTED_HOOKS` / `DARNER_PORTED_CORE_HOOKS` part `bufobj`): as the
//!   port source places them, the write-combined heap's events told inside
//!   ([`wcheap_hooked`]); the range is reserved with the arena
//!   (`crate::hooks` `pager_init`); addresses stored as given.
//! - [`install_with_title_pager`] (`DARNER_PIECES=1`), adapted to the title's
//!   own pager, whose two windows are apart (the port source publishes one
//!   arena as both):
//! - The window move the title does (window A to B) is kept where the port
//!   source's replacements could leave it out: a buffer with no piece gets the GPU
//!   address the title gave it, and the root view setters still move an
//!   address in window A to B. Piece addresses lie in neither window.
//! - A buffer's memory "in the arena" is memory in window A (an address in
//!   window B is taken at its window-A address); that test is
//!   `darner_gpu::pieces::make`'s.
//! - The piece range is reserved at the pager's init (by `stream_pager`'s
//!   detour, [`reserve`]), above the title's window, not by its allocator.
//! - The releases are told by `stream_pager`'s detours of the title's
//!   pager; a buffer object's end by the detour of `gbuf_release` here
//!   (the port source: in its write-combined heap hooks).
//! - The write-combined heap's events of a creation and of a lock are told
//!   only where [`wcheap_hooked`] says its hooks are placed.
//!
//! On the console a buffer's memory is the GPU's too, and the title gives
//! the GPU a buffer's memory address moved from its CPU window to its GPU
//! window. Here a buffer whose memory lies in window A is read by the card
//! in a piece, at the piece's address:
//! - `gbuf_create_resource` (the one writer of +0x18 and +0x38 for created
//!   and placed buffers): +0x38 is the piece's address for memory in window
//!   A, the memory moved to window B otherwise; given a piece's address as
//!   the memory (the compute graph's constants, below), +0x18 is the
//!   piece's system copy. The resource object, a constant-view record
//!   (bind & 4) and every view the title's callers make are made from +0x38.
//!   The write-combined heap's events of a creation (`darner_gpu::wcheap`)
//!   are told inside, as its detour told them (with [`wcheap_hooked`]).
//! - `gctx_set_root_srv`, `cctx_set_root_srv`: the address stored (with the
//!   title's pager moved from window A to B as the title does; a piece's
//!   stays), and passed on with its size (`darner_gpu::rootsize`).
//! - The thirteen loads of +0x18 that feed the two setters read +0x38
//!   (`darner_game::hooks::Load`): each is followed by a compare with the
//!   context's stored address through the same register, and the size the
//!   site passes is the buffer's count x stride.
//! - `xmem_bvh_title_geometry_from_drawable_q`: the vertex buffer, index
//!   buffer and packed index object are taken from +0x38.
//! - `gbuf_uav_alias_slot_create_q`: the new buffer's memory is the source
//!   object's piece (found by object), in place of its +0x18.
//! - `tex_lock`: a buffer with no resource object is pointed at +0x18 (with
//!   the offset the title adds), not at +0x38 moved back. Its texture and
//!   format-44 paths keep the title's window tests; the write-combined
//!   heap's event of a lock that succeeded is told inside (with
//!   [`wcheap_hooked`]).
//!
//! The table's entries are compared first, and any that differs stops
//! before anything is written: half of these would bind a piece's address
//! where the title reads memory, or memory where a piece is.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use darner_game::hooks::{Function, Hooks, Pieces};
use darner_hle::heap_announce as log;
use darner_hle::pieces as cards;

/// The table of the build and where the image is.
struct At {
    p: Pieces,
    base: usize,
}

static AT: OnceLock<At> = OnceLock::new();

fn at() -> &'static At {
    AT.get().expect("set before the replacements are placed")
}

/// `gbuf_release` as it was.
static BUFFER_RELEASE: AtomicUsize = AtomicUsize::new(0);

/// Whether the replacements are placed for the title's own pager
/// ([`install_with_title_pager`]): the pager's init may then reserve the
/// piece range ([`reserve`]), and addresses are moved between its windows.
static PLACED: AtomicBool = AtomicBool::new(false);

/// Whether the write-combined heap's events of a lock and of a creation
/// are told (`crate::hooks::wcheap_final` placed the detours they go with).
static WCHEAP_LOCKS: AtomicBool = AtomicBool::new(false);
static WCHEAP_CREATES: AtomicBool = AtomicBool::new(false);

/// The write-combined heap's release and unlock are hooked: the lock's
/// event is told; with the ring fill hooked too, the creation's.
pub fn wcheap_hooked(creates: bool) {
    WCHEAP_LOCKS.store(true, Ordering::Relaxed);
    WCHEAP_CREATES.store(creates, Ordering::Relaxed);
}

/// A value of `T` at `at` (title memory, any alignment).
///
/// # Safety
/// `at` is readable for `T`.
const unsafe fn get<T: Copy>(at: usize) -> T {
    unsafe { (at as *const T).read_unaligned() }
}

/// # Safety
/// `at` is writable for `T`.
const unsafe fn put<T>(at: usize, value: T) {
    unsafe { (at as *mut T).write_unaligned(value) }
}

impl At {
    const fn f(&self, rva: usize) -> usize {
        self.base + rva
    }
    /// A title global's value.
    const fn global(&self, rva: usize) -> u64 {
        // SAFETY: a global of the title's image, eight bytes.
        unsafe { get::<u64>(self.base + rva) }
    }
    /// The pager's windows: A's base, their size, B's base.
    const fn windows(&self) -> (u64, u64, u64) {
        let g = &self.p.globals;
        (self.global(g.window_a), self.global(g.window_size), self.global(g.window_b))
    }
    /// `x` moved from window B to window A where it lies in B, as the title's
    /// texture paths of `tex_lock` move it.
    fn b_to_a(&self, x: u64) -> u64 {
        let (a, size, b) = self.windows();
        if x >= b && x < b.wrapping_add(size) { x - b + a } else { x }
    }
    /// `x` moved from window A to window B where it lies in A, as the title's
    /// `gbuf_create_resource` and root view setters move it: the GPU address
    /// the title gives memory of its pager's CPU window. The same address
    /// where the two windows are one (the layer's allocator in the pager's
    /// place publishes its arena as both) or are not set yet; with the
    /// title's own pager (the replacements placed without the allocator,
    /// `DARNER_PORTED_CORE_HOOKS` part `bufobj`) it is the address the
    /// title's own code gave the buffer.
    fn a_to_b(&self, x: u64) -> u64 {
        let (a, size, b) = self.windows();
        if x >= a && x < a.wrapping_add(size) { x - a + b } else { x }
    }
    /// A root view's address as stored: moved from window A to B with the
    /// title's own pager ([`install_with_title_pager`]); as given otherwise
    /// ([`install`], the port source's way).
    fn root_address(&self, x: u64) -> u64 {
        if PLACED.load(Ordering::Relaxed) { self.a_to_b(x) } else { x }
    }
    /// The memory a piece is made over: its window-A address with the
    /// title's own pager; as given otherwise.
    fn piece_memory(&self, x: u64) -> u64 {
        if PLACED.load(Ordering::Relaxed) { self.b_to_a(x) } else { x }
    }
    /// `rdev_check_hresult_fatal_q(hr)`.
    fn check(&self, hr: i32) {
        // SAFETY: the title's function of one argument.
        let f: extern "system" fn(u64) -> u64 = unsafe { std::mem::transmute(self.f(self.p.calls.check_hresult)) };
        f(u64::from(hr as u32));
    }
}

/// In place of `gbuf_create_resource(buf, init) -> byte`.
///
/// The buffer (`rage_gpu_buffer`): +8 the count (dword), +0xC the stride
/// (low 12 bits), +0xE the bind, +0x10 `mem_flags` (`cpu_kind` bits 0-1, owned
/// bit 2, `gpu_kind` bits 3-4), +0x18 the memory, +0x20 the resource object,
/// +0x38 the GPU address or record. `init` (`rage_buffer_init_data`): +0 a
/// source, +8 its bytes, +0x10 memory to make the buffer at.
extern "system" fn create(buf: usize, init: usize) -> u64 {
    let wcheap = WCHEAP_CREATES.load(Ordering::Relaxed);
    // SAFETY: the buffer the title passed, alive for this call, and its
    // initial data if not null.
    let (allocates, data) =
        if init == 0 { (true, false) } else { unsafe { (get::<u64>(init + 0x10) == 0, get::<u64>(init) != 0) } };
    if wcheap {
        // SAFETY: as above; its bind and mem_flags are set before the call.
        let before = unsafe { crate::hooks::resource_at(buf as *const u8) };
        darner_hle::wcheap::creating(before.bind, before.mem_flags, allocates, data);
    }
    // SAFETY: as above.
    let ok = unsafe { create_buffer(buf, init) };
    if wcheap {
        if ok {
            // SAFETY: as above.
            let resource = unsafe { crate::hooks::resource_at(buf as *const u8) };
            if allocates {
                darner_hle::wcheap::created(resource, data);
            } else {
                darner_hle::wcheap::created_borrowed(resource);
            }
        }
        darner_hle::wcheap::create_ended(ok);
    }
    u64::from(ok)
}

/// The title's `gbuf_create_resource`, with the GPU address taken from
/// where it is (a piece's for memory in window A).
///
/// # Safety
/// `buf` is a live buffer object; `init` null or its initial data.
unsafe fn create_buffer(buf: usize, init: usize) -> bool {
    let a = at();
    let c = &a.p.calls;
    // SAFETY: by the contract, throughout.
    unsafe {
        let bind = get::<u16>(buf + 0xE);
        let size = get::<u32>(buf + 8).wrapping_mul(u32::from(get::<u16>(buf + 0xC) & 0xFFF));
        let rounded = if bind & 4 != 0 || bind & 3 != 0 { size.wrapping_add(15) & !15 } else { size };
        // The description (64 bytes, as the title lays it out): a buffer of
        // `rounded` bytes, one high, deep and mip; the format, samples and
        // layout from the title's qword (twice); its flags from the bind
        // (0x80 unordered access, 0x10 the console's 0x20000).
        let mut desc = [0u8; 64];
        desc[0..4].copy_from_slice(&1u32.to_le_bytes());
        desc[16..24].copy_from_slice(&u64::from(rounded).to_le_bytes());
        desc[24..32].copy_from_slice(&0x1_0001_0000_0001u64.to_le_bytes());
        let shape = a.global(a.p.globals.buffer_desc);
        desc[32..40].copy_from_slice(&shape.to_le_bytes());
        desc[40..48].copy_from_slice(&shape.to_le_bytes());
        let flags = ((u32::from(bind) >> 5) | (u32::from(bind) << 13)) & 0x20004;
        desc[48..52].copy_from_slice(&flags.to_le_bytes());
        let memory = if init == 0 || get::<u64>(init + 0x10) == 0 {
            let mem_flags = get::<u8>(buf + 0x10);
            // SAFETY: the title's allocator, four integer arguments.
            let alloc: extern "system" fn(u64, u64, u64, u64) -> u64 = std::mem::transmute(a.f(c.alloc_gpu_memory));
            let memory = alloc(u64::from(mem_flags >> 3 & 3), u64::from(mem_flags & 3), u64::from(size), 16);
            if memory == 0 {
                return false;
            }
            put::<u8>(buf + 0x10, get::<u8>(buf + 0x10) | 4);
            if init != 0 && get::<u64>(init) != 0 {
                std::ptr::copy_nonoverlapping(get::<u64>(init) as *const u8, memory as *mut u8, get::<u64>(init + 8) as usize);
            }
            memory
        } else {
            get::<u64>(init + 0x10)
        };
        // Where the GPU reads the bytes, and where the CPU has them; a piece
        // is made over the memory's window-A address (with the title's pager).
        let mut piece = None;
        let (gpu, system) = if cards::holds(memory, 1) {
            (memory, cards::system(memory).unwrap_or(memory))
        } else {
            piece = cards::make(buf, get::<usize>(buf), a.piece_memory(memory) as usize, size as usize, bind);
            (piece.unwrap_or_else(|| a.a_to_b(memory)), memory)
        };
        // SAFETY: the title's test, one argument.
        let wants: extern "system" fn(usize) -> u64 = std::mem::transmute(a.f(c.wants_d3d_resource));
        if wants(buf) & 0xff != 0 {
            let device = a.global(a.p.globals.device) as usize;
            // SAFETY: the title's device object; its method +0x428 makes a
            // resource at an address (device, address, description,
            // layout, clear value, interface, out).
            let make: extern "system" fn(usize, u64, *const u8, u32, usize, usize, usize) -> i32 =
                std::mem::transmute(get::<usize>(get::<usize>(device) + 0x428));
            let hr = make(device, gpu, desc.as_ptr(), u32::MAX, 0, a.f(a.p.globals.resource_iid), buf + 0x20);
            a.check(hr);
            if hr < 0 {
                let mem_flags = get::<u16>(buf + 0x10);
                if mem_flags & 4 != 0 {
                    // SAFETY: the title's free, two arguments.
                    let free: extern "system" fn(u64, u64) -> u64 = std::mem::transmute(a.f(c.free_gpu_memory));
                    free(u64::from(mem_flags & 3), memory);
                }
                if let Some(piece) = piece {
                    cards::unmade(piece);
                }
                return false;
            }
        } else {
            put::<u64>(buf + 0x20, 0);
        }
        put::<u64>(buf + 0x18, system);
        put::<u64>(buf + 0x38, gpu);
        if bind & 4 != 0 {
            let mut slot = [0u64; 7];
            // SAFETY: the title's pool, one argument (room for its result).
            let alloc: extern "system" fn(*mut u64) -> u64 = std::mem::transmute(a.f(c.view_pool_alloc));
            alloc(slot.as_mut_ptr());
            let record = slot[0];
            put::<u64>(buf + 0x38, record);
            let main = a.global(a.p.globals.device_main) as usize;
            if get::<u8>(main + 0x18) != 0 {
                let view: [u64; 2] = [gpu, u64::from(rounded)];
                // SAFETY: the title's main device; its method +0x88 writes a
                // constant view of {address, size} into the record.
                let write: extern "system" fn(usize, *const u64, u64) -> u64 =
                    std::mem::transmute(get::<usize>(get::<usize>(main) + 0x88));
                write(main, view.as_ptr(), record);
            } else {
                put::<u64>(record as usize, gpu.wrapping_add(1 << 52));
                put::<u64>(record as usize + 8, ((u64::from(rounded) + 15) >> 4) | 0x2_403C_0000_0000);
            }
        }
        true
    }
}

/// In place of `gctx_set_root_srv(context, address, size) -> size`: the
/// context's transient page reference let go, then the address stored
/// (moved from window A to B, as the title does, with the title's own
/// pager; as given otherwise) and its size (a dword),
/// the view marked dirty.
extern "system" fn graphics_root_view(context: usize, address: u64, size: u64) -> u64 {
    let a = at();
    let p = &a.p;
    // SAFETY: the title's recording context, alive for this call.
    unsafe {
        let page = get::<u64>(context + p.graphics_page_at);
        put::<u64>(context + p.graphics_page_at, 0);
        if page != 0 {
            // SAFETY: the title's function, two arguments.
            let release: extern "system" fn(usize, u64) -> u64 =
                std::mem::transmute(a.f(p.calls.transient_page_release));
            release(context, page);
        }
        let address = a.root_address(address);
        let size = u64::from(size as u32);
        put::<u64>(context + p.graphics_address_at, address);
        put::<u64>(context + p.graphics_size_at, size);
        put::<u8>(context + p.graphics_dirty_at, get::<u8>(context + p.graphics_dirty_at) | 0x10);
        darner_hle::rootsize::learned(false, address, size);
        size
    }
}

/// In place of `cctx_set_root_srv(context, address, size) -> size`.
extern "system" fn compute_root_view(context: usize, address: u64, size: u64) -> u64 {
    let a = at();
    let p = &a.p;
    // SAFETY: the title's recording context, alive for this call.
    unsafe {
        let address = a.root_address(address);
        let size = u64::from(size as u32);
        put::<u64>(context + p.compute_address_at, address);
        put::<u64>(context + p.compute_size_at, size);
        put::<u8>(context + p.compute_dirty_at, get::<u8>(context + p.compute_dirty_at) | 0x10);
        darner_hle::rootsize::learned(true, address, size);
        size
    }
}

/// In place of `xmem_bvh_title_geometry_from_drawable_q(out, geometry,
/// opaque, own_format)`: the 48-byte geometry `out` from the drawable's
/// `geometry` (+8 the vertex buffer, whose +0x40 is its format; +0x10 the
/// index buffer; +0x40 the packed index object, if any, whose +0 is a
/// buffer and +0xA its dword index count in the low 23 bits, in
/// triangles).
extern "system" fn bvh_geometry(out: usize, geometry: usize, opaque: u64, own_format: u64) -> u64 {
    // SAFETY: the title's objects, alive for this call.
    unsafe {
        let packed = get::<usize>(geometry + 0x40);
        let vb = get::<usize>(geometry + 8);
        let ib = get::<usize>(geometry + 0x10);
        let indices = if packed != 0 { (get::<u32>(packed + 0xA) & 0x7F_FFFF).wrapping_mul(3) } else { get::<u32>(ib + 8) };
        let format = get::<usize>(vb + 0x40);
        let flags = ((opaque as u8).wrapping_add(opaque as u8) | (get::<u8>(out) & 0xF8)).wrapping_add(1);
        put::<u8>(out, flags);
        put::<u64>(out + 8, get::<u64>(vb + 0x38));
        put::<u8>(out + 0x18, 6);
        put::<u16>(out + 0x1A, 12);
        put::<u32>(out + 0x24, get::<u32>(format));
        put::<u32>(out + 0x1C, get::<u32>(format + 0x138) >> 10);
        put::<u32>(out + 0x20, indices);
        if packed != 0 || ib == 0 {
            put::<u64>(out + 0x10, 0);
            put::<u8>(out + 0x19, 0x39);
        } else {
            put::<u64>(out + 0x10, get::<u64>(ib + 0x38));
            put::<u8>(out + 0x19, if get::<u16>(ib + 0xC) & 0xFFF == 2 { 0x39 } else { 0x2A });
        }
        put::<u64>(out + 0x28, 0);
        if own_format as u8 != 0 {
            put::<u8>(out + 0x18, get::<u8>(format + 0x104));
            put::<u16>(out + 0x1A, u16::from(get::<u8>(format + 0xD0)));
        }
        if packed != 0 {
            put::<u64>(out + 0x10, get::<u64>(get::<usize>(packed) + 0x38));
            put::<u8>(out + 0x19, 0x35);
        }
        put::<u64>(out + 0x28, 0);
    }
    0
}

/// In place of `gbuf_uav_alias_slot_create_q(slot, key, source) -> byte`:
/// an unordered-access buffer of `source+0x28` bytes (format 57, two bytes
/// an element, bind 0x88) over the source's buffer (`source+0x10`), at its
/// piece's address, or over a copy of `source+0x18`; its two views in the
/// slot (+0x18, +0x20), the slot keyed (+0) and counted (+8) on success.
extern "system" fn uav_alias(slot: usize, key: u64, source: usize) -> u64 {
    let a = at();
    let c = &a.p.calls;
    // SAFETY: the title's slot and source, alive for this call; the
    // functions are the title's, with their arguments.
    unsafe {
        let size = get::<u32>(source + 0x28);
        let buffer = get::<usize>(source + 0x10);
        let mut init = [0u8; 0x28];
        if buffer != 0 {
            let memory = cards::alias_source(buffer, u64::from(size)).unwrap_or(get::<u64>(buffer + 0x18));
            init[0x10..0x18].copy_from_slice(&memory.to_le_bytes());
            init[0x18..0x20].copy_from_slice(&u64::from(size).to_le_bytes());
        } else {
            let from = get::<u64>(source + 0x18);
            if from == 0 {
                return 0;
            }
            init[0..8].copy_from_slice(&from.to_le_bytes());
            init[8..0x10].copy_from_slice(&u64::from(size).to_le_bytes());
        }
        let bits: extern "system" fn(u64) -> u64 = std::mem::transmute(a.f(c.bits_per_element));
        let stride = (bits(0x39) as u32) >> 3;
        let new_rw: extern "system" fn(u64, u64, u64, *const u8, u64, u64, u64, u64, u64) -> usize =
            std::mem::transmute(a.f(c.new_rw));
        let made = new_rw(u64::from(size >> 1), u64::from(stride), 0, init.as_ptr(), 0x88, 0, 0xFF, 0x39, 0);
        put::<usize>(slot + 0x10, made);
        let views_release: extern "system" fn(usize) -> u64 = std::mem::transmute(a.f(c.alias_views_release));
        let counted = &*((slot + 8) as *const std::sync::atomic::AtomicU32);
        if made == 0 {
            put::<u64>(slot, 0);
            counted.swap(0, Ordering::SeqCst);
            views_release(slot + 0x18);
            put::<usize>(slot + 0x10, 0);
            return 0;
        }
        let make_views: extern "system" fn(usize, usize) -> u64 = std::mem::transmute(a.f(c.alias_make_views));
        make_views(slot + 0x18, made);
        if get::<u64>(slot + 0x18) == 0 || get::<u64>(slot + 0x20) == 0 {
            views_release(slot + 0x18);
            let release: extern "system" fn(usize) -> u64 = std::mem::transmute(a.f(c.buffer_release));
            release(get::<usize>(slot + 0x10));
            put::<u64>(slot, 0);
            counted.swap(0, Ordering::SeqCst);
            put::<usize>(slot + 0x10, 0);
            return 0;
        }
        put::<u64>(slot, key);
        counted.swap(1, Ordering::SeqCst);
        1
    }
}

/// In place of `tex_lock(lock) -> byte`: the title's four paths (a texture,
/// a format-44 buffer with memory, a buffer with no resource object, a
/// buffer with one), the third pointed at +0x18; a lock that succeeded is
/// told to the write-combined heap.
extern "system" fn lock(lock: usize) -> u64 {
    // SAFETY: the lock the title passed and its resource, alive for this
    // call.
    let ok = unsafe { lock_resource(lock) };
    if ok && WCHEAP_LOCKS.load(Ordering::Relaxed) {
        // SAFETY: as above.
        darner_hle::wcheap::locked(unsafe { crate::hooks::lock_at(lock as *const u8) });
    }
    u64::from(ok)
}

/// The title's `tex_lock`.
///
/// # Safety
/// `lock` is a live lock whose resource (+0x30) is live.
unsafe fn lock_resource(lock: usize) -> bool {
    let a = at();
    // SAFETY: by the contract, throughout; the functions are the title's.
    unsafe {
        let r = get::<usize>(lock + 0x30);
        let mem_flags = get::<u16>(r + 0x10);
        let kind = mem_flags & 0x1F80;
        let bytes = get::<u32>(r + 8).wrapping_mul(u32::from(get::<u16>(r + 0xC) & 0xFFF));
        let added = if mem_flags & 0x2040 != 0 { u64::from(get::<u32>(r + 0x14)) } else { 0 };
        // A texture: the subresource's range of its plane's layout, mapped.
        if kind == 0x980 {
            let sub = get::<u32>(lock + 0x38);
            let mips = u32::from(get::<u8>(r + 0x42));
            let resource = get::<usize>(r + 0x20);
            let mip = sub % mips;
            let format = get::<u8>(r + 0x3F);
            let planes = if format == 0x14 || format == 0x76 { 2 } else { 1 };
            let slice = sub / mips / planes;
            let arrays = if get::<u8>(r + 0x3E) == 3 { 1 } else { u32::from(get::<u16>(r + 0x3C)) };
            let plane = sub / arrays.wrapping_mul(mips);
            let swizzle = (mem_flags & 0xFF00) | ((mem_flags & 0xFF) >> 3 & 3);
            let mut layout = [0u64; 0x6D0 / 8];
            let plane_layout: extern "system" fn(*mut u64, usize, u64, u64, u64) -> u64 =
                std::mem::transmute(a.f(a.p.calls.plane_layout));
            plane_layout(layout.as_mut_ptr(), r + 0x38, u64::from(get::<u16>(r + 0xE)), u64::from(swizzle), u64::from(plane));
            let bytes_of = |at: usize| get::<u64>(layout.as_ptr() as usize + at);
            let level = 0x38 + 0x70 * mip as usize;
            let offset = u64::from(slice).wrapping_mul(bytes_of(0x10)).wrapping_add(bytes_of(level + 8));
            let size = bytes_of(level);
            let pitch = get::<u32>(layout.as_ptr() as usize + level + 0x1C);
            let slice_pitch = bytes_of(level + 0x10) as u32;
            let range: [u64; 2] = [u64::from(offset as u32), u64::from((size as u32).wrapping_add(offset as u32))];
            let map: extern "system" fn(usize, u32, *const u64, usize) -> i32 =
                std::mem::transmute(get::<usize>(get::<usize>(resource) + 0x40));
            let hr = map(resource, 0, range.as_ptr(), lock);
            a.check(hr);
            if hr < 0 {
                return false;
            }
            put::<u32>(lock + 8, pitch);
            put::<u32>(lock + 0xC, slice_pitch);
            put::<u32>(lock + 0x18, size as u32);
            put::<usize>(lock + 0x10, resource);
            put::<u64>(lock, a.b_to_a(u64::from(offset as u32).wrapping_add(get::<u64>(lock))));
            return true;
        }
        // Format 44 with memory: its memory and the subresource's offset.
        if kind == 0x1600 && get::<u64>(r + 0x18) != 0 {
            let memory = a.b_to_a(get::<u64>(r + 0x18));
            put::<u64>(lock, memory.wrapping_add(u64::from(get::<u32>(lock + 0x38))));
            put::<u64>(lock + 8, 0);
            put::<u32>(lock + 0x18, bytes);
            put::<u64>(lock + 0x10, 0);
            return true;
        }
        let resource = get::<usize>(r + 0x20);
        // No resource object: its memory, where the CPU has the bytes.
        if resource == 0 {
            put::<u64>(lock, get::<u64>(r + 0x18).wrapping_add(added));
            put::<u64>(lock + 8, 0);
            put::<u32>(lock + 0x18, bytes);
            put::<u64>(lock + 0x10, 0);
            return true;
        }
        // A resource object: the whole buffer mapped.
        let range: [u64; 2] = [0, u64::from(bytes)];
        let map: extern "system" fn(usize, u32, *const u64, usize) -> i32 =
            std::mem::transmute(get::<usize>(get::<usize>(resource) + 0x40));
        let hr = map(resource, get::<u32>(lock + 0x38), range.as_ptr(), lock);
        a.check(hr);
        if hr < 0 {
            return false;
        }
        put::<u64>(lock + 8, 0);
        put::<u32>(lock + 0x18, bytes);
        put::<usize>(lock + 0x10, resource);
        put::<u64>(lock, get::<u64>(lock).wrapping_add(added));
        true
    }
}

/// In place of `gbuf_release(buffer)`: a buffer over streamed memory ended,
/// its piece with it (this is where the title ends a buffer object's
/// resource, from every class's destructor and for an object it makes
/// again); then the function runs.
extern "system" fn buffer_released(buffer: usize) -> u64 {
    // SAFETY: the function as it was, one argument; `rax` passed back.
    let original: extern "system" fn(usize) -> u64 =
        unsafe { std::mem::transmute(BUFFER_RELEASE.load(Ordering::Acquire)) };
    // SAFETY: the buffer the title passed, alive for this call: its memory
    // at +0x18.
    let memory = unsafe { get::<u64>(buffer + 0x18) };
    cards::ended(buffer, at().b_to_a(memory) as usize);
    original(buffer)
}

/// The window-A address of `x` (an address in window B moved there), for
/// what the pager's detours tell; `x` itself before the replacements are
/// placed.
pub fn in_window_a(x: usize) -> usize {
    AT.get().map_or(x, |a| a.b_to_a(x as u64) as usize)
}

/// Whether pieces are told the pager's releases and fills.
pub fn told() -> bool {
    PLACED.load(Ordering::Acquire)
}

/// The piece range, at the pager's init (`stream_pager`'s detour, after
/// the title's function set its windows of `size` bytes): reserved, never
/// backed, `size` bytes above the title's window (from 2^37, where the
/// runtime puts nothing of the title's, to 2^40, under the title's address
/// bits), by the system, which keeps it apart from every other
/// reservation. Once; nothing before the replacements are placed.
pub fn reserve(size: usize) {
    use windows_sys::Win32::System::Memory::{
        MEM_ADDRESS_REQUIREMENTS, MEM_EXTENDED_PARAMETER, MEM_RESERVE, MemExtendedParameterAddressRequirements,
        PAGE_NOACCESS, VirtualAlloc2,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    static DONE: AtomicBool = AtomicBool::new(false);
    if !told() || size == 0 || DONE.swap(true, Ordering::AcqRel) {
        return;
    }
    const MEM_TOP_DOWN: u32 = 0x10_0000;
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: (1usize << 37) as *mut _,
        HighestEndingAddress: ((1usize << 40) - 1) as *mut _,
        Alignment: 0,
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // SAFETY: address space only, of our choosing in the range above; the
    // parameter points at `requirements`, which outlives the call.
    let at = unsafe {
        VirtualAlloc2(GetCurrentProcess(), std::ptr::null(), size, MEM_RESERVE | MEM_TOP_DOWN, PAGE_NOACCESS, &raw mut parameter, 1)
    };
    if at.is_null() {
        cards::not_reserved(size);
        log::say(true, format_args!("pieces: no range of {size:#x} bytes above the title's window; no buffer gets a piece"));
        return;
    }
    cards::open(at as usize, size);
    log::info(format_args!("pieces: their addresses are {:#x}..{:#x} (reserved, never backed)", at as usize, at as usize + size));
}

/// Replaces the functions and rewrites the loads of the table for the build
/// in the image at `base`, all or none: an entry that differs, or no table,
/// stops the run. Reserves nothing (the range is reserved with the arena,
/// `crate::hooks` `pager_init`). Call before the title runs. The port
/// source's way (`crate::hooks`); for the title's own pager,
/// [`install_with_title_pager`].
pub fn install(blake3_hex: &str, base: usize) -> Result<(), String> {
    let Some(p) = darner_game::hooks::hooks(blake3_hex).and_then(|h| h.pieces) else {
        return Err("no table of the pieces' functions for this build (pieces): streamed buffers cannot be bound".into());
    };
    let replacements = place(p, base)?;
    tracing::debug!("pieces: {} replaced, {} loads read +0x38", replacements.join(", "), p.loads.len());
    Ok(())
}

/// Replaces the functions and rewrites the loads of the build's table in
/// the image at `base`, all or none: an entry that differs, or no table,
/// places nothing and says so; then detours `gbuf_release` (without it a
/// piece ends only when its object is made again or its memory is
/// released). The piece range is reserved at the pager's init
/// ([`reserve`]). Call before the title runs, with `DARNER_PIECES=1`.
pub fn install_with_title_pager(hooks: &'static Hooks, base: usize) -> Result<(), String> {
    let Some(p) = hooks.pieces else {
        return Err("no table of the pieces' functions for this build (pieces): streamed buffers cannot be bound".into());
    };
    let replacements = place(p, base)?;
    PLACED.store(true, Ordering::Release);
    let ends = match hooks.wcheap.map(|w| w.buffer_release) {
        // SAFETY: as above.
        Some(f) => match unsafe {
            darner_loader::detour::detour(base + f.rva, f.entry, f.rip_relative, buffer_released as *const () as usize, &BUFFER_RELEASE)
        } {
            Ok(()) => true,
            Err(e) => {
                log::say(true, format_args!("hook: gbuf_release at title+{:#x} not placed: {e}; no piece ends with its buffer object (pieces)", f.rva));
                false
            }
        },
        None => false,
    };
    log::info(format_args!(
        "pieces (DARNER_PIECES=1): {} replaced, {} loads read +0x38, gbuf_release {}; the piece range is reserved at \
         the pager's init, above the title's window",
        replacements.join(", "),
        p.loads.len(),
        if ends { "detoured" } else { "not detoured" }
    ));
    Ok(())
}

/// The replacements and rewritten loads of `p` in the image at `base`, all
/// or none (an entry that differs places nothing): the names replaced.
fn place(p: Pieces, base: usize) -> Result<[&'static str; 6], String> {
    let replacements: [(&str, &Function, usize); 6] = [
        ("gbuf_create_resource", &p.create, create as *const () as usize),
        ("tex_lock", &p.lock, lock as *const () as usize),
        ("gctx_set_root_srv", &p.graphics_root_view, graphics_root_view as *const () as usize),
        ("cctx_set_root_srv", &p.compute_root_view, compute_root_view as *const () as usize),
        ("xmem_bvh_title_geometry_from_drawable_q", &p.bvh_geometry, bvh_geometry as *const () as usize),
        ("gbuf_uav_alias_slot_create_q", &p.uav_alias, uav_alias as *const () as usize),
    ];
    // SAFETY: the image is mapped at `base`; each entry's bytes are read.
    let bytes = |rva: usize, n: usize| unsafe { std::slice::from_raw_parts((base + rva) as *const u8, n) };
    if let Some((name, f, _)) = replacements.iter().find(|(_, f, _)| bytes(f.rva, f.entry.len()) != f.entry) {
        return Err(format!("{name} at title+{:#x} is not the code the table names (pieces)", f.rva));
    }
    if let Some(l) = p.loads.iter().find(|l| bytes(l.rva, l.old.len()) != l.old || l.new.len() != l.old.len()) {
        return Err(format!("the load at title+{:#x} is not the code the table names (pieces)", l.rva));
    }
    let _ = AT.set(At { p, base });
    cards::classes(base + p.globals.placed_vtable, base + p.globals.vertex_vtable);
    for l in p.loads {
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`, the bytes compared above, the same length; no title code
        // runs yet.
        if let Err(e) = unsafe { darner_loader::detour::patch(base + l.rva, l.old, l.new) } {
            panic!("the load at title+{:#x} not rewritten after it was compared: {e}", l.rva);
        }
    }
    log::say(false, format_args!("hook: {} loads of a buffer's memory as a root view's address read +0x38 (pieces)", p.loads.len()));
    for (name, f, hook) in replacements {
        // SAFETY: as above, the entries compared above.
        match unsafe { darner_loader::detour::replace(base + f.rva, f.entry, hook) } {
            Ok(()) => log::say(false, format_args!("hook: {name} at title+{:#x} replaced (pieces)", f.rva)),
            Err(e) => panic!(
                "{name} at title+{:#x} not replaced after its entry was compared: {e}; the pieces would be half placed",
                f.rva
            ),
        }
    }
    darner_hle::rootsize::hooked();
    Ok(replacements.map(|(name, ..)| name))
}
