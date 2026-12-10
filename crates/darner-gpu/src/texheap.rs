//! Host textures cut from heaps that stay (`DARNER_TEXHEAP=1`, off by
//! default), for the textures that would otherwise each be a committed
//! resource of their own (`crate::resource` `try_host_texture`'s last path:
//! render targets and depth buffers the title places, textures with a clear
//! value, textures larger than `crate::pool`'s blocks take, or all title
//! textures with `DARNER_TEXTURE_POOL=0`).
//!
//! Ported from the port source's texheap.rs and d3d12ma/shim.cpp. A committed texture is
//! an allocation of the graphics kernel's (some 0.3 ms each on the render
//! thread); a texture placed in a heap that is there already asks it for
//! nothing. The heaps and their pieces are D3D12 Memory Allocator's
//! (`d3d12ma/`, built by `build.rs`): three pools of [`BLOCK`]-byte heaps
//! (no targets, targets, and small textures placed on 4 KiB), a texture
//! larger than a heap in a heap of its own. A piece comes back when the
//! host destroys the texture and is given out again two seconds later.
//!
//! A pool makes a new heap freely unless the residency monitor says the
//! card is pressured; then a texture takes free space of the heaps there
//! are first, and a heap is made only where none has room.
//!
//! Unordered-access textures are never placed here: their pieces would
//! hold what the texture before held, and Darner never leaves those
//! unzeroed (`DARNER_NOT_ZEROED`).
//!
//! `DARNER_PORTED_TEXHEAP_GROW=1` (off by default, the port source's rule): whether a
//! heap may be made for a texture is the card budget's word
//! (`crate::cardmem::may_grow`: the use with one more heap stays at or
//! under the target) instead of the residency monitor's pressure. The
//! placements are counted with the budget's line (`crate::cardmem`) and
//! `crate::made` as well as here.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::{D3D12_CLEAR_VALUE, D3D12_RESOURCE_DESC, D3D12_RESOURCE_STATES, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter, IDXGIFactory4};
use windows::core::{HRESULT, Interface};

unsafe extern "C" {
    fn darner_d3d12ma_create(device: *mut c_void, adapter: *mut c_void, block: u64, heaps: *mut *mut c_void) -> HRESULT;
    fn darner_d3d12ma_texture(
        heaps: *mut c_void,
        device: *mut c_void,
        desc: *const D3D12_RESOURCE_DESC,
        state: i32,
        clear: *const D3D12_CLEAR_VALUE,
        grow: i32,
        texture: *mut *mut c_void,
        bytes: *mut u64,
        how: *mut u32,
        saved: *mut u64,
    ) -> HRESULT;
    fn darner_d3d12ma_bytes(heaps: *mut c_void, all: *mut u64, taken: *mut u64);
    fn darner_d3d12ma_blocks(heaps: *mut c_void, count: *mut u64, bytes: *mut u64);
}

/// The size of a heap of the pools.
pub(crate) const BLOCK: u64 = 64 << 20;

/// Whether host textures are placed here (`DARNER_TEXHEAP=1`).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_TEXHEAP"))
}

/// Whether a heap may be made by the card budget's rule
/// (`DARNER_PORTED_TEXHEAP_GROW=1`, the ported way) instead of the residency
/// monitor's pressure.
fn ported_grow() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_PORTED_TEXHEAP_GROW"))
}

/// The allocator and its pools (the shim's `Heaps`), kept for the run.
struct Allocator(*mut c_void);
// SAFETY: D3D12 Memory Allocator's allocator is made for use from any
// thread (its own locks).
unsafe impl Send for Allocator {}
// SAFETY: as above.
unsafe impl Sync for Allocator {}

static ALLOCATOR: OnceLock<Option<Allocator>> = OnceLock::new();

/// Textures placed, of them on 4 KiB, bytes saved so, textures past the
/// grow rule, textures in a heap of their own, refusals.
static COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

fn allocator(host: &crate::host::Host) -> Option<&'static Allocator> {
    ALLOCATOR
        .get_or_init(|| {
            // SAFETY: plain queries and object creation; the allocator
            // holds the device and the adapter it is given.
            let made = unsafe {
                (|| -> windows::core::Result<Allocator> {
                    let adapter: IDXGIAdapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))?
                        .EnumAdapterByLuid(host.device.GetAdapterLuid())?;
                    let mut allocator = std::ptr::null_mut();
                    darner_d3d12ma_create(host.device.as_raw(), adapter.as_raw(), BLOCK, &mut allocator).ok()?;
                    Ok(Allocator(allocator))
                })()
            };
            match made {
                Ok(allocator) => {
                    tracing::info!(
                        "texheap: host textures placed in D3D12 Memory Allocator heaps of {} MB (DARNER_TEXHEAP=1)",
                        BLOCK >> 20
                    );
                    Some(allocator)
                }
                Err(e) => {
                    tracing::error!(error = %e, "texheap: no allocator; host textures stay committed");
                    None
                }
            }
        })
        .as_ref()
}

