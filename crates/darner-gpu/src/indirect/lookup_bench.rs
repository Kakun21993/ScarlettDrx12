//! What a shader's memory access by console address costs on the card under
//! the lookup the translated shaders use today (`darner-shader`
//! `Lower::memory`: a directory of 64 KiB pages in a root SRV, a
//! `createHandleFromHeap` of the page's copy, a fault note for a page with no
//! copy), against the lookups the planned memory overhaul would use: windows
//! (reserved buffers of 4 GiB, one raw UAV each, picked by `address >> 31`),
//! a 16-byte console buffer record read first and decoded in the shader, the
//! host's own buffer view in a descriptor table (the floor) and a root SRV.
//! The shaders are HLSL (DXC, SM 6.6) written to do what the translator's
//! DXIL does, step for step; only the card's work is measured, so the data
//! sits in ordinary committed buffers and the same words are read by every
//! case (the checksum of each run is compared across the cases).
//!
//! Four workloads: a dependent pointer chase (latency), a million lanes with
//! 64 independent loads each (throughput), the same with one address a wave
//! (the console's scalar loads become per-lane loads in our translation) and
//! the same with the directory's and the records' entries spread so their
//! loads miss more. Ignored by default; run it with
//! `cargo test --release --locked --offline -p darner-gpu --lib lookup_bench -- --ignored --nocapture --test-threads=1`.
//! It needs no title files and no game: do not run it while the game runs
//! (the card's clocks and caches would be shared). Set `DARNER_DXC` to the
//! folder holding `dxcompiler.dll` and `dxil.dll` if the compiler is not found.

use super::*;
use std::mem::ManuallyDrop;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_TYPELESS, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

/// The data every case reads: 256 MiB, of 4,096 pages of 64 KiB.
const DATA: u64 = 256 << 20;
const PAGES: u32 = 4096;
/// Today's host copies of title memory: 16 of 16 MiB (256 pages each).
const COPIES: u32 = 16;
const COPY: u64 = 16 << 20;
/// Lanes, loads a lane and the group size of the throughput workloads.
const LANES: u32 = 1 << 20;
const LOADS: u32 = 64;
/// The chase: lanes (one group), steps, and the region its offsets stay in (64 MiB).
const CHASE_LANES: u32 = 32;
const STEPS: u32 = 4096;
const RUNS: usize = 7;
const CHASE_RUNS: usize = 21;
/// The directory: `MEMORY_PAGES` entries of two dwords; the fault notes: `MEMORY_FAULTS` dwords.
const DIR_BYTES: u64 = (darner_shader::emit::MEMORY_PAGES as u64) * 8;
const FAULT_BYTES: u64 = (darner_shader::emit::MEMORY_FAULTS as u64) * 4;
/// Where the pages sit in the address space: densely at 6 GiB (the first window
/// that holds them is 3), or one in every 512 pages from 64 KiB on (a page
/// every 32 MiB, so each directory entry is on a 4 KiB page of its own).
const DENSE_BASE: u64 = 6 << 30;
const SPARSE_BASE: u64 = 0x1_0000;
const SPARSE_STEP: u64 = 32 << 20;
/// The game's descriptor heap as records of 16 bytes: the dense records first
/// (index = page), the spread ones from `REC_SPARSE_BASE` a record every 4 KiB.
const REC_SPARSE_BASE: u32 = 4096;
const REC_SPARSE_STEP: u32 = 256;
const REC_COUNT: u32 = REC_SPARSE_BASE + REC_SPARSE_STEP * (PAGES - 1) + 1;
/// Heap slots: the table's view, the windows' views, the copies' views (the
/// null view first, as `USER_MEMORY_BASE`).
const TABLE_SLOT: u32 = 0;
const WIN_BASE: u32 = 8;
const HEAP_BASE: u32 = 16;

const COMMON: &str = r#"
#define RS "RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED), RootConstants(num32BitConstants=8, b0), SRV(t0), UAV(u0), SRV(t1), SRV(t2), UAV(u1), DescriptorTable(SRV(t3))"
cbuffer K : register(b0) { uint base_lo; uint base_hi; uint heap_base; uint rec_base; uint rec_step; uint win_base; uint seed; uint spare; };
ByteAddressBuffer dir : register(t0);
RWByteAddressBuffer faults : register(u0);
ByteAddressBuffer recs : register(t1);
ByteAddressBuffer rootsrv : register(t2);
RWByteAddressBuffer outb : register(u1);
ByteAddressBuffer tab : register(t3);
uint mix(uint x) { x ^= x >> 16; x *= 0x7feb352du; x ^= x >> 15; x *= 0x846ca68bu; x ^= x >> 16; return x; }
uint64_t base() { return ((uint64_t)base_hi << 32) | (uint64_t)base_lo; }
"#;

