//! A probe, test only: can a reserved buffer's tiles be mapped (`UpdateTileMappings`) onto a heap
//! opened on memory the process has (`OpenExistingHeapFromAddress1`, `...FromFileMapping`)?
//! That would back page buffers' tiles with the title's own memory, no tile of the pool.
//!
//! The answer (2026-12-07, RTX 5060 Ti, debug layer): no. Every such heap is a cross-adapter
//! shared heap (flags 0x421), and the runtime says "UpdateTileMappings does not work with
//! cross-adapter shared heaps" (id 493) and removes the device (0x887a0005), for a view of a
//! `SEC_RESERVE` section, a whole `SEC_COMMIT` section and private memory alike. Kept to ask
//! again on a new runtime or driver:
//! `DARNER_ADAPTER=<not the RTX 5070> DARNER_TEST_DEBUG_LAYER=1 cargo test -p darner-gpu --lib
//! tiles_onto_title_memory_probe -- --nocapture`.

use crate::inplace::{From, Rig, open};
use crate::memcalls::sys as mem;
use std::ffi::c_void;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::Interface;

const K64: usize = 64 << 10;

/// A device of its own on the card `DARNER_ADAPTER` names (never the RTX 5070 the benches
/// run on), the debug layer on with `DARNER_TEST_DEBUG_LAYER=1`.
fn own_device() -> Option<(ID3D12Device, Option<ID3D12InfoQueue>, String)> {
    let (adapter, name, _) = darner_shader::emit::host::hardware_adapter()?;
    if name.contains("5070") || std::env::var_os("DARNER_ADAPTER").is_none() {
        eprintln!("not run: DARNER_ADAPTER must name a card other than the RTX 5070 (it is {name})");
        return None;
    }
    static LAYER: std::sync::Once = std::sync::Once::new();
    LAYER.call_once(|| {
        if std::env::var_os("DARNER_TEST_DEBUG_LAYER").is_some_and(|v| v == "1") {
            let mut layer: Option<ID3D12Debug> = None;
            // SAFETY: plain query, before any device is made.
            unsafe {
                match D3D12GetDebugInterface(&mut layer) {
                    Ok(()) => layer.iter().for_each(|l| l.EnableDebugLayer()),
                    Err(e) => eprintln!("no debug layer: {e}"),
                }
            }
        }
    });
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: plain creation.
    unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }.ok()?;
    let device = device?;
    let info = device.cast::<ID3D12InfoQueue>().ok();
    if let Some(q) = &info {
        // SAFETY: plain calls.
        unsafe {
            let _ = q.SetBreakOnSeverity(D3D12_MESSAGE_SEVERITY_ERROR, false);
            let _ = q.SetBreakOnSeverity(D3D12_MESSAGE_SEVERITY_CORRUPTION, false);
            q.ClearStoredMessages();
        }
    }
    Some((device, info, name))
}

/// The debug layer's warnings and errors since the last call.
fn messages(info: &Option<ID3D12InfoQueue>) -> Vec<String> {
    let Some(q) = info else { return Vec::new() };
    let mut out = Vec::new();
    // SAFETY: each message read into a buffer of its size.
    unsafe {
        for i in 0..q.GetNumStoredMessages() {
            let mut size = 0;
            if q.GetMessage(i, None, &mut size).is_err() || size == 0 {
                continue;
            }
            let mut buffer = vec![0u64; size.div_ceil(8)];
            let m = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
            if q.GetMessage(i, Some(m), &mut size).is_ok() && (*m).Severity.0 <= D3D12_MESSAGE_SEVERITY_WARNING.0 {
                let text = std::slice::from_raw_parts((*m).pDescription, (*m).DescriptionByteLength);
                out.push(format!("[sev {} id {}] {}", (*m).Severity.0, (*m).ID.0, String::from_utf8_lossy(text).trim_end_matches('\0')));
            }
        }
        q.ClearStoredMessages();
    }
    out
}

fn reserved(device: &ID3D12Device, bytes: u64, cross: bool) -> windows::core::Result<ID3D12Resource> {
    let mut flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    if cross {
        flags |= D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER;
    }
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation.
    unsafe { device.CreateReservedResource(&raw const desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer)? };
    buffer.ok_or_else(windows::core::Error::empty)
}

