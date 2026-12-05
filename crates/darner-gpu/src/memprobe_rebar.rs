//! A probe, not a feature, for the planned memory-model overhaul: one
//! card-side address space equal to the console's 40-bit GPU addresses (a
//! reserved buffer whose 64 KiB tiles are mapped onto heaps holding the
//! game's memory), with each page backed by card memory, card memory the CPU
//! maps (`GPU_UPLOAD`, resizable BAR) or PC memory shared with the CPU (heaps
//! opened on existing memory). It asks the real NVIDIA adapter what that
//! costs and what it refuses; nothing here is reachable from a run.
//!
//! Ignored by default (it needs the card and some of it is slow). Run
//!
//! `cargo test --release --locked -p darner-gpu memprobe_rebar -- --ignored --nocapture --test-threads=1`
//!
//! and read the lines tagged `[item N]` (the task's eight items: features,
//! largest reserved buffer, raw views over it, tile mappings onto each heap
//! kind with a GPU read and a GPU write checked, the cost of
//! `UpdateTileMappings`, the GPU's read latency through each backing, where
//! `GPU_UPLOAD` mappings land in the CPU's address space, CPU write and read
//! speed). `MEMPROBE_ONLY=1,4` runs only those items; `MEMPROBE_KINDS=default,gpuupload`
//! (also `address`, `section`) only those heap kinds in items 4 to 6;
//! `MEMPROBE_OVERSIZE=1` adds to item 2 the sizes that end past 2^40, which
//! remove the device; `MEMPROBE_DEBUG=1` turns the D3D12 debug layer on (and
//! prints what it says), which makes every time meaningless.
//!
//! Tile mappings onto a heap opened on existing memory are refused and remove
//! the device on the software adapter (`inplace.rs` header); the card may
//! answer otherwise. Each heap kind therefore gets a device of its own, and a
//! device that is removed is reported and left. A removed device can leave the
//! driver unusable for the rest of the process (item 2 shows it for a buffer
//! that ends past 2^40), so the risky parts are best run one to a process.
//!
//! The game must not be running: the probe takes gigabytes of the card's and
//! the PC's memory and, in item 7, fills most of its own address space.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::panic::AssertUnwindSafe;
use std::time::Instant;

use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_12_0, ID3DBlob};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_TYPELESS, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_CREATE_FACTORY_FLAGS,
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter1,
    IDXGIAdapter3, IDXGIDevice, IDXGIFactory4,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, s};
use windows_sys::Win32::System::Memory as vm;

use crate::inplace::{From as Open, open};

const K64: u64 = 64 << 10;
const GIB: u64 = 1 << 30;

macro_rules! say {
    ($item:expr, $($arg:tt)*) => { println!("[item {}] {}", $item, format_args!($($arg)*)) };
}

fn hr<T>(result: &windows::core::Result<T>) -> String {
    match result {
        Ok(_) => "ok".to_owned(),
        Err(e) => format!("REFUSED {:#010x} ({})", e.code().0, e.message().trim().replace(['\r', '\n'], " ")),
    }
}

// ---------------------------------------------------------------------------
// Device, queue and small helpers.

fn debug_on() -> bool {
    std::env::var("MEMPROBE_DEBUG").is_ok_and(|v| v == "1")
}

fn nvidia() -> Option<(ID3D12Device, DXGI_ADAPTER_DESC1, IDXGIAdapter1)> {
    // SAFETY: plain DXGI enumeration and device creation on the card.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            i += 1;
            let Ok(desc) = adapter.GetDesc1() else { continue };
            if desc.VendorId != 0x10DE || desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            let mut device: Option<ID3D12Device> = None;
            if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).is_ok() {
                return device.map(|d| (d, desc, adapter));
            }
        }
        None
    }
}

/// Prints the debug layer's stored messages of `device` (when it is on).
fn drain(device: &ID3D12Device, label: &str) {
    if !debug_on() {
        return;
    }
    let Ok(queue) = device.cast::<ID3D12InfoQueue>() else { return };
    // SAFETY: the info queue's own message API; the buffer is sized by its first answer.
    unsafe {
        let n = queue.GetNumStoredMessages();
        println!("[debug layer] {label}: {n} stored message(s)");
        for i in 0..n.min(40) {
            let mut len = 0usize;
            let _ = queue.GetMessage(i, None, &mut len);
            let mut buffer = vec![0u64; len.div_ceil(8) + 1];
            let message = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
            if queue.GetMessage(i, Some(message), &mut len).is_ok() {
                let m = &*message;
                let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength.saturating_sub(1));
                println!("[debug layer]   severity {} id {}: {}", m.Severity.0, m.ID.0, String::from_utf8_lossy(text));
            }
        }
        queue.ClearStoredMessages();
    }
}

fn alive(device: &ID3D12Device) -> String {
    // SAFETY: a plain query.
    match unsafe { device.GetDeviceRemovedReason() } {
        Ok(()) => "alive".to_owned(),
        Err(e) => format!("REMOVED {:#010x}", e.code().0),
    }
}

fn feature<T: Default>(device: &ID3D12Device, which: D3D12_FEATURE) -> Option<T> {
    let mut data = T::default();
    // SAFETY: a plain query that fills our structure.
    unsafe { device.CheckFeatureSupport(which, (&raw mut data).cast(), size_of::<T>() as u32) }.ok()?;
    Some(data)
}

fn buffer_desc(size: u64, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    }
}

fn committed(
    device: &ID3D12Device,
    kind: D3D12_HEAP_TYPE,
    size: u64,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
) -> windows::core::Result<ID3D12Resource> {
    let mut out: Option<ID3D12Resource> = None;
    // SAFETY: plain creation with a valid description.
    unsafe {
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &buffer_desc(size, flags),
            state,
            None,
            &mut out,
        )?;
    }
    out.ok_or_else(windows::core::Error::empty)
}

fn reserved(device: &ID3D12Device, size: u64, flags: D3D12_RESOURCE_FLAGS) -> windows::core::Result<ID3D12Resource> {
    let mut out: Option<ID3D12Resource> = None;
    // SAFETY: plain creation with a valid description.
    unsafe { device.CreateReservedResource(&buffer_desc(size, flags), D3D12_RESOURCE_STATE_COMMON, None, &mut out)? };
    out.ok_or_else(windows::core::Error::empty)
}

fn placed(
    device: &ID3D12Device,
    heap: &ID3D12Heap,
    offset: u64,
    size: u64,
    flags: D3D12_RESOURCE_FLAGS,
) -> windows::core::Result<ID3D12Resource> {
    let mut out: Option<ID3D12Resource> = None;
    // SAFETY: plain creation in a live heap.
    unsafe { device.CreatePlacedResource(heap, offset, &buffer_desc(size, flags), D3D12_RESOURCE_STATE_COMMON, None, &mut out)? };
    out.ok_or_else(windows::core::Error::empty)
}

fn transition(res: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer in a barrier that is never dropped as an owner.
                pResource: unsafe { std::mem::transmute_copy(res) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

fn describe(heap: &ID3D12Heap) -> String {
    // SAFETY: a plain query.
    let d = unsafe { heap.GetDesc() };
    format!(
        "heap of {} MiB: type {} (1 default, 2 upload, 4 custom, 5 gpu-upload), CPU pages {}, pool {}, alignment {}, flags {:#x}",
        d.SizeInBytes >> 20,
        d.Properties.Type.0,
        d.Properties.CPUPageProperty.0,
        d.Properties.MemoryPoolPreference.0,
        d.Alignment,
        d.Flags.0
    )
}

fn address(p: usize) -> String {
    format!("{p:#018x} (below 2^32: {}, below 2^40: {})", p < 1 << 32, p < 1 << 40)
}

/// A queue, a list and a fence of the probe's own.
struct Gpu {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    done: u64,
    event: HANDLE,
}

impl Drop for Gpu {
    fn drop(&mut self) {
        // SAFETY: our own event.
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }
}

impl Gpu {
    fn new(device: &ID3D12Device) -> windows::core::Result<Gpu> {
        // SAFETY: plain creation of objects of our own.
        unsafe {
            let queue: ID3D12CommandQueue =
                device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            list.Close()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let event = CreateEventW(None, false, false, None)?;
            Ok(Gpu { device: device.clone(), queue, allocator, list, fence, done: 0, event })
        }
    }

    /// Signals the queue's fence and waits for it (20 s at most), then asks whether the device lives.
    fn wait(&mut self) -> windows::core::Result<()> {
        // SAFETY: our own queue, fence and event.
        unsafe {
            self.done += 1;
            self.queue.Signal(&self.fence, self.done)?;
            self.fence.SetEventOnCompletion(self.done, self.event)?;
            if WaitForSingleObject(self.event, 20_000).0 != 0 {
                return Err(windows::core::Error::from_hresult(E_FAIL));
            }
            self.device.GetDeviceRemovedReason()
        }
    }

    /// Records with `record`, runs it and waits.
    fn run(&mut self, record: impl FnOnce(&ID3D12GraphicsCommandList)) -> windows::core::Result<()> {
        // SAFETY: our own list and queue, one run at a time.
        unsafe {
            self.allocator.Reset()?;
            self.list.Reset(&self.allocator, None)?;
            record(&self.list);
            self.list.Close()?;
            self.queue.ExecuteCommandLists(&[Some(self.list.cast()?)]);
        }
        self.wait()
    }
}

// ---------------------------------------------------------------------------
// The shaders and the test bed that reads and writes through the reserved buffer.

const CONSTANTS: &str = "cbuffer K : register(b0) { uint a; uint b; uint steps; uint pad; };\n";
const RS_TABLE: &str = "RootConstants(num32BitConstants=4, b0), DescriptorTable(SRV(t0), UAV(u0))";
const RS_ROOT: &str = "RootConstants(num32BitConstants=4, b0), SRV(t0), DescriptorTable(UAV(u0))";
const RS_WRITE: &str = "RootConstants(num32BitConstants=4, b0), DescriptorTable(UAV(u0))";
const RS_WRITE_ROOT: &str = "RootConstants(num32BitConstants=4, b0), UAV(u0)";
/// The result buffer and the reserved buffer's UAV, two descriptors in a row.
const RS_UAV: &str = "RootConstants(num32BitConstants=4, b0), DescriptorTable(UAV(u0, numDescriptors=2))";
const SRC_SRV: &str = "ByteAddressBuffer src : register(t0);";
const SRC_UAV: &str = "RWByteAddressBuffer src : register(u1);";

fn read_source(rs: &str, src: &str) -> String {
    format!(
        "{CONSTANTS}{src}\nRWByteAddressBuffer res : register(u0);\n\
         [RootSignature(\"{rs}\")] [numthreads(1, 1, 1)]\nvoid main() {{ res.Store(0, src.Load(a)); res.Store(4, src.Load(a + 4)); }}\n"
    )
}

fn write_source(rs: &str) -> String {
    format!(
        "{CONSTANTS}RWByteAddressBuffer dst : register(u0);\n\
         [RootSignature(\"{rs}\")] [numthreads(1, 1, 1)]\nvoid main() {{ dst.Store(a, b); }}\n"
    )
}

/// 32 lanes, each chasing its own chain of `steps` dependent 4-byte loads.
fn chase_source(rs: &str, src: &str) -> String {
    format!(
        "{CONSTANTS}{src}\nRWByteAddressBuffer res : register(u0);\n\
         [RootSignature(\"{rs}\")] [numthreads(32, 1, 1)]\n\
         void main(uint t : SV_GroupIndex) {{\n  uint p = src.Load(t * 4);\n  [loop] for (uint i = 0; i < steps; i++) p = src.Load(p);\n  res.Store(t * 4, p);\n}}\n"
    )
}

struct Shader {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

fn shader(device: &ID3D12Device, source: &str) -> Result<Shader, String> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; then the blob's own bytes, which hold the root signature too.
    unsafe {
        if let Err(e) = D3DCompile(source.as_ptr().cast(), source.len(), s!("memprobe"), None, None, s!("main"), s!("cs_5_1"), 0, 0, &mut code, Some(&mut errors)) {
            let text = errors
                .map(|b| String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned())
                .unwrap_or_default();
            return Err(format!("shader: {e} {text}"));
        }
        let code = code.ok_or("no shader blob")?;
        let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
        let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes).map_err(|e| format!("root signature: {e}"))?;
        let pso = device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                ..Default::default()
            })
            .map_err(|e| format!("pipeline: {e}"))?;
        Ok(Shader { root, pso })
    }
}

/// How a shader reaches the reserved buffer.
#[derive(Clone, Copy, PartialEq)]
enum Access {
    /// A raw SRV in a descriptor table (the view says where it starts).
    Table,
    /// A root SRV given as a GPU virtual address.
    Root,
    /// A raw UAV in a descriptor table, read from.
    Uav,
}