/// Case A, as `memory_page`, `memory_entry` and `memory_view` emit it.
const A_FUNCS: &str = r#"
uint load_a(uint lo, uint hi) {
    uint page = min((lo >> 16) | ((hi & 0xFFu) << 16), 2097151u);
    uint2 e = dir.Load2(page << 3);
    uint copy = e.x & 0x7FFFFFFFu;
    if (copy == 0u) { faults.Store(((page % 4095u) + 1u) << 2, page); }
    RWByteAddressBuffer h = ResourceDescriptorHeap[NonUniformResourceIndex(heap_base + copy)];
    return h.Load(e.y + (lo & 0xFFFFu));
}
"#;

/// Case A with the directory looked at once a wave (the address broadcast, the
/// first lane's look, the copy and start broadcast).
const AU_FUNCS: &str = r#"
uint load_au(uint lo, uint hi) {
    lo = WaveReadLaneFirst(lo);
    hi = WaveReadLaneFirst(hi);
    uint page = min((lo >> 16) | ((hi & 0xFFu) << 16), 2097151u);
    uint copy = 0u;
    uint start = 0u;
    if (WaveIsFirstLane()) {
        uint2 e = dir.Load2(page << 3);
        copy = e.x & 0x7FFFFFFFu;
        start = e.y;
        if (copy == 0u) { faults.Store(((page % 4095u) + 1u) << 2, page); }
    }
    copy = WaveReadLaneFirst(copy);
    start = WaveReadLaneFirst(start);
    RWByteAddressBuffer h = ResourceDescriptorHeap[heap_base + copy];
    return h.Load(start + (lo & 0xFFFFu));
}
"#;

/// Case B: a window of 4 GiB every 2 GiB.
const B_FUNCS: &str = r#"
uint load_b(uint64_t a) {
    uint w = (uint)(a >> 31);
    uint byte = (uint)(a - ((uint64_t)w << 31));
    RWByteAddressBuffer h = ResourceDescriptorHeap[NonUniformResourceIndex(win_base + w)];
    return h.Load(byte);
}
"#;

/// Case C: a console buffer record (RDNA2 V#: the base in the low 48 bits of
/// the first 8 bytes, the stride in bits 48..61, `num_records` in dword 2).
const C_FUNCS: &str = r#"
uint load_c(uint ri, uint inp) {
    uint4 r = recs.Load4(ri << 4);
    uint64_t b = (uint64_t)r.x | ((uint64_t)(r.y & 0xFFFFu) << 32);
    uint stride = (r.y >> 16) & 0x3FFFu;
    uint64_t size = (uint64_t)r.z * (uint64_t)(stride == 0u ? 1u : stride);
    uint v = 0u;
    if ((uint64_t)inp < size) { v = load_b(b + (uint64_t)inp); }
    return v;
}
"#;

/// Case C with the record read once a wave.
const CU_FUNCS: &str = r#"
uint load_cu(uint ri, uint inp) {
    ri = WaveReadLaneFirst(ri);
    uint3 r = uint3(0u, 0u, 0u);
    if (WaveIsFirstLane()) { uint4 q = recs.Load4(ri << 4); r = q.xyz; }
    r.x = WaveReadLaneFirst(r.x);
    r.y = WaveReadLaneFirst(r.y);
    r.z = WaveReadLaneFirst(r.z);
    uint64_t b = (uint64_t)r.x | ((uint64_t)(r.y & 0xFFFFu) << 32);
    uint stride = (r.y >> 16) & 0x3FFFu;
    uint64_t size = (uint64_t)r.z * (uint64_t)(stride == 0u ? 1u : stride);
    uint v = 0u;
    if ((uint64_t)inp < size) {
        uint64_t a = b + (uint64_t)inp;
        uint w = WaveReadLaneFirst((uint)(a >> 31));
        uint byte = (uint)(a - ((uint64_t)w << 31));
        RWByteAddressBuffer h = ResourceDescriptorHeap[win_base + w];
        v = h.Load(byte);
    }
    return v;
}
"#;