/// Maps `tiles` buffer tiles from `at` onto heap tiles from `heap_at`, on a queue of its own,
/// and waits for it.
fn map(device: &ID3D12Device, buffer: &ID3D12Resource, at: u32, heap: Option<&ID3D12Heap>, heap_at: u32, tiles: u32) -> windows::core::Result<()> {
    // SAFETY: plain creation and calls on objects of ours.
    unsafe {
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })?;
        let c = D3D12_TILED_RESOURCE_COORDINATE { X: at, Y: 0, Z: 0, Subresource: 0 };
        let s = D3D12_TILE_REGION_SIZE { NumTiles: tiles, ..Default::default() };
        let flag = if heap.is_some() { D3D12_TILE_RANGE_FLAG_NONE } else { D3D12_TILE_RANGE_FLAG_NULL };
        queue.UpdateTileMappings(buffer, 1, Some(&c), Some(&s), heap, 1, Some(&flag), Some(&heap_at), Some(&tiles), D3D12_TILE_MAPPING_FLAG_NONE);
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        queue.Signal(&fence, 1)?;
        for _ in 0..1000 {
            if fence.GetCompletedValue() >= 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        device.GetDeviceRemovedReason()
    }
}

fn fill(at: *mut u8, len: usize, seed: u8) {
    for i in 0..len {
        // SAFETY: the caller's committed memory.
        unsafe { at.add(i).write((i as u8).wrapping_mul(13).wrapping_add(seed) ^ (i >> 16) as u8) };
    }
}

fn same(at: *const u8, bytes: &[u8]) -> bool {
    // SAFETY: the caller's committed memory of that length.
    unsafe { std::slice::from_raw_parts(at, bytes.len()) == bytes }
}

/// Where the heap of a case is opened.
#[derive(Clone, Copy, Debug)]
enum Kind {
    /// A view of ours of a `SEC_RESERVE` section whose pages the title committed through its
    /// own view (the page pool as `xmem` makes it).
    ReservedSectionView,
    /// A whole `SEC_COMMIT` section (`OpenExistingHeapFromFileMapping`).
    CommittedSection,
    /// A part of private memory.
    Private,
}