/// A host texture of `desc` (host layout) in `state` with `clear`, placed in
/// a piece of a heap. `None` (said once) if the allocator or the host
/// refuses it: the caller then makes it committed as before.
pub(crate) fn texture(
    host: &crate::host::Host,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
    clear: Option<*const D3D12_CLEAR_VALUE>,
) -> Option<ID3D12Resource> {
    let allocator = allocator(host)?;
    let mut texture = std::ptr::null_mut();
    let (mut bytes, mut how, mut saved) = (0u64, 0u32, 0u64);
    let grow = if ported_grow() { crate::cardmem::may_grow(BLOCK) } else { !crate::residency::pressured() };
    // SAFETY: the allocator and the device are live; `desc` and `clear` are
    // whole descriptions the caller holds; the out pointers are ours.
    let made = unsafe {
        darner_d3d12ma_texture(
            allocator.0,
            host.device.as_raw(),
            desc,
            state.0,
            clear.unwrap_or(std::ptr::null()),
            grow.into(),
            &mut texture,
            &mut bytes,
            &mut how,
            &mut saved,
        )
    };
    if made.is_err() || texture.is_null() {
        COUNTS[5].fetch_add(1, Ordering::Relaxed);
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                error = %windows::core::Error::from(made),
                bytes,
                "texheap: a host texture could not be placed in a heap: made committed (said once)"
            );
        });
        return None;
    }
    COUNTS[0].fetch_add(1, Ordering::Relaxed);
    crate::cardmem::add(crate::cardmem::PLACED, 1);
    if how & 4 != 0 {
        COUNTS[1].fetch_add(1, Ordering::Relaxed);
        COUNTS[2].fetch_add(saved, Ordering::Relaxed);
        crate::cardmem::add(crate::cardmem::PLACED_SMALL, 1);
        crate::cardmem::add(crate::cardmem::PLACED_SMALL_SAVED, saved);
    }
    match how & 3 {
        1 => {
            COUNTS[3].fetch_add(1, Ordering::Relaxed);
            crate::cardmem::add(crate::cardmem::PAST_TARGET, 1);
        }
        2 => {
            COUNTS[4].fetch_add(1, Ordering::Relaxed);
            crate::cardmem::add(crate::cardmem::OWN_HEAP, 1);
        }
        _ => {}
    }
    crate::made::at("texture placed in a heap", bytes);
    let n = COUNTS[0].load(Ordering::Relaxed);
    if n.is_power_of_two() && n >= 64 {
        line();
    }
    // SAFETY: a reference the call gave us.
    Some(unsafe { ID3D12Resource::from_raw(texture) })
}

/// The bytes of the heaps on the card and, of them, those in pieces taken;
/// `None` before the first texture.
pub(crate) fn bytes() -> Option<[u64; 2]> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let (mut heaps, mut taken) = (0u64, 0u64);
    // SAFETY: the allocator is live for the run; the out pointers are ours.
    unsafe { darner_d3d12ma_bytes(allocator.0, &mut heaps, &mut taken) };
    Some([heaps, taken])
}

/// The pools' heaps, their count and bytes, and the bytes of all the
/// allocator's heaps (the rest are heaps of one texture); `None` before
/// the first texture. A pass over the heaps: for a line, not a frame.
#[allow(dead_code)]
pub(crate) fn blocks() -> Option<[u64; 3]> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let (mut count, mut pooled, mut all, mut taken) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: the allocator is live for the run; the out pointers are ours.
    unsafe {
        darner_d3d12ma_blocks(allocator.0, &mut count, &mut pooled);
        darner_d3d12ma_bytes(allocator.0, &mut all, &mut taken);
    }
    Some([count, pooled, all])
}

/// A line of the counts and the heaps (said at powers of two of textures
/// placed).
fn line() {
    let Some(allocator) = ALLOCATOR.get().and_then(Option::as_ref) else { return };
    let [heaps, taken] = bytes().unwrap_or_default();
    let (mut count, mut pooled) = (0u64, 0u64);
    // SAFETY: the allocator is live for the run; the out pointers are ours.
    unsafe { darner_d3d12ma_blocks(allocator.0, &mut count, &mut pooled) };
    let c = |i: usize| COUNTS[i].load(Ordering::Relaxed);
    tracing::info!(
        placed = c(0),
        small = c(1),
        small_saved_mb = c(2) >> 20,
        past_rule = c(3),
        own_heap = c(4),
        refused = c(5),
        pool_heaps = count,
        pool_mb = pooled >> 20,
        heaps_mb = heaps >> 20,
        taken_mb = taken >> 20,
        "texheap"
    );
}