const FILL: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), UAV(u0)"
cbuffer K : register(b0) { uint first_word; uint words; };
RWByteAddressBuffer dst : register(u0);
uint mix(uint x) { x ^= x >> 16; x *= 0x7feb352du; x ^= x >> 15; x *= 0x846ca68bu; x ^= x >> 16; return x; }
[RootSignature(RS)] [numthreads(256, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= words) return;
    uint i = first_word + id.x;
    // The first 16M words (64 MiB) hold a full-period walk: word i names the
    // byte offset of the word after it, so a chase never loops.
    uint v = (i < (1u << 24)) ? (((i * 1664525u + 1013904223u) & 0xFFFFFFu) << 2) : mix(i);
    dst.Store(id.x << 2, v);
}
"#;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    A,
    ASparse,
    AU,
    B,
    C,
    CU,
    D,
    E,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Work {
    Chase,
    Throughput,
    Uniform,
}

/// The HLSL of one kernel.
fn source(kind: Kind, work: Work) -> String {
    let mut s = String::from(COMMON);
    let (funcs, ld) = match kind {
        Kind::A | Kind::ASparse | Kind::AU => {
            let pstep = if kind == Kind::ASparse { SPARSE_STEP } else { 1 << 16 };
            let call = if kind == Kind::AU { "load_au" } else { "load_a" };
            (
                if kind == Kind::AU { AU_FUNCS.to_owned() } else { A_FUNCS.to_owned() },
                format!(
                    "uint64_t a = base() + (uint64_t)(off >> 16) * (uint64_t){pstep}u + (uint64_t)(off & 0xFFFFu); \
                     return {call}((uint)a, (uint)(a >> 32));"
                ),
            )
        }
        Kind::B => (B_FUNCS.to_owned(), "return load_b(base() + (uint64_t)off);".to_owned()),
        Kind::C => (
            format!("{B_FUNCS}{C_FUNCS}"),
            "return load_c(rec_base + (off >> 16) * rec_step, off & 0xFFFFu);".to_owned(),
        ),
        Kind::CU => (
            CU_FUNCS.to_owned(),
            "return load_cu(rec_base + (off >> 16) * rec_step, off & 0xFFFFu);".to_owned(),
        ),
        Kind::D => (String::new(), "return tab.Load(off);".to_owned()),
        Kind::E => (String::new(), "return rootsrv.Load(off);".to_owned()),
    };
    s += &funcs;
    s += &format!("uint ld(uint off) {{ {ld} }}\n");
    s += &match work {
        Work::Chase => format!(
            "[RootSignature(RS)] [numthreads({CHASE_LANES}, 1, 1)]\n\
             void main(uint t : SV_GroupIndex) {{\n\
             uint p = (mix(seed + t * 0x9E3779B1u) & 0xFFFFFFu) << 2;\n\
             [loop] for (uint i = 0; i < {STEPS}u; i++) {{ p = ld(p); }}\n\
             outb.Store(t << 2, p);\n}}\n"
        ),
        Work::Throughput | Work::Uniform => format!(
            "[RootSignature(RS)] [numthreads(64, 1, 1)]\n\
             void main(uint3 id : SV_DispatchThreadID) {{\n\
             uint s = mix((id.x >> {}) ^ seed);\n\
             uint acc = 0u;\n\
             [loop] for (uint i = 0; i < {LOADS}u; i++) {{\n\
             s = s * 1664525u + 1013904223u;\n\
             acc += ld((s >> 4) & 0x0FFFFFFCu);\n}}\n\
             outb.Store(id.x << 2, acc);\n}}\n",
            if work == Work::Uniform { 5 } else { 0 }
        ),
    };
    s
}

fn dxc(text: &str) -> Vec<u8> {
    crate::hlsl::dxc_compile_for("lookup_bench", text, "main", "cs_6_6").expect("DXC compile")
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn desc(bytes: u64, uav: bool) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: if uav { D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS } else { D3D12_RESOURCE_FLAG_NONE },
        ..Default::default()
    }
}

/// A committed buffer of `bytes` in a heap of `kind`.
fn make(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, bytes: u64, uav: bool, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let mut out: Option<ID3D12Resource> = None;
    // SAFETY: plain resource creation with a valid description.
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &desc(bytes, uav),
                state,
                None,
                &mut out,
            )
            .expect("buffer");
    }
    out.unwrap()
}

fn pso_for(device: &ID3D12Device, root: &ID3D12RootSignature, code: &[u8]) -> ID3D12PipelineState {
    // SAFETY: the bytecode outlives the call; the root signature is live.
    unsafe {
        device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            })
            .expect("pipeline")
    }
}

fn uav_barrier() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: ManuallyDrop::new(None) }),
        },
    }
}

/// What a dispatch binds (root parameters 1 to 6).
struct Binds {
    dir: u64,
    faults: u64,
    recs: u64,
    data: u64,
    out: u64,
    table: D3D12_GPU_DESCRIPTOR_HANDLE,
}