/// One case on a fresh device: what each step answered.
fn case(kind: Kind, cross: bool) -> Vec<String> {
    let mut lines = Vec::new();
    let Some((device, info, name)) = own_device() else {
        return lines;
    };
    let say = |lines: &mut Vec<String>, what: String| {
        lines.push(what);
        for m in messages(&info) {
            lines.push(format!("    debug layer: {m}"));
        }
    };
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    // SAFETY: plain query.
    let _ = unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS, (&raw mut options).cast(), size_of_val(&options) as u32) };
    say(&mut lines, format!("case {kind:?}, reserved buffer cross-adapter {cross}, on {name}: tiled resources tier {}", options.TiledResourcesTier.0));
    const SIZE: usize = 128 * K64;
    let invalid = windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    // SAFETY (the rest): memory, sections and views of the case's own, released at the end.
    unsafe {
        // (title address the bytes are seen at, heap, heap's first byte as our address, handle to close)
        let (title, heap, base, handle, ours): (*mut u8, windows::core::Result<ID3D12Heap>, *mut u8, *mut c_void, *mut c_void) = match kind {
            Kind::ReservedSectionView => {
                let handle = mem::CreateFileMappingW(invalid, std::ptr::null(), mem::PAGE_READWRITE | mem::SEC_RESERVE, 0, SIZE as u32, std::ptr::null());
                let title = mem::MapViewOfFile(handle, mem::FILE_MAP_WRITE, 0, 0, SIZE).Value.cast::<u8>();
                // The title commits pages 16..48 through its view.
                let committed = !mem::VirtualAlloc(title.add(16 * K64).cast(), 32 * K64, mem::MEM_COMMIT, mem::PAGE_READWRITE).is_null();
                let ours = mem::MapViewOfFile(handle, mem::FILE_MAP_WRITE, 0, 0, SIZE).Value;
                say(&mut lines, format!("  section SEC_RESERVE: handle {}, title view {}, committed {committed}, our view {}", !handle.is_null(), !title.is_null(), !ours.is_null()));
                let base = ours.cast::<u8>().add(16 * K64);
                let heap = open(&device, From::Part(base as usize, 32 * K64));
                (title.add(16 * K64), heap, base, handle, ours)
            }
            Kind::CommittedSection => {
                let handle = mem::CreateFileMappingW(invalid, std::ptr::null(), mem::PAGE_READWRITE | mem::SEC_COMMIT, 0, (32 * K64) as u32, std::ptr::null());
                let title = mem::MapViewOfFile(handle, mem::FILE_MAP_WRITE, 0, 0, 32 * K64).Value.cast::<u8>();
                let heap = open(&device, From::Section(handle as usize));
                (title, heap, title, handle, std::ptr::null_mut())
            }
            Kind::Private => {
                let p = mem::VirtualAlloc(std::ptr::null(), SIZE, mem::MEM_RESERVE | mem::MEM_COMMIT, mem::PAGE_READWRITE).cast::<u8>();
                let heap = open(&device, From::Part(p.add(16 * K64) as usize, 32 * K64));
                (p.add(16 * K64), heap, p.add(16 * K64), std::ptr::null_mut(), p.cast())
            }
        };
        let _ = base;
        say(&mut lines, format!("  heap opened: {}", match &heap { Ok(_) => "ok".to_owned(), Err(e) => format!("REFUSED {:#010x} {}", e.code().0, e.message()) }));
        if let Ok(heap) = &heap {
            let d = heap.GetDesc();
            say(&mut lines, format!("  heap: {} KiB, type {}, CPU pages {}, pool {}, flags {:#x}", d.SizeInBytes >> 10, d.Properties.Type.0, d.Properties.CPUPageProperty.0, d.Properties.MemoryPoolPreference.0, d.Flags.0));
            fill(title, 32 * K64, 7);
            let buffer = reserved(&device, 64 * K64 as u64, cross);
            say(&mut lines, format!("  reserved buffer: {}", match &buffer { Ok(_) => "ok".to_owned(), Err(e) => format!("REFUSED {:#010x} {}", e.code().0, e.message()) }));
            if let Ok(buffer) = &buffer {
                // Buffer tiles 8..12 onto heap tiles 2..6.
                let mapped = map(&device, buffer, 8, Some(heap), 2, 4);
                say(&mut lines, format!("  UpdateTileMappings onto the heap, then the device: {}", match &mapped { Ok(()) => "ok (not removed)".to_owned(), Err(e) => format!("REMOVED {:#010x} {}", e.code().0, e.message()) }));
                if mapped.is_ok() {
                    let mut rig = Rig::new(&device).expect("a rig");
                    let reads = rig.fetch(buffer, 8 * K64 as u64, 4 * K64).map(|got| same(title.add(2 * K64), &got));
                    say(&mut lines, format!("  the card reads the title's bytes through the tiles: {reads:?}"));
                    fill(title.add(2 * K64), 4 * K64, 99);
                    let again = rig.fetch(buffer, 8 * K64 as u64, 4 * K64).map(|got| same(title.add(2 * K64), &got));
                    say(&mut lines, format!("  and what the CPU wrote at the title's address afterwards, no call between: {again:?}"));
                    let new: Vec<u8> = (0..K64).map(|i| (i as u8) ^ 0xa5).collect();
                    let wrote = rig.store(buffer, 9 * K64 as u64, &new).map(|()| same(title.add(3 * K64), &new));
                    say(&mut lines, format!("  a copy on the card into the tile lands at the title's address: {wrote:?}"));
                    title.add(4 * K64).cast::<[u32; 3]>().write([40, 2, 0]);
                    let gpu = buffer.GetGPUVirtualAddress() + 10 * K64 as u64;
                    let shaded = rig.shade(gpu).map(|()| title.add(4 * K64).cast::<[u32; 3]>().read()[2] == 42);
                    say(&mut lines, format!("  a shader's store through unordered access lands at the title's address: {shaded:?}"));
                    // The same tiles let go (NULL), then onto a heap of the device's own, then back.
                    let null = map(&device, buffer, 8, None, 0, 4);
                    say(&mut lines, format!("  the tiles mapped NULL again: {null:?}"));
                    let zeros = rig.fetch(buffer, 8 * K64 as u64, K64).map(|got| got.iter().all(|&b| b == 0));
                    say(&mut lines, format!("  and read zeros: {zeros:?}"));
                    let back = map(&device, buffer, 8, Some(heap), 2, 4);
                    let reads = rig.fetch(buffer, 8 * K64 as u64, 4 * K64).map(|got| same(title.add(2 * K64), &got));
                    say(&mut lines, format!("  mapped onto the title's heap again {back:?}, reads the title's bytes {reads:?}"));
                }
            }
        }
        drop(heap);
        if !ours.is_null() && matches!(kind, Kind::ReservedSectionView) {
            mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: ours });
            mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: title.sub(16 * K64).cast() });
        }
        if matches!(kind, Kind::CommittedSection) {
            mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: title.cast() });
        }
        if matches!(kind, Kind::Private) {
            mem::VirtualFree(ours, 0, mem::MEM_RELEASE);
        }
        if !handle.is_null() {
            windows_sys::Win32::Foundation::CloseHandle(handle);
        }
    }
    lines
}

/// `cargo test -p darner-gpu tiles_onto_title_memory_probe -- --nocapture` with
/// `DARNER_ADAPTER` naming a card that is not the RTX 5070 (and `DARNER_TEST_DEBUG_LAYER=1`
/// for the layer's messages). Prints what each case answered; asserts nothing.
#[test]
fn tiles_onto_title_memory_probe() {
    for (kind, cross) in [
        (Kind::ReservedSectionView, false),
        (Kind::ReservedSectionView, true),
        (Kind::CommittedSection, false),
        (Kind::Private, false),
    ] {
        for line in case(kind, cross) {
            eprintln!("PROBE {line}");
        }
    }
}