impl Access {
    fn name(self) -> &'static str {
        match self {
            Access::Table => "table SRV",
            Access::Root => "root SRV (an address)",
            Access::Uav => "table UAV",
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Which {
    /// Two words read through the access.
    Read(Access),
    /// A word written through a table UAV.
    Write,
    /// A word written through a root UAV (an address).
    WriteRoot,
    /// The pointer chase through the access, timed.
    Chase(Access),
}

struct Bed {
    gpu: Gpu,
    read_table: Shader,
    read_root: Shader,
    read_uav: Shader,
    write: Shader,
    write_root: Shader,
    chase_table: Shader,
    chase_root: Shader,
    chase_uav: Shader,
    heap: ID3D12DescriptorHeap,
    inc: u32,
    result: ID3D12Resource,
    back: ID3D12Resource,
    stamps: ID3D12QueryHeap,
    stamp_back: ID3D12Resource,
    frequency: f64,
}

impl Bed {
    fn new(device: &ID3D12Device) -> Result<Bed, String> {
        let gpu = Gpu::new(device).map_err(|e| format!("queue: {e}"))?;
        let read_table = shader(device, &read_source(RS_TABLE, SRC_SRV))?;
        let read_root = shader(device, &read_source(RS_ROOT, SRC_SRV))?;
        let read_uav = shader(device, &read_source(RS_UAV, SRC_UAV))?;
        let write = shader(device, &write_source(RS_WRITE))?;
        let write_root = shader(device, &write_source(RS_WRITE_ROOT))?;
        let chase_table = shader(device, &chase_source(RS_TABLE, SRC_SRV))?;
        let chase_root = shader(device, &chase_source(RS_ROOT, SRC_SRV))?;
        let chase_uav = shader(device, &chase_source(RS_UAV, SRC_UAV))?;
        // SAFETY: plain creation of objects of our own and a view of the result buffer.
        unsafe {
            let heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 4,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .map_err(|e| format!("descriptor heap: {e}"))?;
            let inc = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            let result = committed(device, D3D12_HEAP_TYPE_DEFAULT, 4096, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON)
                .map_err(|e| format!("result buffer: {e}"))?;
            let back = committed(device, D3D12_HEAP_TYPE_READBACK, 4096, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)
                .map_err(|e| format!("readback buffer: {e}"))?;
            let stamp_back = committed(device, D3D12_HEAP_TYPE_READBACK, 64, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)
                .map_err(|e| format!("stamp buffer: {e}"))?;
            let mut stamps: Option<ID3D12QueryHeap> = None;
            device
                .CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 }, &mut stamps)
                .map_err(|e| format!("query heap: {e}"))?;
            let frequency = gpu.queue.GetTimestampFrequency().map_err(|e| format!("timestamp frequency: {e}"))? as f64;
            let bed = Bed {
                gpu,
                read_table,
                read_root,
                read_uav,
                write,
                write_root,
                chase_table,
                chase_root,
                chase_uav,
                heap,
                inc,
                result,
                back,
                stamps: stamps.ok_or("no query heap")?,
                stamp_back,
                frequency,
            };
            bed.uav(&bed.result, 0, 1024, 1);
            Ok(bed)
        }
    }