struct Bed {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    event: HANDLE,
    done: u64,
    frequency: f64,
    stamps: ID3D12QueryHeap,
    stamp_back: ID3D12Resource,
    out: ID3D12Resource,
    out_back: ID3D12Resource,
    heap: ID3D12DescriptorHeap,
    root: ID3D12RootSignature,
    fill_root: ID3D12RootSignature,
    fill: ID3D12PipelineState,
}

impl Bed {
    fn wait(&mut self) {
        self.done += 1;
        // SAFETY: our own queue, fence and event.
        unsafe {
            self.queue.Signal(&self.fence, self.done).unwrap();
            self.fence.SetEventOnCompletion(self.done, self.event).unwrap();
            assert_eq!(WaitForSingleObject(self.event, 120_000).0, 0, "the card did not finish in two minutes");
            self.device.GetDeviceRemovedReason().expect("device removed");
        }
    }

    /// Records with `record`, runs it and waits.
    fn exec(&mut self, record: impl FnOnce(&ID3D12GraphicsCommandList)) {
        // SAFETY: our own list and queue, one run at a time.
        unsafe {
            self.allocator.Reset().unwrap();
            self.list.Reset(&self.allocator, None).unwrap();
            record(&self.list);
            self.list.Close().unwrap();
            self.queue.ExecuteCommandLists(&[Some(self.list.cast::<ID3D12CommandList>().unwrap())]);
        }
        self.wait();
    }

    /// `words` words of `buf` from its start, word `i` being logical word `first_word + i` (see `FILL`).
    fn fill(&mut self, buf: &ID3D12Resource, first_word: u64, words: u64) {
        const CHUNK: u64 = 8 << 20;
        let (root, pso) = (self.fill_root.clone(), self.fill.clone());
        // SAFETY: a live buffer.
        let va = unsafe { buf.GetGPUVirtualAddress() };
        self.exec(|l| {
            // SAFETY: recording on our open list; every chunk is inside the buffer.
            unsafe {
                l.SetComputeRootSignature(&root);
                l.SetPipelineState(&pso);
                let mut at = 0;
                while at < words {
                    let n = CHUNK.min(words - at);
                    let consts = [(first_word + at) as u32, n as u32];
                    l.SetComputeRoot32BitConstants(0, 2, consts.as_ptr().cast(), 0);
                    l.SetComputeRootUnorderedAccessView(1, va + at * 4);
                    l.Dispatch(n.div_ceil(256) as u32, 1, 1);
                    at += n;
                }
            }
        });
    }

    /// `bytes` of `data` copied into the default-heap buffer `dst` from its start.
    fn copy_up(&mut self, dst: &ID3D12Resource, data: &[u8]) {
        let up = make(&self.device, D3D12_HEAP_TYPE_UPLOAD, data.len() as u64, false, D3D12_RESOURCE_STATE_GENERIC_READ);
        // SAFETY: the mapping holds the buffer's bytes until unmapped.
        unsafe {
            let mut mapped = std::ptr::null_mut();
            up.Map(0, None, Some(&mut mapped)).unwrap();
            std::ptr::copy_nonoverlapping(data.as_ptr(), mapped.cast::<u8>(), data.len());
            up.Unmap(0, None);
        }
        let len = data.len() as u64;
        self.exec(|l| {
            // SAFETY: two live buffers, the range inside both.
            unsafe { l.CopyBufferRegion(dst, 0, &up, 0, len) };
        });
    }

    /// One dispatch of `pso`, run once untimed and once between two timestamps:
    /// the card's ns of the second, and a checksum of the first `sum_words` words it stored.
    fn run(&mut self, pso: &ID3D12PipelineState, consts: [u32; 8], b: &Binds, groups: u32, sum_words: usize) -> (f64, u64) {
        let (heap, root) = (self.heap.clone(), self.root.clone());
        let (out, back, stamps, stamp_back) = (self.out.clone(), self.out_back.clone(), self.stamps.clone(), self.stamp_back.clone());
        let bytes = u64::from(LANES) * 4;
        self.exec(|l| {
            // SAFETY: recording on our open list with live objects.
            unsafe {
                l.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                l.SetDescriptorHeaps(&[Some(heap)]);
                l.SetComputeRootSignature(&root);
                l.SetPipelineState(pso);
                l.SetComputeRoot32BitConstants(0, 8, consts.as_ptr().cast(), 0);
                l.SetComputeRootShaderResourceView(1, b.dir);
                l.SetComputeRootUnorderedAccessView(2, b.faults);
                l.SetComputeRootShaderResourceView(3, b.recs);
                l.SetComputeRootShaderResourceView(4, b.data);
                l.SetComputeRootUnorderedAccessView(5, b.out);
                l.SetComputeRootDescriptorTable(6, b.table);
                l.Dispatch(groups, 1, 1);
                l.ResourceBarrier(&[uav_barrier()]);
                l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                l.Dispatch(groups, 1, 1);
                l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                l.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &stamp_back, 0);
                l.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                l.CopyBufferRegion(&back, 0, &out, 0, bytes);
                l.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
            }
        });
        // SAFETY: mappings of our readback buffers, which hold what the list resolved and copied.
        unsafe {
            let mut data = std::ptr::null_mut();
            self.stamp_back.Map(0, None, Some(&mut data)).unwrap();
            let t = std::slice::from_raw_parts(data.cast::<u64>(), 2);
            let ns = t[1].saturating_sub(t[0]) as f64 / self.frequency * 1e9;
            self.stamp_back.Unmap(0, None);
            self.out_back.Map(0, None, Some(&mut data)).unwrap();
            let words = std::slice::from_raw_parts(data.cast::<u32>(), sum_words);
            let sum = words.iter().fold(0xCBF2_9CE4_8422_2325u64, |h, &w| (h ^ u64::from(w)).wrapping_mul(0x0000_0100_0000_01B3));
            self.out_back.Unmap(0, None);
            (ns, sum)
        }
    }
}

/// A directory: the pages dense at `DENSE_BASE`, or spread from `SPARSE_BASE`
/// (two layouts cannot share one directory: the spread pages run over the dense ones).
fn directory(sparse: bool) -> Vec<u32> {
    let mut d = vec![0u32; darner_shader::emit::MEMORY_PAGES as usize * 2];
    for k in 0..PAGES {
        let (copy, start) = (1 + k / 256, (k % 256) << 16);
        let page = if sparse { (SPARSE_BASE >> 16) + 512 * u64::from(k) } else { (DENSE_BASE >> 16) + u64::from(k) } as usize;
        d[page * 2] = copy;
        d[page * 2 + 1] = start;
    }
    d
}

/// The records: one a page (64 KiB of stride 4) at the dense address of the
/// page in the window buffer, at index `k` and, spread, at `REC_SPARSE_BASE + 256 k`.
fn records() -> Vec<u32> {
    let mut r = vec![0u32; REC_COUNT as usize * 4];
    for k in 0..PAGES {
        let base = DENSE_BASE + u64::from(k) * 65536;
        let words = [base as u32, ((base >> 32) as u32 & 0xFFFF) | (4 << 16), 16384, 0];
        for index in [k, REC_SPARSE_BASE + REC_SPARSE_STEP * k] {
            r[index as usize * 4..index as usize * 4 + 4].copy_from_slice(&words);
        }
    }
    r
}

/// `mix` of the kernels.
fn mix(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^ (x >> 16)
}

/// The checksum a correct run of `work` with `seed` stores (what `Bed::run` folds), computed here.
fn expected(work: Work, seed: u32) -> u64 {
    // The word at logical word `i` (see `FILL`).
    let word = |i: u32| if i < 1 << 24 { (i.wrapping_mul(1_664_525).wrapping_add(1_013_904_223) & 0xFF_FFFF) << 2 } else { mix(i) };
    let lane = |id: u32, shift: u32| {
        let mut s = mix((id >> shift) ^ seed);
        let mut acc = 0u32;
        for _ in 0..LOADS {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            acc = acc.wrapping_add(word(((s >> 4) & 0x0FFF_FFFC) >> 2));
        }
        acc
    };
    let fold = |h: u64, w: u32| (h ^ u64::from(w)).wrapping_mul(0x0000_0100_0000_01B3);
    let start = 0xCBF2_9CE4_8422_2325u64;
    match work {
        Work::Chase => (0..CHASE_LANES).fold(start, |h, t| {
            let mut p = (mix(seed.wrapping_add(t.wrapping_mul(0x9E37_79B1))) & 0xFF_FFFF) << 2;
            for _ in 0..STEPS {
                p = word(p >> 2);
            }
            fold(h, p)
        }),
        Work::Throughput => (0..LANES).fold(start, |h, id| fold(h, lane(id, 0))),
        Work::Uniform => (0..LANES).fold(start, |h, id| fold(h, lane(id, 5))),
    }
}

fn bytes_of(v: &[u32]) -> &[u8] {
    // SAFETY: plain words viewed as bytes.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), std::mem::size_of_val(v)) }
}

/// Where the directory the case reads lies.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dir {
    /// A buffer in the card's memory (what `shadow::by_address` makes when the card has room).
    Card,
    /// A `host.shared_buffer`: the PC's memory, write-back pages (what it makes when the card has no room).
    Pc,
    /// An UPLOAD-heap buffer.
    Upload,
}