    fn cpu(&self, slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: a plain query of the heap's start.
        let start = unsafe { self.heap.GetCPUDescriptorHandleForHeapStart() };
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + (slot * self.inc) as usize }
    }

    fn gpu_handle(&self, slot: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        // SAFETY: a plain query of the heap's start.
        let start = unsafe { self.heap.GetGPUDescriptorHandleForHeapStart() };
        D3D12_GPU_DESCRIPTOR_HANDLE { ptr: start.ptr + u64::from(slot * self.inc) }
    }

    /// A raw SRV of `num` 4-byte elements from element `first`, in slot 0.
    fn srv(&self, buf: &ID3D12Resource, first: u64, num: u32) {
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV { FirstElement: first, NumElements: num, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW },
            },
        };
        // SAFETY: a live buffer and a slot of our own heap.
        unsafe { self.gpu.device.CreateShaderResourceView(buf, Some(&raw const desc), self.cpu(0)) };
    }

    /// A raw UAV of `num` 4-byte elements from element `first`, in `slot`.
    fn uav(&self, buf: &ID3D12Resource, first: u64, num: u32, slot: u32) {
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV { FirstElement: first, NumElements: num, StructureByteStride: 0, CounterOffsetInBytes: 0, Flags: D3D12_BUFFER_UAV_FLAG_RAW },
            },
        };
        // SAFETY: a live buffer and a slot of our own heap.
        unsafe { self.gpu.device.CreateUnorderedAccessView(buf, None::<&ID3D12Resource>, Some(&raw const desc), self.cpu(slot)) };
    }

    /// One dispatch of `which` over `buf` (its view or address already set).
    fn launch(&mut self, which: Which, buf: &ID3D12Resource, consts: [u32; 4], root_va: u64, timed: bool) -> windows::core::Result<()> {
        let sh = match which {
            Which::Read(Access::Table) => &self.read_table,
            Which::Read(Access::Root) => &self.read_root,
            Which::Read(Access::Uav) => &self.read_uav,
            Which::Write => &self.write,
            Which::WriteRoot => &self.write_root,
            Which::Chase(Access::Table) => &self.chase_table,
            Which::Chase(Access::Root) => &self.chase_root,
            Which::Chase(Access::Uav) => &self.chase_uav,
        };
        let (root, pso) = (sh.root.clone(), sh.pso.clone());
        let (heap, result, back) = (self.heap.clone(), self.result.clone(), self.back.clone());
        let (stamps, stamp_back) = (self.stamps.clone(), self.stamp_back.clone());
        let (slot0, slot1, slot2) = (self.gpu_handle(0), self.gpu_handle(1), self.gpu_handle(2));
        let writes = matches!(which, Which::Write | Which::WriteRoot);
        let access = match which {
            Which::Read(a) | Which::Chase(a) => Some(a),
            Which::Write | Which::WriteRoot => None,
        };
        let buf_state = if matches!(access, None | Some(Access::Uav)) {
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS
        } else {
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
        };
        self.gpu.run(|l| {
            // SAFETY: recording on our own open list with live objects.
            unsafe {
                let mut before = vec![transition(buf, D3D12_RESOURCE_STATE_COMMON, buf_state)];
                if !writes {
                    before.push(transition(&result, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS));
                }
                l.ResourceBarrier(&before);
                l.SetDescriptorHeaps(&[Some(heap)]);
                l.SetComputeRootSignature(&root);
                l.SetPipelineState(&pso);
                l.SetComputeRoot32BitConstants(0, 4, consts.as_ptr().cast(), 0);
                match access {
                    Some(Access::Table) => l.SetComputeRootDescriptorTable(1, slot0),
                    Some(Access::Root) => {
                        l.SetComputeRootShaderResourceView(1, root_va);
                        l.SetComputeRootDescriptorTable(2, slot1);
                    }
                    Some(Access::Uav) => l.SetComputeRootDescriptorTable(1, slot1),
                    None if which == Which::WriteRoot => l.SetComputeRootUnorderedAccessView(1, root_va),
                    None => l.SetComputeRootDescriptorTable(1, slot2),
                }
                if timed {
                    l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                }
                l.Dispatch(1, 1, 1);
                if timed {
                    l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                    l.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &stamp_back, 0);
                }
                let mut after = vec![transition(buf, buf_state, D3D12_RESOURCE_STATE_COMMON)];
                if !writes {
                    after.push(transition(&result, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE));
                }
                l.ResourceBarrier(&after);
                if !writes {
                    l.CopyBufferRegion(&back, 0, &result, 0, 256);
                    l.ResourceBarrier(&[transition(&result, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
                }
            }
        })
    }

    /// The first `n` words the last read or chase stored.
    fn result_words(&self, n: usize) -> Vec<u32> {
        let mut data = std::ptr::null_mut();
        // SAFETY: a mapping of our readback buffer, which holds 256 bytes the copy wrote.
        unsafe {
            if self.back.Map(0, None, Some(&mut data)).is_err() {
                return Vec::new();
            }
            let words = std::slice::from_raw_parts(data.cast::<u32>(), n).to_vec();
            self.back.Unmap(0, None);
            words
        }
    }

    /// Two words from byte `a` of the view `[first_byte, first_byte + bytes)` of `buf`, through a table SRV.
    fn read_view(&mut self, buf: &ID3D12Resource, first_byte: u64, bytes: u64, a: u32) -> windows::core::Result<Vec<u32>> {
        self.srv(buf, first_byte / 4, (bytes / 4).min(u64::from(u32::MAX)) as u32);
        self.launch(Which::Read(Access::Table), buf, [a, 0, 0, 0], 0, false)?;
        Ok(self.result_words(2))
    }

    /// The same through a table UAV.
    fn read_uav(&mut self, buf: &ID3D12Resource, first_byte: u64, bytes: u64, a: u32) -> windows::core::Result<Vec<u32>> {
        self.uav(buf, first_byte / 4, (bytes / 4).min(u64::from(u32::MAX)) as u32, 2);
        self.launch(Which::Read(Access::Uav), buf, [a, 0, 0, 0], 0, false)?;
        Ok(self.result_words(2))
    }

    /// Two words from byte `a` of the buffer's address `va`, through a root SRV.
    fn read_root(&mut self, buf: &ID3D12Resource, va: u64, a: u32) -> windows::core::Result<Vec<u32>> {
        self.launch(Which::Read(Access::Root), buf, [a, 0, 0, 0], va, false)?;
        Ok(self.result_words(2))
    }

    /// The GPU stores `value` at byte `a` of the view `[first_byte, first_byte + bytes)` of `buf`.
    fn write_view(&mut self, buf: &ID3D12Resource, first_byte: u64, bytes: u64, a: u32, value: u32) -> windows::core::Result<()> {
        self.uav(buf, first_byte / 4, (bytes / 4).min(u64::from(u32::MAX)) as u32, 2);
        self.launch(Which::Write, buf, [a, value, 0, 0], 0, false)
    }

    /// The GPU stores `value` at byte `a` of the buffer's address `va`, through a root UAV.
    fn write_root(&mut self, buf: &ID3D12Resource, va: u64, a: u32, value: u32) -> windows::core::Result<()> {
        self.launch(Which::WriteRoot, buf, [a, value, 0, 0], va, false)
    }

    /// The GPU copies `data` into `buf` at `offset` (through an upload buffer).
    fn copy_up(&mut self, buf: &ID3D12Resource, offset: u64, data: &[u8]) -> windows::core::Result<()> {
        let up = committed(&self.gpu.device, D3D12_HEAP_TYPE_UPLOAD, data.len() as u64, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ)?;
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the mapping holds the buffer's bytes until unmapped.
        unsafe {
            up.Map(0, None, Some(&mut mapped))?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), mapped.cast::<u8>(), data.len());
            up.Unmap(0, None);
        }
        self.gpu.run(|l| {
            // SAFETY: two live buffers, the range inside both.
            unsafe {
                l.ResourceBarrier(&[transition(buf, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
                l.CopyBufferRegion(buf, offset, &up, 0, data.len() as u64);
                l.ResourceBarrier(&[transition(buf, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
            }
        })
    }

    /// `n` bytes of `buf` at `offset`, copied back by the GPU.
    fn copy_down(&mut self, buf: &ID3D12Resource, offset: u64, n: usize) -> windows::core::Result<Vec<u8>> {
        let down = committed(&self.gpu.device, D3D12_HEAP_TYPE_READBACK, n as u64, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;
        self.gpu.run(|l| {
            // SAFETY: two live buffers, the range inside both.
            unsafe {
                l.ResourceBarrier(&[transition(buf, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                l.CopyBufferRegion(&down, 0, buf, offset, n as u64);
                l.ResourceBarrier(&[transition(buf, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
            }
        })?;
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the mapping holds `n` bytes until unmapped.
        unsafe {
            down.Map(0, None, Some(&mut mapped))?;
            let bytes = std::slice::from_raw_parts(mapped.cast::<u8>(), n).to_vec();
            down.Unmap(0, None);
            Ok(bytes)
        }
    }

    fn timestamps_ns(&self) -> f64 {
        let mut data = std::ptr::null_mut();
        // SAFETY: a mapping of our readback buffer, which holds the two stamps the list resolved.
        unsafe {
            if self.stamp_back.Map(0, None, Some(&mut data)).is_err() {
                return f64::NAN;
            }
            let t = std::slice::from_raw_parts(data.cast::<u64>(), 2);
            let ns = t[1].saturating_sub(t[0]) as f64 / self.frequency * 1e9;
            self.stamp_back.Unmap(0, None);
            ns
        }
    }
}

// ---------------------------------------------------------------------------
// Backings: the four kinds of heap a tile can be mapped onto.

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Default,
    GpuUpload,
    Address,
    Section,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Default => "DEFAULT heap",
            Kind::GpuUpload => "GPU_UPLOAD heap",
            Kind::Address => "heap opened on VirtualAlloc memory",
            Kind::Section => "heap opened on a SEC_COMMIT section",
        }
    }
}

enum Memory {
    None,
    Virtual(*mut c_void),
    Section { handle: *mut c_void, view: *mut c_void },
}

struct Backing {
    kind: Kind,
    heap: Option<ID3D12Heap>,
    /// The CPU's address of heap byte 0 (null for a DEFAULT heap).
    cpu: *mut u8,
    tiles: u32,
    buffer: Option<ID3D12Resource>,
    memory: Memory,
    how: String,
}

impl Drop for Backing {
    fn drop(&mut self) {
        self.buffer = None;
        self.heap = None;
        // SAFETY: memory and handles made in `new`, released once, after the heap that stood on them.
        unsafe {
            match self.memory {
                Memory::None => {}
                Memory::Virtual(p) => {
                    vm::VirtualFree(p, 0, vm::MEM_RELEASE);
                }
                Memory::Section { handle, view } => {
                    vm::UnmapViewOfFile(vm::MEMORY_MAPPED_VIEW_ADDRESS { Value: view });
                    windows_sys::Win32::Foundation::CloseHandle(handle);
                }
            }
        }
    }
}

impl Backing {
    fn new(device: &ID3D12Device, kind: Kind, tiles: u32) -> Result<Backing, String> {
        let size = u64::from(tiles) * K64;
        let mut b = Backing { kind, heap: None, cpu: std::ptr::null_mut(), tiles, buffer: None, memory: Memory::None, how: String::new() };
        match kind {
            Kind::Default | Kind::GpuUpload => {
                let desc = D3D12_HEAP_DESC {
                    SizeInBytes: size,
                    Properties: D3D12_HEAP_PROPERTIES {
                        Type: if kind == Kind::Default { D3D12_HEAP_TYPE_DEFAULT } else { D3D12_HEAP_TYPE_GPU_UPLOAD },
                        ..Default::default()
                    },
                    Alignment: 0,
                    Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
                };
                let mut heap: Option<ID3D12Heap> = None;
                // SAFETY: plain creation.
                unsafe { device.CreateHeap(&desc, &mut heap) }.map_err(|e| format!("CreateHeap: {e}"))?;
                let heap = heap.ok_or("no heap")?;
                if kind == Kind::GpuUpload {
                    let buffer = placed(device, &heap, 0, size, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS).map_err(|e| format!("placed buffer: {e}"))?;
                    let mut data = std::ptr::null_mut();
                    // SAFETY: a live buffer in a CPU-visible heap.
                    unsafe { buffer.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }), Some(&mut data)) }.map_err(|e| format!("Map: {e}"))?;
                    b.cpu = data.cast();
                    b.buffer = Some(buffer);
                }
                b.heap = Some(heap);
            }
            Kind::Address => {
                // SAFETY: an allocation of our own, released in `drop`.
                let base = unsafe { vm::VirtualAlloc(std::ptr::null(), size as usize, vm::MEM_RESERVE | vm::MEM_COMMIT, vm::PAGE_READWRITE) };
                if base.is_null() {
                    return Err("VirtualAlloc failed".into());
                }
                b.memory = Memory::Virtual(base);
                b.cpu = base.cast();
                let part = open(device, Open::Part(base as usize, size as usize));
                let heap = match part {
                    Ok(h) => {
                        b.how = "OpenExistingHeapFromAddress1 (a part)".into();
                        h
                    }
                    Err(e) => {
                        let whole = open(device, Open::Region(base as usize));
                        b.how = format!("OpenExistingHeapFromAddress1 gave {e}; OpenExistingHeapFromAddress (whole allocation): {}", hr(&whole));
                        whole.map_err(|e| format!("{} -> {e}", b.how))?
                    }
                };
                b.heap = Some(heap);
            }
            Kind::Section => {
                // SAFETY: a section of our own, released in `drop`.
                let handle = unsafe {
                    vm::CreateFileMappingW(
                        windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
                        std::ptr::null(),
                        vm::PAGE_READWRITE | vm::SEC_COMMIT,
                        (size >> 32) as u32,
                        size as u32,
                        std::ptr::null(),
                    )
                };
                if handle.is_null() {
                    return Err("CreateFileMappingW failed".into());
                }
                // SAFETY: a view of the whole section.
                let view = unsafe { vm::MapViewOfFile(handle, vm::FILE_MAP_WRITE, 0, 0, 0) }.Value;
                b.memory = Memory::Section { handle, view };
                if view.is_null() {
                    return Err("MapViewOfFile failed".into());
                }
                b.cpu = view.cast();
                b.how = "OpenExistingHeapFromFileMapping".into();
                b.heap = Some(open(device, Open::Section(handle as usize)).map_err(|e| format!("OpenExistingHeapFromFileMapping: {e}"))?);
            }
        }
        Ok(b)
    }

    fn heap(&self) -> &ID3D12Heap {
        self.heap.as_ref().expect("heap")
    }

    fn visible(&self) -> bool {
        !self.cpu.is_null()
    }
}

/// `UpdateTileMappings` of `buf` with the given regions and ranges, on `queue`.
#[allow(clippy::too_many_arguments)]
fn update(
    queue: &ID3D12CommandQueue,
    buf: &ID3D12Resource,
    heap: &ID3D12Heap,
    coords: &[D3D12_TILED_RESOURCE_COORDINATE],
    sizes: &[D3D12_TILE_REGION_SIZE],
    flags: &[D3D12_TILE_RANGE_FLAGS],
    offsets: &[u32],
    counts: &[u32],
) {
    // SAFETY: a live reserved buffer and heap; the arrays hold one entry per region and range.
    unsafe {
        queue.UpdateTileMappings(
            buf,
            coords.len() as u32,
            Some(coords.as_ptr()),
            Some(sizes.as_ptr()),
            heap,
            counts.len() as u32,
            Some(flags.as_ptr()),
            Some(offsets.as_ptr()),
            Some(counts.as_ptr()),
            D3D12_TILE_MAPPING_FLAG_NONE,
        );
    }
}

fn region(n: u32) -> D3D12_TILE_REGION_SIZE {
    D3D12_TILE_REGION_SIZE { NumTiles: n, UseBox: false.into(), Width: 0, Height: 0, Depth: 0 }
}

/// Maps `n` contiguous tiles from buffer tile `buf_tile` to heap tile `heap_tile` in one call; waits and checks the device.
fn map_run(gpu: &mut Gpu, buf: &ID3D12Resource, heap: &ID3D12Heap, buf_tile: u32, heap_tile: u32, n: u32) -> windows::core::Result<()> {
    let at = D3D12_TILED_RESOURCE_COORDINATE { X: buf_tile, Y: 0, Z: 0, Subresource: 0 };
    update(&gpu.queue, buf, heap, &[at], &[region(n)], &[D3D12_TILE_RANGE_FLAG_NONE], &[heap_tile], &[n]);
    gpu.wait()
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

// ---------------------------------------------------------------------------
// Items 1 to 3.

fn item1() {
    let Some((device, desc, adapter)) = nvidia() else {
        say!(1, "no NVIDIA adapter with a D3D12 device");
        return;
    };
    let name = String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_owned();
    say!(1, "adapter: {name}, vendor {:#x}, device {:#x}, revision {}", desc.VendorId, desc.DeviceId, desc.Revision);
    say!(
        1,
        "memory: dedicated video {} MiB, dedicated system {} MiB, shared system {} MiB",
        desc.DedicatedVideoMemory >> 20,
        desc.DedicatedSystemMemory >> 20,
        desc.SharedSystemMemory >> 20
    );
    // SAFETY: plain DXGI queries.
    unsafe {
        if let Ok(v) = adapter.CheckInterfaceSupport(&IDXGIDevice::IID) {
            say!(1, "user-mode driver version {}.{}.{}.{}", (v >> 48) & 0xffff, (v >> 32) & 0xffff, (v >> 16) & 0xffff, v & 0xffff);
        }
        if let Ok(a3) = adapter.cast::<IDXGIAdapter3>() {
            for (group, label) in [(DXGI_MEMORY_SEGMENT_GROUP_LOCAL, "local (card)"), (DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, "non-local (PC)")] {
                let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                if a3.QueryVideoMemoryInfo(0, group, &mut info).is_ok() {
                    say!(1, "video memory {label}: budget {} MiB, in use {} MiB", info.Budget >> 20, info.CurrentUsage >> 20);
                }
            }
        }
    }
    say!(
        1,
        "device interfaces: Device3 {}, Device5 {}, Device13 {} (OpenExistingHeapFromAddress1)",
        device.cast::<ID3D12Device3>().is_ok(),
        device.cast::<ID3D12Device5>().is_ok(),
        device.cast::<ID3D12Device13>().is_ok()
    );
    if let Some(v) = feature::<D3D12_FEATURE_DATA_GPU_VIRTUAL_ADDRESS_SUPPORT>(&device, D3D12_FEATURE_GPU_VIRTUAL_ADDRESS_SUPPORT) {
        say!(
            1,
            "GPU_VIRTUAL_ADDRESS_SUPPORT: MaxGPUVirtualAddressBitsPerResource {}, MaxGPUVirtualAddressBitsPerProcess {}",
            v.MaxGPUVirtualAddressBitsPerResource,
            v.MaxGPUVirtualAddressBitsPerProcess
        );
    } else {
        say!(1, "GPU_VIRTUAL_ADDRESS_SUPPORT: query refused");
    }
    if let Some(o) = feature::<D3D12_FEATURE_DATA_D3D12_OPTIONS>(&device, D3D12_FEATURE_D3D12_OPTIONS) {
        say!(
            1,
            "OPTIONS: TiledResourcesTier {} (1..4), ResourceBindingTier {} (1..3), ResourceHeapTier {}, VirtualAddressBitsPerResource {}, CrossAdapterRowMajorTextureSupported {}",
            o.TiledResourcesTier.0,
            o.ResourceBindingTier.0,
            o.ResourceHeapTier.0,
            o.MaxGPUVirtualAddressBitsPerResource,
            o.CrossAdapterRowMajorTextureSupported.as_bool()
        );
    }
    if let Some(o) = feature::<D3D12_FEATURE_DATA_D3D12_OPTIONS16>(&device, D3D12_FEATURE_D3D12_OPTIONS16) {
        say!(1, "OPTIONS16: GPUUploadHeapSupported {}, DynamicDepthBiasSupported {}", o.GPUUploadHeapSupported.as_bool(), o.DynamicDepthBiasSupported.as_bool());
    } else {
        say!(1, "OPTIONS16: query refused");
    }
    if let Some(o) = feature::<D3D12_FEATURE_DATA_D3D12_OPTIONS19>(&device, D3D12_FEATURE_D3D12_OPTIONS19) {
        say!(
            1,
            "OPTIONS19: MaxViewDescriptorHeapSize {}, MaxSamplerDescriptorHeapSize {}, ComputeOnlyCustomHeapSupported {}",
            o.MaxViewDescriptorHeapSize,
            o.MaxSamplerDescriptorHeapSize,
            o.ComputeOnlyCustomHeapSupported.as_bool()
        );
    } else {
        say!(1, "OPTIONS19: query refused (not available)");
    }
    if let Some(a) = feature::<D3D12_FEATURE_DATA_ARCHITECTURE1>(&device, D3D12_FEATURE_ARCHITECTURE1) {
        say!(1, "ARCHITECTURE1: UMA {}, CacheCoherentUMA {}, IsolatedMMU {}", a.UMA.as_bool(), a.CacheCoherentUMA.as_bool(), a.IsolatedMMU.as_bool());
    }
}

/// Where the card puts the first reserved buffer (every size gave this start).
const VA_BASE: u64 = 0x2_e000_0000;

/// The sizes item 2 tries that are safe, smallest first: the powers of two from 2^32 to 2^39 and sizes between
/// 2^39 and 2^40. The first run showed that a buffer that ends past 2^40 removes the device (reserved buffers start
/// at [`VA_BASE`], 11.5 GiB, so 2^40 does not fit under 2^40).
fn safe_sizes() -> Vec<(String, u64)> {
    let mut v: Vec<(String, u64)> = (32..=39).map(|e| (format!("2^{e}"), 1u64 << e)).collect();
    v.push(("2^39 + 2^38".into(), (1u64 << 39) + (1 << 38)));
    for back in [256u64, 128, 64, 32, 16, 12] {
        v.push((format!("2^40 - {back} GiB"), (1u64 << 40) - back * GIB));
    }
    v.sort_by_key(|c| c.1);
    v
}

/// The sizes that may remove the device (`MEMPROBE_OVERSIZE=1`; a run of their own): around the exact fit under
/// 2^40, then 2^40 and a few beyond.
fn risky_sizes() -> Vec<(String, u64)> {
    let fit = (1u64 << 40) - VA_BASE;
    vec![
        ("2^40 - 11.5 GiB - 256 MiB".into(), fit - (256 << 20)),
        ("2^40 - 11.5 GiB - 64 KiB".into(), fit - K64),
        ("2^40 - 11.5 GiB (ends exactly at 2^40)".into(), fit),
        ("2^40 - 11.5 GiB + 64 KiB".into(), fit + K64),
        ("2^40 - 11 GiB".into(), (1u64 << 40) - 11 * GIB),
        ("2^40".into(), 1u64 << 40),
        ("2^41 (beyond the plan)".into(), 1u64 << 41),
        ("2^44 (beyond the plan)".into(), 1u64 << 44),
        ("2^47 (beyond the plan)".into(), 1u64 << 47),
    ]
}

/// One size tried on a device of its own (a refused size may remove the device): the answers for a buffer with and
/// without the unordered-access flag (one after the other, not at the same time), the buffer's address range, and
/// whether the device lived.
fn try_size(label: &str, size: u64, verbose: bool) -> bool {
    let Some((device, ..)) = nvidia() else { return false };
    let uav = reserved(&device, size, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    // SAFETY: a plain query of a live resource.
    let va = uav.as_ref().ok().map(|r| unsafe { r.GetGPUVirtualAddress() });
    let uav_hr = hr(&uav);
    let uav_ok = uav.is_ok();
    drop(uav);
    let plain = if verbose { Some(reserved(&device, size, D3D12_RESOURCE_FLAG_NONE)) } else { None };
    // SAFETY: a plain query.
    let removed = unsafe { device.GetDeviceRemovedReason() };
    if verbose {
        say!(
            2,
            "reserved buffer {label} = {size} bytes: with ALLOW_UNORDERED_ACCESS {uav_hr}, without {}; device afterwards: {}",
            plain.as_ref().map_or_else(String::new, hr),
            if removed.is_ok() { "alive".to_owned() } else { hr(&removed) }
        );
        if let Some(va) = va {
            say!(2, "  GPU virtual address {va:#x} .. {:#x} (aligned to 64 KiB: {})", va + size, va % K64 == 0);
        }
        if removed.is_err() {
            let fresh = nvidia().map(|(d, ..)| reserved(&d, GIB, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS));
            say!(
                2,
                "  a fresh device afterwards makes a 1 GiB reserved buffer: {}",
                fresh.as_ref().map_or_else(|| "no device".to_owned(), hr)
            );
        }
    }
    uav_ok && removed.is_ok()
}

/// The size of the largest reserved buffer of the safe sizes that can be made (0: none), found once.
fn best_size() -> u64 {
    static BEST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BEST.get_or_init(|| safe_sizes().iter().rev().find(|c| try_size(&c.0, c.1, false)).map_or(0, |c| c.1))
}

/// A reserved buffer of the largest safe size that can be made, and that size.
fn largest_reserved(device: &ID3D12Device) -> Option<(ID3D12Resource, u64)> {
    let size = best_size();
    if size == 0 {
        return None;
    }
    match reserved(device, size, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) {
        Ok(b) => Some((b, size)),
        Err(e) => {
            println!("[probe] a reserved buffer of {size} bytes on this device: {e}");
            None
        }
    }
}

fn item2() {
    for (label, size) in safe_sizes() {
        try_size(&label, size, true);
    }
}

/// A raw SRV (or UAV) of `num` 4-byte elements over a fresh largest reserved buffer, from byte `at` of it
/// (`u64::MAX`: ending at its end), made on a device of its own. An invalid view removes the device with no error
/// from the call, and a removed device leaves the driver unusable for the rest of the process, so the parent runs
/// each of these in a process of its own ([`spawn_case`]).
fn view_case(num: u32, at: u64, uav: bool) {
    let Some((device, ..)) = nvidia() else { return };
    let Ok(bed) = Bed::new(&device) else { return };
    let Some((buf, size)) = largest_reserved(&device) else { return };
    let bytes = u64::from(num) * 4;
    let first = if at == u64::MAX { size.saturating_sub(bytes) } else { at };
    if uav {
        bed.uav(&buf, first / 4, num, 2);
    } else {
        bed.srv(&buf, first / 4, num);
    }
    say!(
        3,
        "raw {} view of NumElements {num} ({bytes} bytes) at byte {first:#x} (FirstElement {:#x}, buffer {size} bytes{}): the call returned; device {}",
        if uav { "UAV" } else { "SRV" },
        first / 4,
        if at == u64::MAX { ", ending at its end" } else { "" },
        alive(&device)
    );
    drain(&device, "a view");
}

/// A tile of a DEFAULT heap mapped at byte `at` of `buf` and filled with words that name `h`, written by a shader
/// through a root UAV (a copy into the buffer at 4 GiB or more does not land, and a table UAV reaches only part of the
/// buffer: see [`tile_threshold_case`] and item 3).
fn seed_tile(bed: &mut Bed, heap: &Backing, buf: &ID3D12Resource, at: u64, h: u32) -> windows::core::Result<()> {
    map_run(&mut bed.gpu, buf, heap.heap(), (at / K64) as u32, h, 1)?;
    // SAFETY: a plain query of a live resource.
    let va = unsafe { buf.GetGPUVirtualAddress() } + at;
    for (off, w) in [(0u32, 0xD000_0000u32 | h), (4, 0xD100_0000 | h), (65528, 0xD200_0000 | h), (65532, 0xD300_0000 | h)] {
        bed.write_root(buf, va, off, w)?;
    }
    Ok(())
}

fn check(got: windows::core::Result<Vec<u32>>, want: [u32; 2]) -> String {
    match got {
        Ok(v) if v == want => "OK".to_owned(),
        Ok(v) => format!("WRONG (read {v:x?}, wanted {want:x?})"),
        Err(e) => format!("FAILED {:#010x} ({})", e.code().0, e.message().trim().replace(['\r', '\n'], " ")),
    }
}

/// The GPU reads a 64 KiB tile at byte `at` of the reserved buffer (`u64::MAX`: its last tile) of a DEFAULT heap, through a
/// 64 KiB table SRV and through a root SRV (an address).
fn read_offset_case(at: u64) {
    let Some((device, ..)) = nvidia() else { return };
    let Ok(mut bed) = Bed::new(&device) else { return };
    let Some((buf, size)) = largest_reserved(&device) else { return };
    let at = if at == u64::MAX { size - K64 } else { at };
    let Ok(heap) = Backing::new(&device, Kind::Default, 4) else { return };
    if let Err(e) = seed_tile(&mut bed, &heap, &buf, at, 1) {
        say!(3, "GPU read at byte {at:#x} of {size}: mapping and filling the tile: FAILED {e}; device {}", alive(&device));
        return;
    }
    // SAFETY: a plain query of a live resource.
    let va = unsafe { buf.GetGPUVirtualAddress() } + at;
    // What the copy engine finds there, and (past 4 GiB) what the same tile of the buffer's first 4 GiB holds.
    let copied = bed.copy_down(&buf, at + 65528, 8).map(|b| [u32::from_le_bytes(b[..4].try_into().unwrap_or_default()), u32::from_le_bytes(b[4..].try_into().unwrap_or_default())]);
    say!(3, "a copy back from the mapped tile at byte {at:#x}: {}", check(copied.map(|w| w.to_vec()), [0xD200_0001, 0xD300_0001]));
    if at >= 1 << 32 {
        let low = at & 0xFFFF_FFFF;
        let alias = check(bed.read_root(&buf, va - at + low, 65528), [0xD200_0001, 0xD300_0001]);
        say!(3, "the same tile taken modulo 4 GiB (byte {low:#x}), read through a root SRV: {alias}");
    }
    // The table SRV last: when it cannot reach it removes the device.
    let root = check(bed.read_root(&buf, va, 65528), [0xD200_0001, 0xD300_0001]);
    say!(3, "GPU read of a mapped tile at byte {at:#x} of the buffer (address {va:#x}), root SRV: {root}; device {}", alive(&device));
    let uav = check(bed.read_uav(&buf, at, K64, 65528), [0xD200_0001, 0xD300_0001]);
    say!(3, "GPU read of a mapped tile at byte {at:#x}, table UAV of 64 KiB (FirstElement {:#x}): {uav}; device {}", at / 4, alive(&device));
    let table = check(bed.read_view(&buf, at, K64, 65528), [0xD200_0001, 0xD300_0001]);
    say!(3, "GPU read of a mapped tile at byte {at:#x}, table SRV of 64 KiB (FirstElement {:#x}): {table}; device {}", at / 4, alive(&device));
    drain(&device, "after the reads");
}

/// The GPU reads through a table SRV (or UAV) of `num` elements from the start of the reserved buffer, with tiles
/// mapped at its start and at the end of the part a 32-bit byte offset reaches (4 GiB), and an unmapped place between.
fn read_big_case(num: u32, uav: bool) {
    let Some((device, ..)) = nvidia() else { return };
    let Ok(mut bed) = Bed::new(&device) else { return };
    let Some((buf, size)) = largest_reserved(&device) else { return };
    let Ok(heap) = Backing::new(&device, Kind::Default, 4) else { return };
    let bytes = (u64::from(num) * 4).min(size);
    let reach = bytes.min(4 * GIB) & !(K64 - 1);
    let end = reach - K64;
    if let Err(e) = seed_tile(&mut bed, &heap, &buf, 0, 1).and_then(|()| seed_tile(&mut bed, &heap, &buf, end, 2)) {
        say!(3, "GPU read through a view of {num} elements: mapping and filling: FAILED {e}; device {}", alive(&device));
        return;
    }
    let mut read = |a: u32| if uav { bed.read_uav(&buf, 0, bytes, a) } else { bed.read_view(&buf, 0, bytes, a) };
    let first = check(read(0), [0xD000_0001, 0xD100_0001]);
    let state = alive(&device);
    let last = check(read((end + 65528) as u32), [0xD200_0002, 0xD300_0002]);
    let hole = if end > 2 * K64 { check(read((end / 2) as u32), [0, 0]) } else { "n/a".to_owned() };
    say!(
        3,
        "GPU read through a table {} of {num} elements ({bytes} bytes) from byte 0: first words {first} (device {state}); last 8 bytes of the first 4 GiB (32-bit offset {:#x}) {last}; \
         an unmapped place {hole} (0 expected on tier 2 and up)",
        if uav { "UAV" } else { "SRV" },
        end + 65528
    );
    drain(&device, "after the reads");
}

/// Where tile mappings and copies stop working: a first run found that a tile mapped at byte 4 GiB (buffer tile 65536)
/// or beyond, filled by a copy, reads zeros. Eight tiles from buffer tile `first_tile` are mapped in one call onto a
/// DEFAULT heap and the first word of each is written by a shader; each is read back by a copy and by the GPU through
/// a root SRV, and so is the tile 65536 lower (to see whether the index wrapped).
fn tile_threshold_case(first_tile: u32) {
    let Some((device, ..)) = nvidia() else { return };
    let Ok(mut bed) = Bed::new(&device) else { return };
    let Some((buf, _)) = largest_reserved(&device) else { return };
    let Ok(heap) = Backing::new(&device, Kind::Default, 16) else { return };
    let n = 8u32;
    let mapped = map_run(&mut bed.gpu, &buf, heap.heap(), first_tile, 0, n);
    say!(3, "mapping {n} tiles from buffer tile {first_tile} in one call: {}", hr(&mapped));
    if mapped.is_err() {
        return;
    }
    // SAFETY: a plain query of a live resource.
    let va0 = unsafe { buf.GetGPUVirtualAddress() };
    // The first word of each tile is written by a shader (through a root UAV at the tile).
    for k in 0..n {
        let tile = first_tile + k;
        if let Err(e) = bed.write_root(&buf, va0 + u64::from(tile) * K64, 0, 0xC000_0000u32 | tile) {
            say!(3, "shader write into buffer tile {tile}: FAILED {e}");
            return;
        }
    }
    for k in 0..n {
        let tile = first_tile + k;
        let want = 0xC000_0000u32 | tile;
        let at = u64::from(tile) * K64;
        let copy = bed.copy_down(&buf, at, 4).map(|b| u32::from_le_bytes(b[..4].try_into().unwrap_or_default()));
        let root = bed.read_root(&buf, va0 + at, 0).map(|w| w[0]);
        let low_tile = tile & 0xFFFF;
        let low = if tile >= 0x1_0000 { bed.read_root(&buf, va0 + u64::from(low_tile) * K64, 0).map(|w| w[0]).map_or_else(|e| format!("{e}"), |v| format!("{v:#x}")) } else { "-".to_owned() };
        say!(
            3,
            "buffer tile {tile} (byte {at:#x}), wanted {want:#x}: copy back {}, root SRV {}; tile {low_tile} (index modulo 65536) reads {low}",
            copy.map_or_else(|e| format!("{e}"), |v| format!("{v:#x}")),
            root.map_or_else(|e| format!("{e}"), |v| format!("{v:#x}"))
        );
    }
}

/// A UAV view that starts below 4 GiB and is read past byte 4 GiB of the buffer (it starts at 2 GiB and is 4 GiB - 4
/// bytes long: tiles mapped at its start and 3.5 GiB into it, buffer byte 5.5 GiB), against the views of item 3 that
/// start at 0 (a 32-bit byte offset cannot reach past 4 GiB from the view's start).
fn read_across_case() {
    let Some((device, ..)) = nvidia() else { return };
    let Ok(mut bed) = Bed::new(&device) else { return };
    let Some((buf, _)) = largest_reserved(&device) else { return };
    let Ok(heap) = Backing::new(&device, Kind::Default, 4) else { return };
    let (first, bytes) = (2 * GIB, 4 * GIB - 4);
    let inner = 7 * GIB / 2;
    if let Err(e) = seed_tile(&mut bed, &heap, &buf, first, 1).and_then(|()| seed_tile(&mut bed, &heap, &buf, first + inner, 2)) {
        say!(3, "UAV view across 4 GiB: mapping and filling: FAILED {e}");
        return;
    }
    let a = check(bed.read_uav(&buf, first, bytes, 0), [0xD000_0001, 0xD100_0001]);
    let b = check(bed.read_uav(&buf, first, bytes, (inner + 65528) as u32), [0xD200_0002, 0xD300_0002]);
    say!(
        3,
        "a table UAV view starting at byte {first:#x} (below 4 GiB), {bytes} bytes long, read at its start {a} and at its offset {inner:#x} (buffer byte {:#x}, past 4 GiB) {b}; device {}",
        first + inner,
        alive(&device)
    );
}

/// Four reserved buffers of exactly 4 GiB at once, each with a tile mapped at its start and one at its last tile,
/// read at the start through a table SRV, a table UAV and a root SRV, and at the last tile through a table UAV and a
/// root SRV (a 64 KiB SRV at the last tile would end at 4 GiB, which removes the device).
fn windows_case() {
    let Some((device, ..)) = nvidia() else { return };
    let Ok(mut bed) = Bed::new(&device) else { return };
    let Ok(heap) = Backing::new(&device, Kind::Default, 16) else { return };
    let mut buffers = Vec::new();
    for i in 0..4 {
        match reserved(&device, 4 * GIB, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) {
            // SAFETY: a plain query of a live resource.
            Ok(b) => {
                let va = unsafe { b.GetGPUVirtualAddress() };
                say!(3, "window {i}: a reserved buffer of exactly 4 GiB made, GPU addresses {va:#x} .. {:#x}", va + 4 * GIB);
                buffers.push(b);
            }
            Err(e) => {
                say!(3, "window {i}: a reserved buffer of exactly 4 GiB: REFUSED {e}");
                return;
            }
        }
    }
    for (i, buf) in buffers.iter().enumerate() {
        let h = 1 + 2 * i as u32;
        let last = 4 * GIB - K64;
        if let Err(e) = seed_tile(&mut bed, &heap, buf, 0, h).and_then(|()| seed_tile(&mut bed, &heap, buf, last, h + 1)) {
            say!(3, "window {i}: mapping and filling: FAILED {e}");
            continue;
        }
        // SAFETY: a plain query of a live resource.
        let va = unsafe { buf.GetGPUVirtualAddress() };
        let root = check(bed.read_root(buf, va, 0), [0xD000_0000 | h, 0xD100_0000 | h]);
        let uav = check(bed.read_uav(buf, 0, 4 * GIB - 4, 0), [0xD000_0000 | h, 0xD100_0000 | h]);
        let uav_last = check(bed.read_uav(buf, 0, 4 * GIB - 4, (last + 65528) as u32), [0xD200_0000 | h + 1, 0xD300_0000 | h + 1]);
        let root_last = check(bed.read_root(buf, va + last, 65528), [0xD200_0000 | h + 1, 0xD300_0000 | h + 1]);
        let srv = check(bed.read_view(buf, 0, K64, 0), [0xD000_0000 | h, 0xD100_0000 | h]);
        say!(
            3,
            "window {i}: at its start: root SRV {root}, table UAV (view of 4 GiB - 4) {uav}, table SRV (64 KiB) {srv}; at its last tile: table UAV {uav_last}, root SRV {root_last}; device {}",
            alive(&device)
        );
    }
}

/// Verify that the roadmap's two overlapping windows really share the
/// backing bytes, and that rebinding one window leaves its neighbour alone.
#[test]
#[ignore = "requires an NVIDIA D3D12 device with reserved buffers"]
fn roadmap5_window_remap_matches_reference() {
    let (device, adapter, _) = nvidia().expect("NVIDIA D3D12 device");
    let mut bed = Bed::new(&device).expect("probe queue and buffers");
    let overlap = 2 * GIB;
    let views = [(crate::page_backing::BASE + overlap as usize, (2 * K64) as usize, 1, 0)];
    let plan = crate::page_backing::plan(&views);
    assert_eq!(plan.physical_pages, 2);
    let backing = Backing::new(&device, Kind::Default, plan.physical_pages as u32).expect("local backing heap");
    let heap = backing.heap.as_ref().expect("local backing has a heap");
    let windows = std::array::from_fn::<_, 2, _>(|_| {
        reserved(&device, 4 * GIB, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS).expect("4 GiB reserved window")
    });
    for (window, entries) in windows.iter().zip(&plan.windows) {
        let coords: Vec<_> = entries.iter().map(|&(tile, _)| D3D12_TILED_RESOURCE_COORDINATE {
            X: tile as u32, Y: 0, Z: 0, Subresource: 0,
        }).collect();
        let offsets: Vec<_> = entries.iter().map(|&(_, tile)| tile as u32).collect();
        let n = entries.len();
        update(&bed.gpu.queue, window, heap, &coords, &vec![region(1); n], &vec![D3D12_TILE_RANGE_FLAG_NONE; n], &offsets, &vec![1; n]);
    }
    bed.gpu.wait().expect("initial mappings");

    let first: Vec<_> = (0..K64).map(|i| (i ^ (i >> 8)) as u8).collect();
    let second: Vec<_> = first.iter().map(|byte| !byte).collect();
    let bytes = [first.as_slice(), second.as_slice()].concat();
    bed.gpu.run(|list| unsafe { list.ResourceBarrier(&[crate::alias_rt::aliasing_barrier(&windows[0])]) })
        .expect("activate the left window");
    bed.copy_up(&windows[0], overlap, &bytes).expect("upload two reference pages through the left window");
    bed.gpu.run(|list| unsafe { list.ResourceBarrier(&[crate::alias_rt::aliasing_barrier(&windows[1])]) })
        .expect("activate the right window");
    let shared = bed.copy_down(&windows[1], 0, bytes.len()).expect("read both pages through the right window");
    assert!(shared == bytes, "the right window must see both pages uploaded through the left window");

    map_run(&mut bed.gpu, &windows[1], heap, 0, 1, 1).expect("rebind the first right-window tile to the second backing page");
    let rebound = bed.copy_down(&windows[1], 0, second.len()).expect("read the rebound tile");
    assert!(rebound == second, "rebinding must reveal the second page without uploading it again");
    bed.gpu.run(|list| unsafe { list.ResourceBarrier(&[crate::alias_rt::aliasing_barrier(&windows[0])]) })
        .expect("reactivate the left window");
    let left = bed.copy_down(&windows[0], overlap, bytes.len()).expect("read the original left mapping");
    assert!(left == bytes, "rebinding the right window must leave the left mapping and bytes intact");
    // SAFETY: the adapter's description is a NUL-terminated UTF-16 array.
    let adapter = windows::core::PCWSTR(adapter.Description.as_ptr());
    println!("Roadmap 5 overlap and rebind checks passed on {}", unsafe { adapter.to_string() }.expect("adapter name"));
}

fn item3() {
    let layer = if debug_on() { "debug layer on: its messages follow" } else { "debug layer off: the runtime validates nothing and the call returns nothing, so each case is a process of its own and the device is asked afterwards" };
    say!(3, "{layer}");
    for num in [16384u32, 1 << 27, 1 << 28, 1 << 29, (1 << 30) - 1, 1 << 30, (1 << 30) + 1, 1 << 31, u32::MAX] {
        for at in [0u64, u64::MAX] {
            spawn_case(&format!("3v:{num}:{at}:0"));
        }
    }
    for num in [1u32 << 27, 1 << 30, u32::MAX] {
        spawn_case(&format!("3v:{num}:{}:1", u64::MAX));
    }
    for at in [1u64 << 31, 0xA000_0000, 0xC000_0000, 0xE000_0000, (1 << 32) - K64, 1 << 32, 1 << 33, 1 << 36, 1 << 38, 1 << 39] {
        spawn_case(&format!("3v:16384:{at}:0"));
    }
    for at in [
        0u64,
        1 << 31,
        0xA000_0000,
        0xC000_0000,
        0xE000_0000,
        (1 << 32) - K64,
        1 << 32,
        1 << 33,
        (1 << 34) - K64,
        1 << 34,
        1 << 35,
        1 << 36,
        1 << 38,
        1 << 39,
        u64::MAX,
    ] {
        spawn_case(&format!("3o:{at}"));
    }
    for num in [1u32 << 27, 1 << 28, 1 << 29, (1 << 30) - 1, 1 << 30] {
        spawn_case(&format!("3b:{num}:0"));
        spawn_case(&format!("3b:{num}:1"));
    }
    spawn_case("3t:65532");
    spawn_case("3t:131068");
    spawn_case("3x");
    spawn_case("3w");
    // SRV views that start at 0 and end past the first 2 GiB, against ones that start later.
    for (num, at) in [(1u32 << 29, 1u64 << 30), (1 << 29, 1 << 31), (1 << 28, 3 << 30)] {
        spawn_case(&format!("3v:{num}:{at}:0"));
    }
}

// ---------------------------------------------------------------------------
// Items 4 to 6, per heap kind.

/// Words of the chase region: a header page and 2^22 slots of 32 bytes.
const REGION: u64 = K64 + (1 << 22) * 32;
const LANES: u32 = 32;
const STEPS: u32 = 4096;

fn mix22(k: u32) -> u32 {
    let m = (1u32 << 22) - 1;
    let mut x = k & m;
    x = x.wrapping_mul(0x9E37_79B1) & m;
    x ^= x >> 11;
    x = x.wrapping_mul(0x85EB_CA6B) & m;
    x ^= x >> 13;
    x = x.wrapping_mul(0xC2B2_AE35) & m;
    x ^ (x >> 15)
}

fn slot_offset(k: u32) -> u32 {
    K64 as u32 + mix22(k) * 32
}

/// The words (offset, value) that make 32 chains of 4096 steps, and each chain's last position.
fn chains() -> (Vec<(u32, u32)>, Vec<u32>) {
    let mut words = Vec::with_capacity((LANES * STEPS + LANES) as usize);
    let mut last = Vec::new();
    for t in 0..LANES {
        words.push((t * 4, slot_offset(t * STEPS)));
        for i in 0..STEPS {
            let here = slot_offset(t * STEPS + i);
            let next = if i + 1 < STEPS { slot_offset(t * STEPS + i + 1) } else { here };
            words.push((here, next));
        }
        last.push(slot_offset(t * STEPS + STEPS - 1));
    }
    (words, last)
}

/// Writes the chains at `base_offset` of the backing's CPU memory (`cpu`), or builds them into one buffer for a copy.
fn fill_chains(bed: &mut Bed, cpu: Option<*mut u8>, base: u64, buf: &ID3D12Resource, words: &[(u32, u32)]) -> windows::core::Result<()> {
    if let Some(cpu) = cpu {
        for &(off, val) in words {
            // SAFETY: inside the backing's mapped memory (the region is mapped from heap byte `base`).
            unsafe { cpu.add(base as usize + off as usize).cast::<u32>().write_volatile(val) };
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        Ok(())
    } else {
        let mut data = vec![0u8; REGION as usize];
        for &(off, val) in words {
            data[off as usize..off as usize + 4].copy_from_slice(&val.to_le_bytes());
        }
        bed.copy_up(buf, base, &data)
    }
}

/// ns per dependent 4-byte load of 32 lanes chasing through the view `[first, first + REGION)` of `buf`.
fn chase_line(bed: &mut Bed, buf: &ID3D12Resource, first: u64, last: &[u32], access: Access) -> String {
    let mut root_va = 0;
    match access {
        Access::Table => bed.srv(buf, first / 4, (REGION / 4) as u32),
        Access::Uav => bed.uav(buf, first / 4, (REGION / 4) as u32, 2),
        // SAFETY: a plain query of a live resource.
        Access::Root => root_va = unsafe { buf.GetGPUVirtualAddress() } + first,
    }
    let consts = [0, 0, STEPS - 1, 0];
    let mut samples = Vec::new();
    let mut verified = false;
    for rep in 0..9 {
        if let Err(e) = bed.launch(Which::Chase(access), buf, consts, root_va, true) {
            return format!("via {}: FAILED ({e})", access.name());
        }
        if rep == 0 {
            verified = bed.result_words(LANES as usize) == last;
        }
        if rep >= 2 {
            samples.push(bed.timestamps_ns());
        }
    }
    let min = samples.iter().copied().fold(f64::MAX, f64::min);
    let med = median(&mut samples);
    format!(
        "via {}: {:.0} ns per step (median of 7; best {:.0}), {STEPS} dependent loads per lane, {LANES} lanes in one group; chains read back correctly: {verified}",
        access.name(),
        med / f64::from(STEPS),
        min / f64::from(STEPS)
    )
}

fn latency_reference(bed: &mut Bed, words: &[(u32, u32)], last: &[u32]) {
    let device = bed.gpu.device.clone();
    let made = committed(&device, D3D12_HEAP_TYPE_DEFAULT, REGION, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON);
    match made {
        Ok(buf) => {
            if let Err(e) = fill_chains(bed, None, 0, &buf, words) {
                say!(6, "reference committed DEFAULT buffer: fill failed {e}");
                return;
            }
            for access in [Access::Root, Access::Uav, Access::Table] {
                say!(6, "reference, plain committed DEFAULT buffer of {} MiB: {}", REGION >> 20, chase_line(bed, &buf, 0, last, access));
            }
        }
        Err(e) => say!(6, "reference buffer: REFUSED {e}"),
    }
}

/// The three checks of item 4 on one tile; one line.
fn check_tile(bed: &mut Bed, b: &Backing, buf: &ID3D12Resource, buf_tile: u32, heap_tile: u32, label: &str) -> bool {
    let name = b.kind.name();
    let mapped = map_run(&mut bed.gpu, buf, b.heap(), buf_tile, heap_tile, 1);
    if mapped.is_err() {
        say!(4, "[{name}] {label} (buffer tile {buf_tile} -> heap tile {heap_tile}): UpdateTileMappings then wait: {}", hr(&mapped));
        return false;
    }
    let tag = heap_tile;
    let vals = [0xA000_0000 | tag, 0xA100_0000 | tag, 0xA200_0000 | tag, 0xA300_0000 | tag];
    let offs = [0usize, 4, 65528, 65532];
    let at = u64::from(buf_tile) * K64;
    if b.visible() {
        for (o, v) in offs.iter().zip(vals) {
            // SAFETY: inside the backing's mapped memory.
            unsafe { b.cpu.add(heap_tile as usize * K64 as usize + o).cast::<u32>().write_volatile(v) };
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    } else {
        // The CPU cannot map a DEFAULT heap: the words are written by a shader instead, through a root UAV (a copy
        // into the buffer at 4 GiB or more does not land, see item 3).
        // SAFETY: a plain query of a live resource.
        let va = unsafe { buf.GetGPUVirtualAddress() } + at;
        for (o, v) in offs.iter().zip(vals) {
            if let Err(e) = bed.write_root(buf, va, *o as u32, v) {
                say!(4, "[{name}] {label}: mapped, but the shader write of the first data: {}", hr(&Err::<(), _>(e)));
                return false;
            }
        }
    }
    let same = |got: windows::core::Result<Vec<u32>>, want: [u32; 2]| match got {
        Ok(v) if v == want => "OK".to_owned(),
        Ok(v) => format!("WRONG ({v:x?})"),
        Err(e) => format!("FAILED {:#010x}", e.code().0),
    };
    // The table SRV only where item 3 showed it can reach (the buffer's first 2 GiB); a view past that removes the device.
    let uav_lo = same(bed.read_uav(buf, at, K64, 0), [vals[0], vals[1]]);
    let uav_hi = same(bed.read_uav(buf, at, K64, 65528), [vals[2], vals[3]]);
    // SAFETY: a plain query of a live resource.
    let va = unsafe { buf.GetGPUVirtualAddress() } + at;
    let root_lo = same(bed.read_root(buf, va, 0), [vals[0], vals[1]]);
    let root_hi = same(bed.read_root(buf, va, 65528), [vals[2], vals[3]]);
    let table = if at < GIB {
        let lo = same(bed.read_view(buf, at, K64, 0), [vals[0], vals[1]]);
        let hi = same(bed.read_view(buf, at, K64, 65528), [vals[2], vals[3]]);
        format!("{lo}/{hi}")
    } else {
        "not tried (cannot reach this far)".to_owned()
    };
    let written = 0xBE00_0000 | tag;
    let wrote = bed.write_root(buf, va, 64, written);
    let seen = if wrote.is_err() {
        format!("GPU write FAILED ({})", hr(&wrote))
    } else if b.visible() {
        // SAFETY: inside the backing's mapped memory.
        let got = unsafe { b.cpu.add(heap_tile as usize * K64 as usize + 64).cast::<u32>().read_volatile() };
        if got == written { "OK".to_owned() } else { format!("WRONG ({got:#x})") }
    } else {
        let again = check(bed.read_root(buf, va, 64), [written, 0]);
        format!("{again} (a GPU read of it: the CPU cannot map this heap)")
    };
    // The same through a table UAV (which reaches only part of the buffer), at byte 128 of the tile.
    let table_value = written ^ 0x100;
    let seen_table = if bed.write_view(buf, at, K64, 128, table_value).is_err() {
        "FAILED".to_owned()
    } else if b.visible() {
        // SAFETY: inside the backing's mapped memory.
        let got = unsafe { b.cpu.add(heap_tile as usize * K64 as usize + 128).cast::<u32>().read_volatile() };
        if got == table_value { "OK".to_owned() } else { format!("WRONG ({got:#x})") }
    } else {
        check(bed.read_root(buf, va, 128), [table_value, 0])
    };
    say!(
        4,
        "[{name}] {label} (buffer tile {buf_tile} -> heap tile {heap_tile}): UpdateTileMappings accepted; GPU read of the CPU's data (first/last words): table UAV {uav_lo}/{uav_hi}, root SRV {root_lo}/{root_hi}, table SRV {table}; \
         CPU sees the GPU's write: through a root UAV {seen}; through a table UAV {seen_table}"
    );
    [&uav_lo, &uav_hi, &root_lo, &root_hi].iter().all(|s| s.as_str() == "OK")
}

/// Item 5: what `UpdateTileMappings` costs on this heap.
fn tile_costs(bed: &mut Bed, b: &Backing, buf: &ID3D12Resource) {
    let name = b.kind.name();
    let heap = b.heap().clone();
    let tiles = b.tiles;
    let reps = 7;
    for n in [1u32, 16, 256, 4096] {
        if n > tiles {
            continue;
        }
        // One call, one region of n contiguous tiles.
        let mut call = Vec::new();
        let mut all = Vec::new();
        let mut failed = None;
        for rep in 0..reps {
            let at = D3D12_TILED_RESOURCE_COORDINATE { X: 0, Y: 0, Z: 0, Subresource: 0 };
            // (The two heap offsets alternate unless the run fills the heap.)
            let heap_tile = if n < tiles { (rep % 2) as u32 } else { 0 };
            let t0 = Instant::now();
            update(&bed.gpu.queue, buf, &heap, &[at], &[region(n)], &[D3D12_TILE_RANGE_FLAG_NONE], &[heap_tile], &[n]);
            call.push(t0.elapsed().as_secs_f64() * 1e6);
            if let Err(e) = bed.gpu.wait() {
                failed = Some(e);
                break;
            }
            all.push(t0.elapsed().as_secs_f64() * 1e6);
        }
        if let Some(e) = failed {
            say!(5, "[{name}] {n} tiles, one contiguous run: FAILED {e}");
            return;
        }
        say!(5, "[{name}] {n:>4} tiles, one region of contiguous tiles: call {:.1} us, call + fence wait {:.1} us (median of {reps})", median(&mut call), median(&mut all));

        // One call, n regions of one tile each, scattered in the buffer and in the heap.
        let coords: Vec<_> = (0..n).map(|i| D3D12_TILED_RESOURCE_COORDINATE { X: i * 3, Y: 0, Z: 0, Subresource: 0 }).collect();
        let sizes = vec![region(1); n as usize];
        let flags = vec![D3D12_TILE_RANGE_FLAG_NONE; n as usize];
        let counts = vec![1u32; n as usize];
        let mut call = Vec::new();
        let mut all = Vec::new();
        for rep in 0..reps {
            // A shuffle of the heap's tiles (a bijection on 0..4096), rotated each repetition.
            let offsets: Vec<u32> = (0..n).map(|i| (mix12(i) + rep as u32) % tiles).collect();
            let t0 = Instant::now();
            update(&bed.gpu.queue, buf, &heap, &coords, &sizes, &flags, &offsets, &counts);
            call.push(t0.elapsed().as_secs_f64() * 1e6);
            if let Err(e) = bed.gpu.wait() {
                say!(5, "[{name}] {n} scattered single tiles: FAILED {e}");
                return;
            }
            all.push(t0.elapsed().as_secs_f64() * 1e6);
        }
        say!(5, "[{name}] {n:>4} tiles, {n} regions of one scattered tile in one call: call {:.1} us, call + fence wait {:.1} us (median of {reps})", median(&mut call), median(&mut all));
    }
    // 1,000 calls of one tile each.
    let mut call = Vec::new();
    let mut all = Vec::new();
    for rep in 0..reps {
        let t0 = Instant::now();
        for i in 0..1000u32 {
            let at = D3D12_TILED_RESOURCE_COORDINATE { X: i * 3, Y: 0, Z: 0, Subresource: 0 };
            update(&bed.gpu.queue, buf, &heap, &[at], &[region(1)], &[D3D12_TILE_RANGE_FLAG_NONE], &[(i + rep as u32) % tiles], &[1]);
        }
        call.push(t0.elapsed().as_secs_f64() * 1e6);
        if let Err(e) = bed.gpu.wait() {
            say!(5, "[{name}] 1,000 calls: FAILED {e}");
            return;
        }
        all.push(t0.elapsed().as_secs_f64() * 1e6);
    }
    let (c, a) = (median(&mut call), median(&mut all));
    say!(5, "[{name}] 1,000 calls of one tile each: {c:.0} us in the calls ({:.2} us a call), {a:.0} us with the fence wait (median of {reps})", c / 1000.0);
}

fn mix12(k: u32) -> u32 {
    let m = 4095u32;
    let mut x = k & m;
    x = x.wrapping_mul(0x9E37_79B1) & m;
    x ^= x >> 5;
    x = x.wrapping_mul(0x85EB_CA6B) & m;
    x ^ (x >> 7)
}

/// Whether item `n` was asked for (`MEMPROBE_ONLY`; all by default).
fn only(n: u32) -> bool {
    static WANTED: std::sync::OnceLock<Option<Vec<u32>>> = std::sync::OnceLock::new();
    WANTED
        .get_or_init(|| std::env::var("MEMPROBE_ONLY").ok().map(|v| v.split(',').filter_map(|s| s.trim().parse().ok()).collect()))
        .as_ref()
        .is_none_or(|w| w.contains(&n))
}

fn kind_stage(kind: Kind) {
    let name = kind.name();
    let Some((device, ..)) = nvidia() else { return };
    let mut bed = match Bed::new(&device) {
        Ok(b) => b,
        Err(e) => {
            say!(4, "[{name}] test bed: {e}");
            return;
        }
    };
    let Some((buf, size)) = largest_reserved(&device) else {
        say!(4, "[{name}] no reserved buffer to map");
        return;
    };
    let backing = match Backing::new(&device, kind, 4096) {
        Ok(b) => b,
        Err(e) => {
            say!(4, "[{name}] the heap: REFUSED {e}");
            return;
        }
    };
    say!(4, "[{name}] the heap: ok{}; {}", if backing.how.is_empty() { String::new() } else { format!(" via {}", backing.how) }, describe(backing.heap()));
    if only(4) {
        let last = (size / K64 - 1) as u32;
        let mut alive = true;
        for (tile, h, label) in [(0u32, 2u32, "low"), ((size / K64 / 2) as u32, 3, "middle"), (last, 4, "high (last tile of the buffer)")] {
            if !check_tile(&mut bed, &backing, &buf, tile, h, label) && bed.gpu.device_removed() {
                alive = false;
                break;
            }
        }
        drain(&device, name);
        if !alive {
            say!(4, "[{name}] the device was removed ({}); no more on this heap", hr(&unsafe { device.GetDeviceRemovedReason() }));
            say!(11, "[{name}] no pointer chase through a tile of this heap: the tile mapping was refused above (the chase through a placed buffer follows)");
            return;
        }
    }
    if only(5) {
        tile_costs(&mut bed, &backing, &buf);
        drain(&device, name);
    }
    if only(6) {
        let (words, last) = chains();
        if kind == Kind::Default {
            latency_reference(&mut bed, &words, &last);
        }
        let tiles = (REGION / K64) as u32;
        let high = (size / K64) as u32 - tiles;
        // Low: the region at the start of the buffer, then the same heap memory again at the buffer's end.
        let mapped = map_run(&mut bed.gpu, &buf, backing.heap(), 0, 0, tiles);
        if mapped.is_err() {
            say!(6, "[{name}] mapping the {tiles} tiles of the region: {}", hr(&mapped));
            return;
        }
        let cpu = backing.visible().then_some(backing.cpu);
        if let Err(e) = fill_chains(&mut bed, cpu, 0, &buf, &words) {
            say!(6, "[{name}] filling the chains: FAILED {e}");
            return;
        }
        // The table SRV last: it is the access that may not reach past the buffer's first 2 GiB.
        for access in [Access::Root, Access::Uav, Access::Table] {
            say!(6, "[{name}] region of {} MiB at the start of the buffer, {}", REGION >> 20, chase_line(&mut bed, &buf, 0, &last, access));
        }
        if let Err(e) = map_run(&mut bed.gpu, &buf, backing.heap(), high, 0, tiles) {
            say!(6, "[{name}] mapping the region at the buffer's end: FAILED {e}");
            return;
        }
        for access in [Access::Root, Access::Uav] {
            say!(
                6,
                "[{name}] same heap memory mapped at the buffer's end (tile {high}), {}",
                chase_line(&mut bed, &buf, u64::from(high) * K64, &last, access)
            );
        }
        drain(&device, name);
    }
}

/// Tile mappings onto a heap opened on existing memory are refused (the device is removed), so for those heaps the
/// next best thing: a buffer placed over the start of the opened heap (not tiled) and the same chase through it, a
/// check that a GPU write lands where the CPU sees it, and that a CPU write is seen by the GPU. This is what the GPU's
/// read latency from the PC's memory is, without the reserved buffer.
fn placed_case(kind: Kind) {
    let name = kind.name();
    let Some((device, ..)) = nvidia() else { return };
    let Ok(mut bed) = Bed::new(&device) else { return };
    let backing = match Backing::new(&device, kind, 4096) {
        Ok(b) => b,
        Err(e) => {
            say!(6, "[{name}] the heap: REFUSED {e}");
            return;
        }
    };
    let buffer = match crate::inplace::place(&device, backing.heap(), 0, REGION) {
        Ok(b) => b,
        Err(e) => {
            say!(6, "[{name}] a buffer of {} MiB placed over the start of the opened heap: REFUSED {e}", REGION >> 20);
            return;
        }
    };
    // SAFETY: a plain query of a live resource.
    let va = unsafe { buffer.GetGPUVirtualAddress() };
    say!(6, "[{name}] a buffer of {} MiB placed over the start of the opened heap (not tiled): ok, GPU address {va:#x}", REGION >> 20);
    // CPU write, GPU read; GPU write, CPU read.
    // SAFETY: the backing's CPU memory, 256 MiB, which the placed buffer covers from its start.
    unsafe { backing.cpu.add(4096).cast::<u32>().write_volatile(0xFACE_0001) };
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    let read = check(bed.read_root(&buffer, va, 4096), [0xFACE_0001, 0]);
    let wrote = bed.write_root(&buffer, va, 8192, 0xFACE_0002);
    // SAFETY: as above.
    let seen = unsafe { backing.cpu.add(8192).cast::<u32>().read_volatile() };
    say!(
        4,
        "[{name}] (through a placed buffer instead of tile mappings) a CPU write is read by the GPU through a root SRV: {read}; a GPU write through a root UAV is seen by the CPU: {} ({})",
        if wrote.is_ok() && seen == 0xFACE_0002 { "OK" } else { "WRONG" },
        hr(&wrote)
    );
    let (words, last) = chains();
    if let Err(e) = fill_chains(&mut bed, Some(backing.cpu), 0, &buffer, &words) {
        say!(6, "[{name}] filling the chains: FAILED {e}");
        return;
    }
    for access in [Access::Root, Access::Uav, Access::Table] {
        say!(11, "[{name}] (a placed buffer instead of a tile: the tile mapping is refused, item 4) placed buffer of {} MiB, {}", REGION >> 20, chase_line(&mut bed, &buffer, 0, &last, access));
    }
    drain(&device, name);
}

impl Gpu {
    fn device_removed(&self) -> bool {
        // SAFETY: a plain query.
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }
}

// ---------------------------------------------------------------------------
// Item 7: where mappings of GPU_UPLOAD memory land in the CPU's address space.

/// A committed GPU_UPLOAD buffer of `size`, mapped.
fn upload_mapped(device: &ID3D12Device, size: u64) -> windows::core::Result<(ID3D12Resource, *mut u8)> {
    let buffer = committed(device, D3D12_HEAP_TYPE_GPU_UPLOAD, size, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON)?;
    let mut data = std::ptr::null_mut();
    // SAFETY: a live buffer in a CPU-visible heap.
    unsafe { buffer.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }), Some(&mut data))? };
    Ok((buffer, data.cast()))
}

/// A GPU_UPLOAD heap with a buffer placed over all of it, mapped.
fn heap_mapped(device: &ID3D12Device, size: u64) -> windows::core::Result<(ID3D12Heap, ID3D12Resource, *mut u8)> {
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: size,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    unsafe { device.CreateHeap(&desc, &mut heap)? };
    let heap = heap.ok_or_else(windows::core::Error::empty)?;
    let buffer = placed(device, &heap, 0, size, D3D12_RESOURCE_FLAG_NONE)?;
    let mut data = std::ptr::null_mut();
    // SAFETY: a live buffer in a CPU-visible heap.
    unsafe { buffer.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }), Some(&mut data))? };
    Ok((heap, buffer, data.cast()))
}

const PIECES: usize = 4096;

/// Reserves (PAGE_NOACCESS) every free stretch of `[lo, hi)` except `keep`, into `out`.
fn reserve_free(lo: usize, hi: usize, keep: (usize, usize), out: &mut [(usize, usize); PIECES], n: &mut usize) {
    const GRANULE: usize = 0x1_0000;
    let mut at = lo;
    while at < hi {
        // SAFETY: a plain query of the address space.
        let mut info: vm::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        if unsafe { vm::VirtualQuery(at as *const c_void, &mut info, size_of::<vm::MEMORY_BASIC_INFORMATION>()) } == 0 {
            break;
        }
        let base = info.BaseAddress as usize;
        let end = base + info.RegionSize;
        if info.State == vm::MEM_FREE {
            let s = base.max(lo).next_multiple_of(GRANULE);
            let e = end.min(hi) & !(GRANULE - 1);
            for (ps, pe) in [(s, e.min(keep.0)), (s.max(keep.1), e)] {
                if pe > ps {
                    // SAFETY: reserving free address space at an address of ours, released by the caller.
                    let p = unsafe { vm::VirtualAlloc(ps as *const c_void, pe - ps, vm::MEM_RESERVE, vm::PAGE_NOACCESS) };
                    if !p.is_null() && *n < PIECES {
                        out[*n] = (ps, pe - ps);
                        *n += 1;
                    }
                }
            }
        }
        at = end;
    }
}

fn release_all(held: &[(usize, usize); PIECES], n: usize) {
    for &(p, _) in &held[..n] {
        // SAFETY: a reservation made by `reserve_free`.
        unsafe { vm::VirtualFree(p as *mut c_void, 0, vm::MEM_RELEASE) };
    }
}

fn max_address() -> usize {
    // SAFETY: a plain query.
    let mut info: windows_sys::Win32::System::SystemInformation::SYSTEM_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    unsafe { windows_sys::Win32::System::SystemInformation::GetSystemInfo(&mut info) };
    info.lpMaximumApplicationAddress as usize
}

/// Reserves all free address space in `[lo, hi)` except `keep`, makes and maps a GPU_UPLOAD buffer of `size`, lets go.
fn steer(device: &ID3D12Device, label: &str, lo: usize, hi: usize, keep: (usize, usize), size: u64) {
    let mut held = [(0usize, 0usize); PIECES];
    let mut n = 0usize;
    reserve_free(lo, hi, keep, &mut held, &mut n);
    // Nothing below allocates: the PC's allocator and the driver find their memory outside the reserved space.
    let made = upload_mapped(device, size);
    let landed = made.as_ref().map_or(0, |(_, p)| *p as usize);
    let code = made.as_ref().err().map(|e| e.code().0);
    drop(made);
    release_all(&held, n);
    std::thread::sleep(std::time::Duration::from_millis(200));
    let inside = landed >= keep.0 && landed < keep.1;
    match code {
        None => say!(
            7,
            "{label}: {} MiB GPU_UPLOAD buffer mapped at {}; in the hole [{:#x}, {:#x}): {inside} ({n} reserved pieces)",
            size >> 20,
            address(landed),
            keep.0,
            keep.1
        ),
        Some(c) => say!(7, "{label}: {} MiB GPU_UPLOAD buffer REFUSED {c:#010x} with the address space reserved ({n} reserved pieces)", size >> 20),
    }
}

fn item7() {
    let Some((device, ..)) = nvidia() else { return };
    // Where the mappings land by themselves, one at a time.
    for size in [64u64 << 20, 256 << 20, GIB, 2 * GIB, 3 * GIB, 4 * GIB] {
        match upload_mapped(&device, size) {
            Ok((b, p)) => {
                say!(7, "committed GPU_UPLOAD buffer of {} MiB mapped at {}", size >> 20, address(p as usize));
                drop(b);
            }
            Err(e) => say!(7, "committed GPU_UPLOAD buffer of {} MiB: REFUSED {e}", size >> 20),
        }
        match heap_mapped(&device, size) {
            Ok((h, b, p)) => {
                say!(7, "GPU_UPLOAD heap of {} MiB with a placed buffer mapped at {}", size >> 20, address(p as usize));
                drop((b, h));
            }
            Err(e) => say!(7, "GPU_UPLOAD heap of {} MiB: REFUSED {e}", size >> 20),
        }
    }
    // The same four held at once, to see their layout.
    let mut held = Vec::new();
    for size in [64u64 << 20, 256 << 20, GIB, 2 * GIB] {
        if let Ok((b, p)) = upload_mapped(&device, size) {
            say!(7, "held together: {} MiB at {}", size >> 20, address(p as usize));
            held.push(b);
        }
    }
    drop(held);
    std::thread::sleep(std::time::Duration::from_millis(300));

    // Steering. The first run showed that reserving the free space below 2^40 changes nothing: the mappings sit
    // near 2^41.5 and grow upwards, as if from a cursor the system chose. So every free stretch of the whole user
    // address space is reserved except one hole (the PC's allocator and the driver can only use the hole too), and
    // a new mapping is made: does it land in the hole, or fail?
    let max = max_address() & !0xFFFF;
    let gib = GIB as usize;
    let holes: [(&str, (usize, usize)); 6] = [
        ("all free space below 4 GiB", (0x1_0000, 1usize << 32)),
        ("32 GiB at 2^32", (1usize << 32, (1usize << 32) + 32 * gib)),
        ("32 GiB at 2^36", (1usize << 36, (1usize << 36) + 32 * gib)),
        ("32 GiB at 2^40", (1usize << 40, (1usize << 40) + 32 * gib)),
        ("32 GiB at 2^41 (below the cursor seen)", (1usize << 41, (1usize << 41) + 32 * gib)),
        ("32 GiB at 2^43 (above the cursor seen)", (1usize << 43, (1usize << 43) + 32 * gib)),
    ];
    for (label, keep) in holes {
        for size in [64u64 << 20, GIB] {
            steer(&device, &format!("every free stretch reserved except {label}"), 0x1_0000, max, keep, size);
        }
    }
}

// ---------------------------------------------------------------------------
// Item 8: CPU write and read speed.

fn mix20(k: usize) -> usize {
    let m = (1usize << 20) - 1;
    let mut x = k & m;
    x = x.wrapping_mul(0x9E37_79B1) & m;
    x ^= x >> 9;
    x = x.wrapping_mul(0x85EB_CA6B) & m;
    x ^ (x >> 11)
}

fn gbs(bytes: usize, t: Instant) -> f64 {
    bytes as f64 / 1e9 / t.elapsed().as_secs_f64()
}

fn speeds(label: &str, dst: *mut u8, src: *const u8, scratch: *mut u8) {
    const WRITE: usize = 64 << 20;
    const READ: usize = 16 << 20;
    let mut best = 0f64;
    for _ in 0..3 {
        let t = Instant::now();
        // SAFETY: `dst` and `src` hold 64 MiB each and do not overlap.
        unsafe { std::ptr::copy_nonoverlapping(src, dst, WRITE) };
        best = best.max(gbs(WRITE, t));
    }
    say!(8, "[{label}] sequential 64 MiB memcpy write: {best:.2} GB/s (best of 3)");
    let blocks = WRITE / 64;
    let mut best = 0f64;
    for _ in 0..2 {
        let t = Instant::now();
        for i in 0..blocks {
            let b = mix20(i) % blocks;
            // SAFETY: block `b` lies inside both 64 MiB buffers.
            unsafe { std::ptr::copy_nonoverlapping(src.add(b * 64), dst.add(b * 64), 64) };
        }
        best = best.max(gbs(WRITE, t));
    }
    say!(8, "[{label}] 64 MiB as scattered 64-byte writes (one block each, shuffled order): {best:.3} GB/s (best of 2)");
    let t = Instant::now();
    let mut sum = 0u64;
    for i in 0..READ / 8 {
        // SAFETY: inside the first 16 MiB of `dst`.
        sum = sum.wrapping_add(unsafe { dst.cast::<u64>().add(i).read_volatile() });
    }
    std::hint::black_box(sum);
    say!(8, "[{label}] sequential 16 MiB read, 8-byte loads: {:.3} GB/s", gbs(READ, t));
    let t = Instant::now();
    // SAFETY: `dst` holds 16 MiB to read and `scratch` 16 MiB of ordinary memory to write.
    unsafe { std::ptr::copy_nonoverlapping(dst, scratch, READ) };
    say!(8, "[{label}] sequential 16 MiB read as a memcpy into ordinary memory: {:.3} GB/s", gbs(READ, t));
}

fn item8() {
    let Some((device, ..)) = nvidia() else { return };
    const SIZE: usize = 64 << 20;
    let src = vec![0x5Au8; SIZE];
    let mut scratch = vec![0u8; 16 << 20];
    // SAFETY: an allocation of our own, touched once so the pages are there, released below.
    let plain = unsafe { vm::VirtualAlloc(std::ptr::null(), SIZE, vm::MEM_RESERVE | vm::MEM_COMMIT, vm::PAGE_READWRITE) }.cast::<u8>();
    if plain.is_null() {
        say!(8, "no ordinary memory to compare with");
    } else {
        // SAFETY: the allocation just made.
        unsafe { std::ptr::write_bytes(plain, 1, SIZE) };
        speeds("ordinary memory", plain, src.as_ptr(), scratch.as_mut_ptr());
        // SAFETY: released once.
        unsafe { vm::VirtualFree(plain.cast(), 0, vm::MEM_RELEASE) };
    }
    match upload_mapped(&device, SIZE as u64) {
        Ok((b, p)) => {
            speeds("GPU_UPLOAD mapping", p, src.as_ptr(), scratch.as_mut_ptr());
            drop(b);
        }
        Err(e) => say!(8, "GPU_UPLOAD buffer of 64 MiB: REFUSED {e}"),
    }
}

// ---------------------------------------------------------------------------

// Item 9: CPU reads from a mapped GPU_UPLOAD buffer.

/// Streaming loads (MOVNTDQA), four 16-byte loads a 64-byte line, over `bytes` from `p`; a fold of what was read.
#[target_feature(enable = "sse4.1")]
unsafe fn stream_read(p: *const u8, bytes: usize) -> u64 {
    use std::arch::x86_64::*;
    // SAFETY: the caller's mapped memory of `bytes` bytes, 64-byte aligned.
    unsafe {
        let mut acc = _mm_setzero_si128();
        let mut o = 0;
        while o < bytes {
            let q = p.add(o).cast::<__m128i>();
            let a = _mm_stream_load_si128(q);
            let b = _mm_stream_load_si128(q.add(1));
            let c = _mm_stream_load_si128(q.add(2));
            let d = _mm_stream_load_si128(q.add(3));
            acc = _mm_xor_si128(acc, _mm_xor_si128(_mm_xor_si128(a, b), _mm_xor_si128(c, d)));
            o += 64;
        }
        (_mm_cvtsi128_si64(acc) as u64) ^ (_mm_extract_epi64::<1>(acc) as u64)
    }
}

/// Ordinary 32-byte loads (VMOVDQU ymm), two a 64-byte line.
#[target_feature(enable = "avx2")]
unsafe fn avx_read(p: *const u8, bytes: usize) -> u64 {
    use std::arch::x86_64::*;
    // SAFETY: the caller's mapped memory of `bytes` bytes.
    unsafe {
        let mut acc = _mm256_setzero_si256();
        let mut o = 0;
        while o < bytes {
            let q = p.add(o).cast::<__m256i>();
            acc = _mm256_xor_si256(acc, _mm256_xor_si256(_mm256_loadu_si256(q), _mm256_loadu_si256(q.add(1))));
            o += 64;
        }
        let mut out = [0u64; 4];
        _mm256_storeu_si256(out.as_mut_ptr().cast(), acc);
        out[0] ^ out[1] ^ out[2] ^ out[3]
    }
}

/// Median ns of one isolated 4-byte read at a random 64-byte line of `p` (`bytes` long), 1,000 reads, timed with the
/// time-stamp counter (calibrated against the wall clock), less the cost of the timing itself.
fn read_latency_ns(p: *const u8, bytes: usize) -> (f64, f64) {
    use std::arch::x86_64::{_mm_lfence, _rdtsc};
    // SAFETY: plain counter reads.
    let ticks = || unsafe {
        _mm_lfence();
        let t = _rdtsc();
        _mm_lfence();
        t
    };
    let (w0, c0) = (Instant::now(), ticks());
    while w0.elapsed().as_millis() < 50 {}
    let ghz = (ticks() - c0) as f64 / w0.elapsed().as_nanos() as f64;
    let mut overhead: Vec<f64> = (0..1000)
        .map(|_| {
            let t = ticks();
            (ticks() - t) as f64 / ghz
        })
        .collect();
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let lines = bytes / 64;
    let mut times: Vec<f64> = (0..1000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let at = (x as usize % lines) * 64;
            let t = ticks();
            // SAFETY: inside the caller's memory.
            std::hint::black_box(unsafe { p.add(at).cast::<u32>().read_volatile() });
            (ticks() - t) as f64 / ghz
        })
        .collect();
    (median(&mut times), median(&mut overhead))
}

fn item9() {
    const READ: usize = 16 << 20;
    let Some((device, ..)) = nvidia() else { return };
    let (buffer, p) = match upload_mapped(&device, 64 << 20) {
        Ok(x) => x,
        Err(e) => {
            say!(9, "GPU_UPLOAD buffer of 64 MiB: REFUSED {e}");
            return;
        }
    };
    // Something to read: the CPU writes the whole buffer first.
    // SAFETY: the buffer's 64 MiB of mapped memory.
    unsafe { std::ptr::write_bytes(p, 0x5A, 64 << 20) };
    let best = |f: &dyn Fn() -> f64| (0..3).map(|_| f()).fold(f64::MAX, f64::min);
    let gbs = |secs: f64| READ as f64 / 1e9 / secs;
    let base = p as usize;
    let timed = |threads: usize, run: fn(*const u8, usize) -> u64| {
        let t = Instant::now();
        let per = READ / threads;
        std::thread::scope(|s| {
            for i in 0..threads {
                s.spawn(move || std::hint::black_box(run((base + i * per) as *const u8, per)));
            }
        });
        t.elapsed().as_secs_f64()
    };
    let stream: fn(*const u8, usize) -> u64 = |p, n| {
        // SAFETY: SSE4.1 is checked by the caller; the memory is the mapped buffer.
        unsafe { stream_read(p, n) }
    };
    let avx: fn(*const u8, usize) -> u64 = |p, n| {
        // SAFETY: AVX2 is checked by the caller; the memory is the mapped buffer.
        unsafe { avx_read(p, n) }
    };
    if is_x86_feature_detected!("sse4.1") {
        say!(9, "[GPU_UPLOAD mapping] 16 MiB read with MOVNTDQA streaming loads (4 a 64-byte line), 1 thread: {:.3} GB/s (best of 3)", gbs(best(&|| timed(1, stream))));
        say!(9, "[GPU_UPLOAD mapping] 16 MiB read with MOVNTDQA streaming loads, 4 threads of 4 MiB: {:.3} GB/s (best of 3)", gbs(best(&|| timed(4, stream))));
    }
    if is_x86_feature_detected!("avx2") {
        say!(9, "[GPU_UPLOAD mapping] 16 MiB read with 32-byte AVX2 loads, 1 thread: {:.3} GB/s (best of 3)", gbs(best(&|| timed(1, avx))));
    }
    let (lat, overhead) = read_latency_ns(p, 64 << 20);
    say!(9, "[GPU_UPLOAD mapping] one isolated 4-byte read at a random line: median {lat:.0} ns (timing overhead {overhead:.0} ns, 1,000 reads)");
    // The card copies the 16 MiB into a READBACK buffer; the CPU then reads that.
    let copied = (|| -> windows::core::Result<()> {
        let mut gpu = Gpu::new(&device)?;
        let back = committed(&device, D3D12_HEAP_TYPE_READBACK, READ as u64, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let mut times = Vec::new();
        for _ in 0..6 {
            let t = Instant::now();
            gpu.run(|l| {
                // SAFETY: two live buffers, the range inside both.
                unsafe {
                    l.ResourceBarrier(&[transition(&buffer, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    l.CopyBufferRegion(&back, 0, &buffer, 0, READ as u64);
                    l.ResourceBarrier(&[transition(&buffer, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
                }
            })?;
            times.push(t.elapsed().as_secs_f64());
        }
        times.remove(0);
        let copy = median(&mut times);
        say!(9, "the card copying 16 MiB of the GPU_UPLOAD buffer into a READBACK buffer (record, run, fence wait): median {:.2} ms, {:.2} GB/s (median of 5)", copy * 1e3, gbs(copy));
        let mut data = std::ptr::null_mut();
        // SAFETY: a mapping of the readback buffer, which holds 16 MiB the copy wrote.
        unsafe { back.Map(0, None, Some(&mut data))? };
        let mut reads = Vec::new();
        for _ in 0..3 {
            let t = Instant::now();
            let mut sum = 0u64;
            for i in 0..READ / 8 {
                // SAFETY: inside the readback mapping.
                sum = sum.wrapping_add(unsafe { data.cast::<u64>().add(i).read_volatile() });
            }
            std::hint::black_box(sum);
            reads.push(t.elapsed().as_secs_f64());
        }
        say!(9, "the CPU reading that READBACK buffer with 8-byte loads: {:.2} GB/s (best of 3)", gbs(reads.iter().copied().fold(f64::MAX, f64::min)));
        // SAFETY: as above.
        unsafe { back.Unmap(0, None) };
        Ok(())
    })();
    if let Err(e) = copied {
        say!(9, "the card's copy to a READBACK buffer: FAILED {e}");
    }
    // Reference: ordinary memory, a random read of a 256 MiB buffer (mostly out of the caches).
    // SAFETY: an allocation of our own, touched once, released below.
    let plain = unsafe { vm::VirtualAlloc(std::ptr::null(), 256 << 20, vm::MEM_RESERVE | vm::MEM_COMMIT, vm::PAGE_READWRITE) }.cast::<u8>();
    if !plain.is_null() {
        // SAFETY: the allocation just made.
        unsafe { std::ptr::write_bytes(plain, 1, 256 << 20) };
        let (lat, overhead) = read_latency_ns(plain, 256 << 20);
        say!(9, "[ordinary memory, 256 MiB] one isolated 4-byte read at a random line: median {lat:.0} ns (timing overhead {overhead:.0} ns)");
        // SAFETY: released once.
        unsafe { vm::VirtualFree(plain.cast(), 0, vm::MEM_RELEASE) };
    }
    drop(buffer);
}

// ---------------------------------------------------------------------------
// Item 10: one GPU_UPLOAD heap at two CPU addresses.

/// Two placed buffers on one 64 MiB GPU_UPLOAD heap, both mapped; a write through one read through the other.
fn item10() {
    use std::arch::x86_64::_mm_sfence;
    let Some((device, ..)) = nvidia() else { return };
    const MIB64: u64 = 64 << 20;
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: MIB64,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
        say!(10, "GPU_UPLOAD heap of 64 MiB: REFUSED {e}");
        return;
    }
    let Some(heap) = heap else { return };
    let map = |b: &ID3D12Resource| -> windows::core::Result<*mut u8> {
        let mut data = std::ptr::null_mut();
        // SAFETY: a live buffer in a CPU-visible heap.
        unsafe { b.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }), Some(&mut data))? };
        Ok(data.cast())
    };
    // Aliased: both over heap bytes 0 .. 64 MiB.
    let aliased = (|| -> windows::core::Result<()> {
        let a = placed(&device, &heap, 0, MIB64, D3D12_RESOURCE_FLAG_NONE)?;
        let b = placed(&device, &heap, 0, MIB64, D3D12_RESOURCE_FLAG_NONE)?;
        let (pa, pb) = (map(&a)?, map(&b)?);
        say!(10, "two placed buffers over the same 64 MiB of one heap (same heap offset): CPU pointers {:#x} and {:#x}, they differ: {}", pa as usize, pb as usize, pa != pb);
        for (label, off) in [("at byte 0", 0usize), ("at byte 4096", 4096), ("at byte 32 MiB", 32 << 20), ("in the last page", (64 << 20) - 4096)] {
            // SAFETY: inside both mappings (64 MiB each).
            let seen = unsafe {
                pa.add(off).cast::<u32>().write_volatile(0xA11A_0000 | off as u32 & 0xFFFF);
                _mm_sfence();
                pb.add(off).cast::<u32>().read_volatile()
            };
            say!(10, "  a write through the first pointer {label}, read through the second after an sfence: {seen:#x} (written {:#x}), match: {}", 0xA11A_0000 | off as u32 & 0xFFFF, seen == (0xA11A_0000 | off as u32 & 0xFFFF));
        }
        // The other way round, and a write that the CPU reads back through the same pointer.
        // SAFETY: inside both mappings.
        let seen = unsafe {
            pb.add(8192).cast::<u32>().write_volatile(0xB22B_0001);
            _mm_sfence();
            pa.add(8192).cast::<u32>().read_volatile()
        };
        say!(10, "  a write through the second pointer, read through the first: {seen:#x}, match: {}", seen == 0xB22B_0001);
        Ok(())
    })();
    if let Err(e) = aliased {
        say!(10, "aliased placed buffers: FAILED {e}");
    }
    // Control: two buffers on different parts of the heap.
    let control = (|| -> windows::core::Result<()> {
        let a = placed(&device, &heap, 0, MIB64 / 2, D3D12_RESOURCE_FLAG_NONE)?;
        let b = placed(&device, &heap, MIB64 / 2, MIB64 / 2, D3D12_RESOURCE_FLAG_NONE)?;
        let (pa, pb) = (map(&a)?, map(&b)?);
        say!(
            10,
            "control: two placed buffers on different offsets (0 and 32 MiB): CPU pointers {:#x} and {:#x}, difference {:#x} (heap offset difference {:#x})",
            pa as usize,
            pb as usize,
            (pb as usize).wrapping_sub(pa as usize),
            MIB64 / 2
        );
        // SAFETY: inside both mappings (32 MiB each).
        let seen = unsafe {
            pb.cast::<u32>().write_volatile(0);
            pa.cast::<u32>().write_volatile(0xC33C_0001);
            _mm_sfence();
            pb.cast::<u32>().read_volatile()
        };
        say!(10, "  a write at the start of the first buffer, read at the start of the second: {seen:#x} (written 0xc33c0001): they are different memory: {}", seen != 0xC33C_0001);
        Ok(())
    })();
    if let Err(e) = control {
        say!(10, "control placed buffers: FAILED {e}");
    }
}

// ---------------------------------------------------------------------------
// The driver. A device that is removed (an invalid view, a refused tile mapping) leaves the driver unusable for the
// rest of the process, so every case runs in a process of its own: this test exe again, `memprobe_case`, told the
// case in `MEMPROBE_CASE`.

/// Runs the case `spec` in a child process and prints the lines it made.
fn spawn_case(spec: &str) {
    let Ok(exe) = std::env::current_exe() else {
        println!("[probe] no path of this test exe, so no child process for {spec}");
        return;
    };
    let out = std::process::Command::new(exe)
        .args(["memprobe_rebar::memprobe_case", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
        .env("MEMPROBE_CASE", spec)
        .output();
    match out {
        Ok(o) => {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                if line.starts_with("[item") || line.starts_with("[probe") || line.starts_with("[debug") {
                    println!("{line}");
                }
            }
            if !o.status.success() {
                println!("[probe] case {spec}: the process ended with {:?}", o.status.code());
                for line in String::from_utf8_lossy(&o.stderr).lines().take(6) {
                    println!("[probe]   {line}");
                }
            }
        }
        Err(e) => println!("[probe] case {spec}: not started: {e}"),
    }
}

fn kind_of(name: &str) -> Option<Kind> {
    match name {
        "default" => Some(Kind::Default),
        "gpuupload" => Some(Kind::GpuUpload),
        "address" => Some(Kind::Address),
        "section" => Some(Kind::Section),
        _ => None,
    }
}

/// The work of one child process.
fn run_case(spec: &str) {
    if debug_on() {
        let mut debug: Option<ID3D12Debug> = None;
        // SAFETY: plain debug-interface query; the layer is enabled before any device is made.
        unsafe {
            if D3D12GetDebugInterface(&mut debug).is_ok() {
                if let Some(d) = &debug {
                    d.EnableDebugLayer();
                }
            }
        }
    }
    let parts: Vec<&str> = spec.split(':').collect();
    let number = |i: usize| parts.get(i).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let run = || match parts[0] {
        "1" => item1(),
        "2" => item2(),
        "2r" => {
            if let Some((label, size)) = risky_sizes().get(number(1) as usize) {
                try_size(label, *size, true);
            }
        }
        "3v" => view_case(number(1) as u32, number(2), number(3) == 1),
        "3o" => read_offset_case(number(1)),
        "3t" => tile_threshold_case(number(1) as u32),
        "3x" => read_across_case(),
        "3w" => windows_case(),
        "9" => item9(),
        "10" => item10(),
        "3b" => read_big_case(number(1) as u32, number(2) == 1),
        "k" => {
            if let Some(kind) = parts.get(1).and_then(|k| kind_of(k)) {
                kind_stage(kind);
            }
        }
        "p" => {
            if let Some(kind) = parts.get(1).and_then(|k| kind_of(k)) {
                placed_case(kind);
            }
        }
        "7" => item7(),
        "8" => item8(),
        other => println!("[probe] unknown case {other}"),
    };
    if std::panic::catch_unwind(AssertUnwindSafe(run)).is_err() {
        println!("[probe] case {spec}: panicked");
    }
}

#[test]
#[ignore = "run by memprobe_rebar in a process of its own"]
fn memprobe_case() {
    if let Ok(spec) = std::env::var("MEMPROBE_CASE") {
        // (libtest has not ended its "test ... " line.)
        println!();
        run_case(&spec);
    }
}

#[test]
#[ignore = "probe of this PC's card and driver; see the module notes"]
fn memprobe_rebar() {
    if std::env::var("MEMPROBE_CASE").is_ok() {
        return;
    }
    let stage = |name: &str| println!("---- {name}");
    if only(1) {
        stage("item 1: features");
        spawn_case("1");
    }
    if only(2) {
        stage("item 2: reserved buffer sizes");
        spawn_case("2");
        if std::env::var("MEMPROBE_OVERSIZE").is_ok_and(|v| v == "1") {
            for i in 0..risky_sizes().len() {
                spawn_case(&format!("2r:{i}"));
            }
        } else {
            say!(2, "sizes that end past 2^40 are left to a run with MEMPROBE_OVERSIZE=1 (they remove the device)");
        }
    }
    if only(3) {
        stage("item 3: raw views over the huge buffer");
        item3();
    }
    // MEMPROBE_KINDS=default,gpuupload,address,section (all by default).
    let kinds = std::env::var("MEMPROBE_KINDS").unwrap_or_else(|_| "default,gpuupload,address,section".to_owned());
    let kind_on = |k: &str| kinds.split(',').any(|s| s.trim() == k);
    let backed = only(4) || only(5) || only(6);
    for key in ["default", "gpuupload"] {
        if backed && kind_on(key) {
            stage(&format!("items 4, 5, 6 on a {}", kind_of(key).map_or("", Kind::name)));
            spawn_case(&format!("k:{key}"));
        }
    }
    if only(7) {
        stage("item 7: where GPU_UPLOAD mappings land");
        spawn_case("7");
    }
    if only(8) {
        stage("item 8: CPU speeds");
        spawn_case("8");
    }
    if only(9) {
        stage("item 9: CPU reads from a mapped GPU_UPLOAD buffer");
        spawn_case("9");
    }
    if only(10) {
        stage("item 10: one GPU_UPLOAD heap at two CPU addresses");
        spawn_case("10");
    }
    for key in ["address", "section"] {
        if backed && kind_on(key) {
            stage(&format!("items 4, 5, 6 on a {}", kind_of(key).map_or("", Kind::name)));
            spawn_case(&format!("k:{key}"));
            spawn_case(&format!("p:{key}"));
        }
    }
}