/// One case of a workload: its name, kernel, directory, and whether the
/// directory's and the records' entries are spread.
struct Row {
    name: &'static str,
    kind: Kind,
    dir: Dir,
    sparse: bool,
}

fn row(name: &'static str, kind: Kind, dir: Dir, sparse: bool) -> Row {
    Row { name, kind, dir, sparse }
}

#[test]
#[ignore = "benchmark; see the module notes"]
fn bench_lookup_cost() {
    let Some(host) = super::host() else {
        eprintln!("no host GPU");
        return;
    };
    let device = host.device.clone();
    // SAFETY: plain D3D12 object creation and recording with valid descriptions;
    // the objects outlive every list recorded and run below, and each list is
    // waited for before its allocator is reused.
    unsafe {
        let adapter = {
            let luid = device.GetAdapterLuid();
            CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
                .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(luid))
                .and_then(|a| a.GetDesc1())
                .map(|d| String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_owned())
                .unwrap_or_else(|_| "an unnamed adapter".to_owned())
        };
        let mut o1 = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
        device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS1, (&raw mut o1).cast(), size_of_val(&o1) as u32)
            .unwrap();
        println!(
            "lookup bench on {adapter}: waves of {} to {} lanes, 64-bit shader ops {}",
            o1.WaveLaneCountMin,
            o1.WaveLaneCountMax,
            o1.Int64ShaderOps.as_bool()
        );

        // Shaders. The root signature is the same text in every kernel.
        let first = dxc(&source(Kind::D, Work::Throughput));
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &first).expect("root signature");
        let fill_code = dxc(FILL);
        let fill_root: ID3D12RootSignature = device.CreateRootSignature(0, &fill_code).expect("fill root signature");
        let fill = pso_for(&device, &fill_root, &fill_code);

        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .unwrap();
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.Close().unwrap();
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let event = CreateEventW(None, false, false, None).unwrap();
        let frequency = queue.GetTimestampFrequency().unwrap() as f64;
        let mut stamps: Option<ID3D12QueryHeap> = None;
        device
            .CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 }, &mut stamps)
            .unwrap();
        let out = make(&device, D3D12_HEAP_TYPE_DEFAULT, u64::from(LANES) * 4, true, D3D12_RESOURCE_STATE_COMMON);
        let out_back = make(&device, D3D12_HEAP_TYPE_READBACK, u64::from(LANES) * 4, false, D3D12_RESOURCE_STATE_COPY_DEST);
        let stamp_back = make(&device, D3D12_HEAP_TYPE_READBACK, 64, false, D3D12_RESOURCE_STATE_COPY_DEST);
        let heap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 64,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        let mut bed = Bed {
            device: device.clone(),
            queue,
            allocator,
            list,
            fence,
            event,
            done: 0,
            frequency,
            stamps: stamps.unwrap(),
            stamp_back,
            out,
            out_back,
            heap,
            root,
            fill_root,
            fill,
        };

        // The data: 256 MiB for the windows, the table and the root view, the same
        // words as 16 copies of 16 MiB (the host copies of title memory).
        let data = make(&device, D3D12_HEAP_TYPE_DEFAULT, DATA, true, D3D12_RESOURCE_STATE_COMMON);
        bed.fill(&data, 0, DATA / 4);
        let copies: Vec<ID3D12Resource> = (0..COPIES)
            .map(|n| {
                let c = make(&device, D3D12_HEAP_TYPE_DEFAULT, COPY, true, D3D12_RESOURCE_STATE_COMMON);
                bed.fill(&c, u64::from(n) * (COPY / 4), COPY / 4);
                c
            })
            .collect();

        // The directory (of each layout) in the card's memory, in the PC's (as
        // `shared_buffer` makes it) and in an UPLOAD heap.
        let mut directories: Vec<(Dir, bool, ID3D12Resource)> = Vec::new();
        for sparse in [false, true] {
            let dir_words = directory(sparse);
            let dir_bytes = bytes_of(&dir_words);
            let dir_card = make(&device, D3D12_HEAP_TYPE_DEFAULT, DIR_BYTES, false, D3D12_RESOURCE_STATE_COMMON);
            bed.copy_up(&dir_card, dir_bytes);
            let (dir_pc, pc_ptr) = host.shared_buffer(DIR_BYTES).expect("a shared buffer");
            std::ptr::copy_nonoverlapping(dir_bytes.as_ptr(), pc_ptr, dir_bytes.len());
            let dir_up = make(&device, D3D12_HEAP_TYPE_UPLOAD, DIR_BYTES, false, D3D12_RESOURCE_STATE_GENERIC_READ);
            let mut mapped = std::ptr::null_mut();
            dir_up.Map(0, None, Some(&mut mapped)).unwrap();
            std::ptr::copy_nonoverlapping(dir_bytes.as_ptr(), mapped.cast::<u8>(), dir_bytes.len());
            directories.push((Dir::Card, sparse, dir_card));
            directories.push((Dir::Pc, sparse, dir_pc));
            directories.push((Dir::Upload, sparse, dir_up));
        }
        let (faults, faults_ptr) = host.shared_buffer(FAULT_BYTES).expect("a shared buffer");
        std::ptr::write_bytes(faults_ptr, 0, FAULT_BYTES as usize);
        // The game's descriptor heap as the records case reads it.
        let rec_words = records();
        let recs = make(&device, D3D12_HEAP_TYPE_DEFAULT, u64::from(REC_COUNT) * 16, false, D3D12_RESOURCE_STATE_COMMON);
        bed.copy_up(&recs, bytes_of(&rec_words));

        // Descriptors: the table's raw SRV, the window's raw UAV, the null view and the copies' raw UAVs.
        let start = bed.heap.GetCPUDescriptorHandleForHeapStart();
        let inc = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let cpu = |slot: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + slot as usize * inc };
        let uav = |buf: Option<&ID3D12Resource>, bytes: u64, slot: u32| {
            let d = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV { FirstElement: 0, NumElements: (bytes / 4) as u32, StructureByteStride: 0, CounterOffsetInBytes: 0, Flags: D3D12_BUFFER_UAV_FLAG_RAW },
                },
            };
            device.CreateUnorderedAccessView(buf, None::<&ID3D12Resource>, Some(&raw const d), cpu(slot));
        };
        let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV { FirstElement: 0, NumElements: (DATA / 4) as u32, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW },
            },
        };
        device.CreateShaderResourceView(&data, Some(&raw const srv), cpu(TABLE_SLOT));
        uav(Some(&data), DATA, WIN_BASE + (DENSE_BASE >> 31) as u32);
        uav(None, 4, HEAP_BASE);
        for (n, c) in copies.iter().enumerate() {
            uav(Some(c), COPY, HEAP_BASE + 1 + n as u32);
        }
        let gpu_start = bed.heap.GetGPUDescriptorHandleForHeapStart();
        let binds = |dir: &ID3D12Resource| Binds {
            dir: dir.GetGPUVirtualAddress(),
            faults: faults.GetGPUVirtualAddress(),
            recs: recs.GetGPUVirtualAddress(),
            data: data.GetGPUVirtualAddress(),
            out: bed.out.GetGPUVirtualAddress(),
            table: D3D12_GPU_DESCRIPTOR_HANDLE { ptr: gpu_start.ptr + u64::from(TABLE_SLOT) * inc as u64 },
        };
        let dirs: Vec<(Dir, bool, Binds)> = directories.iter().map(|(d, s, r)| (*d, *s, binds(r))).collect();

        // The workloads: their rows.
        let dense = || {
            vec![
                row("A  today: directory, handle, branch (card)", Kind::A, Dir::Card, false),
                row("A' as A, directory in PC memory (write-back)", Kind::A, Dir::Pc, false),
                row("A'' as A, directory in an UPLOAD heap", Kind::A, Dir::Upload, false),
                row("B  windows", Kind::B, Dir::Card, false),
                row("C  record first, then windows", Kind::C, Dir::Card, false),
                row("D  host view in a table (floor)", Kind::D, Dir::Card, false),
                row("E  root SRV", Kind::E, Dir::Card, false),
            ]
        };
        let mut uniform = dense();
        uniform.insert(3, row("Au A, look once a wave", Kind::AU, Dir::Card, false));
        uniform.insert(6, row("Cu C, record once a wave", Kind::CU, Dir::Card, false));
        let mixed = vec![
            row("A  today, entries spread (card)", Kind::ASparse, Dir::Card, true),
            row("A' as A, directory in PC memory", Kind::ASparse, Dir::Pc, true),
            row("A'' as A, directory in an UPLOAD heap", Kind::ASparse, Dir::Upload, true),
            row("B  windows (same as 2)", Kind::B, Dir::Card, false),
            row("C  records spread (4 KiB apart)", Kind::C, Dir::Card, true),
            row("D  host view in a table (same as 2)", Kind::D, Dir::Card, false),
            row("E  root SRV (same as 2)", Kind::E, Dir::Card, false),
        ];
        let workloads: [(&str, Work, Vec<Row>); 4] = [
            ("1 latency: chase of dependent loads", Work::Chase, dense()),
            ("2 throughput: independent loads", Work::Throughput, dense()),
            ("3 uniform: one address a wave", Work::Uniform, uniform),
            ("4 mixed: directory and record entries spread", Work::Throughput, mixed),
        ];

        let mut mismatched = 0;
        for (title, work, rows) in &workloads {
            // Pipelines of the rows (one for each kernel kind).
            let mut psos: Vec<(Kind, ID3D12PipelineState)> = Vec::new();
            for r in rows {
                if !psos.iter().any(|(k, _)| *k == r.kind) {
                    let code = dxc(&source(r.kind, *work));
                    psos.push((r.kind, pso_for(&device, &bed.root, &code)));
                }
            }
            let (groups, sum_words) = match work {
                Work::Chase => (1, CHASE_LANES as usize),
                _ => (LANES / 64, LANES as usize),
            };
            let mut times: Vec<Vec<f64>> = vec![Vec::new(); rows.len()];
            let mut sums: Vec<Vec<u64>> = vec![Vec::new(); rows.len()];
            // A warm-up round, then the rounds, every round with the rows in turn (the
            // first one moving on, so no row always follows the card's idle gap) and a
            // seed of its own. The chase, whose times swing most, gets more rounds.
            let runs = if *work == Work::Chase { CHASE_RUNS } else { RUNS };
            for round in 0..=runs {
                let seed = 0x00C0_FFEEu32 ^ (round as u32).wrapping_mul(0x9E37_79B9);
                for j in 0..rows.len() {
                    let i = (j + round) % rows.len();
                    let r = &rows[i];
                    let (.., b) = dirs.iter().find(|(d, s, _)| *d == r.dir && *s == (r.kind == Kind::ASparse)).unwrap();
                    let pso = &psos.iter().find(|(k, _)| *k == r.kind).unwrap().1;
                    let base = if r.sparse && r.kind != Kind::C { SPARSE_BASE } else { DENSE_BASE };
                    let (rec_base, rec_step) = if r.sparse { (REC_SPARSE_BASE, REC_SPARSE_STEP) } else { (0, 1) };
                    let consts = [base as u32, (base >> 32) as u32, HEAP_BASE, rec_base, rec_step, WIN_BASE, seed, 0];
                    let (ns, sum) = bed.run(pso, consts, b, groups, sum_words);
                    if round > 0 {
                        times[i].push(ns);
                        sums[i].push(sum);
                    }
                }
            }
            // Every case reads the same words: its checksum is what the CPU computes from the words' formula.
            let want: Vec<u64> = (1..=runs).map(|round| expected(*work, 0x00C0_FFEEu32 ^ (round as u32).wrapping_mul(0x9E37_79B9))).collect();
            for i in 0..rows.len() {
                let wrong = sums[i].iter().zip(&want).filter(|(a, b)| a != b).count();
                if wrong > 0 {
                    println!("  checksum wrong in {wrong} of {runs} rounds: {}", rows[i].name);
                }
                mismatched += wrong;
            }
            let floor = rows.iter().position(|r| r.kind == Kind::D).map(|d| median(&mut times[d].clone()));
            println!("\n== workload {title} (medians of {runs}) ==");
            for (i, r) in rows.iter().enumerate() {
                let mut t = times[i].clone();
                let m = median(&mut t);
                let (lo, hi) = (t[0], t[t.len() - 1]);
                let vs = floor.map(|f| format!("{:5.2}x D", m / f)).unwrap_or_default();
                if *work == Work::Chase {
                    println!(
                        "  {:<46} {:9.1} us total  {:7.1} ns a step  (range {:.1} to {:.1})  {vs}",
                        r.name,
                        m / 1e3,
                        m / f64::from(STEPS),
                        lo / f64::from(STEPS),
                        hi / f64::from(STEPS),
                    );
                } else {
                    let loads = f64::from(LANES) * f64::from(LOADS);
                    println!(
                        "  {:<46} {:8.3} ms total  {:7.3} ns a load  {:6.1} G loads/s  (range {:.3} to {:.3} ms)  {vs}",
                        r.name,
                        m / 1e6,
                        m / loads,
                        loads / m,
                        lo / 1e6,
                        hi / 1e6,
                    );
                }
            }
        }
        let noted = std::slice::from_raw_parts(faults_ptr.cast::<u32>(), FAULT_BYTES as usize / 4).iter().filter(|&&w| w != 0).count();
        println!("\nruns whose checksum is not the CPU's: {mismatched}; fault notes written: {noted} (both must be 0)");
        assert_eq!(mismatched, 0, "the cases did not read the same words");
        assert_eq!(noted, 0, "a lookup found no page");
    }
}
