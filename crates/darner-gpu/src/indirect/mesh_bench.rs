//! Does the size of a mesh shader's declared outputs limit how many mesh
//! thread groups run at once when the shader is slow, and does the driver
//! drop outputs the pixel shader never reads? 500 draws of `DispatchMesh`
//! into a 64x64 target in one list, no barriers between them (only a root
//! constant changes). Each group runs a chain of dependent loads from a
//! 64 MB buffer of random offsets, then writes its vertices and triangles
//! from what it loaded. Ignored by default; run it with
//! `cargo test -p darner-gpu --release --lib mesh_bench -- --ignored --nocapture`.
//! It needs no title files. Set `DARNER_DXC` to the folder holding
//! `dxcompiler.dll` and `dxil.dll` if the compiler is not found.

use super::*;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

/// Draws a timed list holds, and the target's side.
const DRAWS: u32 = 500;
const SIDE: u32 = 64;
const WARMUPS: usize = 3;
const RUNS: usize = 15;
/// Words of the buffer the loads chase (64 MB).
const WORDS: u32 = 1 << 24;

/// One mesh pipeline: attributes written and read, the declared array
/// sizes, the counts set, and whether there is a pixel shader.
struct Case {
    name: &'static str,
    attrs: u32,
    reads: u32,
    declared: u32,
    count: u32,
    pixel: bool,
}

const CASES: [Case; 6] = [
    Case { name: "a  A=1 R=1 V=P=128", attrs: 1, reads: 1, declared: 128, count: 128, pixel: true },
    Case { name: "b  A=8 R=8 V=P=128", attrs: 8, reads: 8, declared: 128, count: 128, pixel: true },
    Case { name: "c  A=8 R=1 V=P=128", attrs: 8, reads: 1, declared: 128, count: 128, pixel: true },
    Case { name: "d  A=8 no PS", attrs: 8, reads: 0, declared: 128, count: 128, pixel: false },
    Case { name: "e  A=8 R=8 V=P=64", attrs: 8, reads: 8, declared: 64, count: 64, pixel: true },
    Case { name: "f  A=8 R=8 decl 128 n=64", attrs: 8, reads: 8, declared: 128, count: 64, pixel: true },
];

const TEMPLATE: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0)"
cbuffer K : register(b0) { uint draw; uint per; };
ByteAddressBuffer buf : register(t0);
struct MV { float4 pos : SV_Position; @MEMBERS@ };
struct PI { float4 pos : SV_Position; @READS@ };
[RootSignature(RS)] [numthreads(128, 1, 1)] [outputtopology("triangle")]
void ms(uint t : SV_GroupIndex, uint3 g : SV_GroupID,
        out vertices MV verts[@DECL@], out indices uint3 tris[@DECL@]) {
    SetMeshOutputCounts(@COUNT@, @COUNT@);
    uint dd = draw + g.x / per, gg = g.x % per;
    uint h = dd * 0x9E3779B1u ^ gg * 0x85EBCA6Bu ^ t * 0xC2B2AE35u;
    h ^= h >> 15; h *= 0x2C1B3C6Du; h ^= h >> 12;
    uint x = h & 0xFFFFFF;
    [loop] for (uint i = 0; i < @L@; i++) x = buf.Load(x << 2) & 0xFFFFFF;
    float f = (x & 255) / 255.0, f2 = ((x >> 8) & 255) / 255.0;
    if (t < @COUNT@) {
        uint col = t & 15, row = t >> 4;
        float2 p = float2(col / 15.0, row / (@COUNT@ / 16 - 1.0)) * 1.8 - 0.9;
        verts[t].pos = float4(p + (f - 0.5) * 0.002, 0.5, 1);
        @WRITES@
        uint right = col < 15 ? t + 1 : t - 1;
        uint up = row < @COUNT@ / 16 - 1 ? t + 16 : t - 16;
        tris[t] = uint3(t, right, up);
    }
}
[RootSignature(RS)]
float4 ps(PI i) : SV_Target {
    float4 s = float4(0, 0, 0, 0);
    @SUM@
    return s;
}
"#;

fn source(c: &Case, chain: u32) -> String {
    let (mut members, mut reads, mut writes, mut sum) = (String::new(), String::new(), String::new(), String::new());
    for i in 0..c.attrs {
        members += &format!("float4 a{i} : ATTR{i}; ");
        writes += &format!("verts[t].a{i} = float4(f * {}.0, f + {i}.0, f2, (float)t + {i}.0); ", i + 1);
    }
    for i in 0..c.reads {
        reads += &format!("float4 a{i} : ATTR{i}; ");
        sum += &format!("s += i.a{i}; ");
    }
    TEMPLATE
        .replace("@MEMBERS@", &members)
        .replace("@READS@", &reads)
        .replace("@WRITES@", &writes)
        .replace("@SUM@", &sum)
        .replace("@DECL@", &c.declared.to_string())
        .replace("@COUNT@", &c.count.to_string())
        .replace("@L@", &chain.to_string())
}

/// A stream subobject: its type, then its description, pointer-aligned.
#[repr(C, align(8))]
struct Sub<T>(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE, T);

#[repr(C)]
struct Stream {
    root: Sub<*mut std::ffi::c_void>,
    ps: Sub<D3D12_SHADER_BYTECODE>,
    blend: Sub<D3D12_BLEND_DESC>,
    mask: Sub<u32>,
    raster: Sub<D3D12_RASTERIZER_DESC>,
    depth: Sub<D3D12_DEPTH_STENCIL_DESC>,
    targets: Sub<D3D12_RT_FORMAT_ARRAY>,
    dsv: Sub<DXGI_FORMAT>,
    samples: Sub<DXGI_SAMPLE_DESC>,
    ms: Sub<D3D12_SHADER_BYTECODE>,
}

fn bytecode(code: &[u8]) -> D3D12_SHADER_BYTECODE {
    D3D12_SHADER_BYTECODE {
        pShaderBytecode: if code.is_empty() { std::ptr::null() } else { code.as_ptr().cast() },
        BytecodeLength: code.len(),
    }
}

/// The pipeline for `c` at chain length `chain`, with its root signature.
fn pipeline(
    device: &ID3D12Device2,
    c: &Case,
    chain: u32,
) -> Result<(ID3D12RootSignature, ID3D12PipelineState), String> {
    let text = source(c, chain);
    let ms = crate::hlsl::dxc_compile_for("mesh_bench", &text, "ms", "ms_6_5")
        .map_err(|e| format!("ms: {e}"))?;
    let ps = if c.pixel {
        crate::hlsl::dxc_compile_for("mesh_bench", &text, "ps", "ps_6_5").map_err(|e| format!("ps: {e}"))?
    } else {
        Vec::new()
    };
    // SAFETY: plain D3D12 object creation; the stream points at the
    // bytecode and root signature, which outlive the call.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &ms).map_err(|e| format!("root: {e}"))?;
        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
        let mut targets = D3D12_RT_FORMAT_ARRAY::default();
        if c.pixel {
            targets.NumRenderTargets = 1;
            targets.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        }
        let mut stream = Stream {
            root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
            ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, bytecode(&ps)),
            blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, blend),
            mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, u32::MAX),
            raster: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER,
                D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
            ),
            // The depth-only case writes depth, always passing.
            depth: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL,
                D3D12_DEPTH_STENCIL_DESC {
                    DepthEnable: (!c.pixel).into(),
                    DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                    DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                    ..Default::default()
                },
            ),
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, targets),
            dsv: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT,
                if c.pixel { DXGI_FORMAT_UNKNOWN } else { DXGI_FORMAT_D32_FLOAT },
            ),
            samples: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC,
                DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ),
            ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, bytecode(&ms)),
        };
        let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
            SizeInBytes: size_of::<Stream>(),
            pPipelineStateSubobjectStream: (&raw mut stream).cast(),
        };
        let pso: ID3D12PipelineState = device.CreatePipelineState(&desc).map_err(|e| format!("pipeline: {e}"))?;
        Ok((root, pso))
    }
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// A committed buffer or texture in `heap`, in `state`.
fn committed(
    device: &ID3D12Device,
    heap: D3D12_HEAP_TYPE,
    desc: &D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> ID3D12Resource {
    let mut out: Option<ID3D12Resource> = None;
    // SAFETY: plain resource creation with valid descriptions.
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                desc,
                state,
                None,
                &mut out,
            )
            .unwrap();
    }
    out.unwrap()
}

fn buffer_desc(size: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    }
}

#[test]
#[ignore = "benchmark; see the module notes"]
fn bench_mesh_output_size() {
    let Some(host) = super::host() else {
        eprintln!("no host GPU");
        return;
    };
    let device = &host.device;
    let device2: ID3D12Device2 = device.cast().expect("ID3D12Device2");
    // SAFETY: plain D3D12 object creation and recording with valid
    // descriptions; the objects outlive every list recorded and run below,
    // and each list is waited for before its allocator is reused.
    unsafe {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
        let supported = device
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS7,
                (&raw mut options).cast(),
                size_of_val(&options) as u32,
            )
            .is_ok()
            && options.MeshShaderTier != D3D12_MESH_SHADER_TIER_NOT_SUPPORTED;
        if !supported {
            eprintln!("no mesh shader support");
            return;
        }
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .unwrap();
        let allocator: ID3D12CommandAllocator =
            device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.Close().unwrap();
        let list6: ID3D12GraphicsCommandList6 = list.cast().expect("ID3D12GraphicsCommandList6");
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let event = CreateEventW(None, false, false, None).unwrap();
        let frequency = queue.GetTimestampFrequency().unwrap() as f64;
        let mut submitted = 0u64;
        let mut run = |list: &ID3D12GraphicsCommandList| {
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            submitted += 1;
            queue.Signal(&fence, submitted).unwrap();
            fence.SetEventOnCompletion(submitted, event).unwrap();
            WaitForSingleObject(event, INFINITE);
        };

        // The buffer the loads chase: random words below WORDS, made in an
        // upload buffer and copied to the card's memory.
        let bytes = u64::from(WORDS) * 4;
        let upload = committed(
            device,
            D3D12_HEAP_TYPE_UPLOAD,
            &buffer_desc(bytes),
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        let mut data = std::ptr::null_mut();
        upload.Map(0, None, Some(&mut data)).unwrap();
        let words = std::slice::from_raw_parts_mut(data.cast::<u32>(), WORDS as usize);
        let mut s = 0x1234_5678_9abc_def1u64;
        for w in words.iter_mut() {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            *w = (s >> 20) as u32 & (WORDS - 1);
        }
        upload.Unmap(0, None);
        let chase = committed(
            device,
            D3D12_HEAP_TYPE_DEFAULT,
            &buffer_desc(bytes),
            D3D12_RESOURCE_STATE_COPY_DEST,
        );
        allocator.Reset().unwrap();
        list.Reset(&allocator, None).unwrap();
        list.CopyResource(&chase, &upload);
        list.ResourceBarrier(&[transition(
            &chase,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        )]);
        list.Close().unwrap();
        run(&list);
        drop(upload);
        let chase_gpu = chase.GetGPUVirtualAddress();

        // The targets: colour for most cases, depth for the depth-only one.
        let target_desc = |format, flags| D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(SIDE),
            Height: SIDE,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: flags,
            ..Default::default()
        };
        let color = committed(
            device,
            D3D12_HEAP_TYPE_DEFAULT,
            &target_desc(DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET),
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        );
        let depth = committed(
            device,
            D3D12_HEAP_TYPE_DEFAULT,
            &target_desc(DXGI_FORMAT_D32_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL),
            D3D12_RESOURCE_STATE_DEPTH_WRITE,
        );
        let heap = |kind| -> ID3D12DescriptorHeap {
            device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: 1,
                    ..Default::default()
                })
                .unwrap()
        };
        let (rtvs, dsvs) = (heap(D3D12_DESCRIPTOR_HEAP_TYPE_RTV), heap(D3D12_DESCRIPTOR_HEAP_TYPE_DSV));
        let (rtv, dsv) = (
            rtvs.GetCPUDescriptorHandleForHeapStart(),
            dsvs.GetCPUDescriptorHandleForHeapStart(),
        );
        device.CreateRenderTargetView(&color, None, rtv);
        device.CreateDepthStencilView(&depth, None, dsv);

        let stamps: ID3D12QueryHeap = {
            let mut q: Option<ID3D12QueryHeap> = None;
            device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC {
                        Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                        Count: 2,
                        NodeMask: 0,
                    },
                    &mut q,
                )
                .unwrap();
            q.unwrap()
        };
        let back = committed(
            device,
            D3D12_HEAP_TYPE_READBACK,
            &buffer_desc(16),
            D3D12_RESOURCE_STATE_COPY_DEST,
        );

        let mut adapter = String::new();
        {
            use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4};
            if let Ok(d) = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
                .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid()))
                .and_then(|a| a.GetDesc1())
            {
                adapter = String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_owned();
            }
        }
        eprintln!(
            "mesh output size on {adapter}: {DRAWS} draws into {SIDE}x{SIDE}, no barriers, \
             median of {RUNS} runs after {WARMUPS} warm-ups"
        );

        // One timed list: card us between two stamps around the draws.
        // `groups` is the groups of each draw; `one` makes all of them
        // one DispatchMesh.
        let mut time = |case: &Case, root: &ID3D12RootSignature, pso: &ID3D12PipelineState, groups: u32, one: bool| -> f64 {
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            if case.pixel {
                list.OMSetRenderTargets(1, Some(&rtv), false, None);
            } else {
                list.OMSetRenderTargets(0, None, false, Some(&dsv));
            }
            list.RSSetViewports(&[D3D12_VIEWPORT {
                Width: SIDE as f32,
                Height: SIDE as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]);
            list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: SIDE as i32, bottom: SIDE as i32 }]);
            list.SetGraphicsRootSignature(root);
            list.SetPipelineState(pso);
            list.SetGraphicsRoot32BitConstant(0, 0, 0);
            list.SetGraphicsRoot32BitConstant(0, groups, 1);
            list.SetGraphicsRootShaderResourceView(1, chase_gpu);
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            if one {
                list6.DispatchMesh(DRAWS * groups, 1, 1);
            } else {
                for d in 0..DRAWS {
                    list.SetGraphicsRoot32BitConstant(0, d, 0);
                    list6.DispatchMesh(groups, 1, 1);
                }
            }
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
            list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
            list.Close().unwrap();
            run(&list);
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let t = std::slice::from_raw_parts(data.cast::<u64>(), 2);
            let us = t[1].saturating_sub(t[0]) as f64 / frequency * 1e6;
            back.Unmap(0, None);
            us
        };

        for chain in [8u32, 128] {
            for groups in [2u32, 16] {
                // The six pipelines, then (name, case, mode) timings with
                // the two one-dispatch runs of a and b among them.
                let pipelines: Vec<_> = CASES.iter().map(|c| pipeline(&device2, c, chain)).collect();
                let mut timings: Vec<(String, usize, bool)> = Vec::new();
                for (i, c) in CASES.iter().enumerate() {
                    match &pipelines[i] {
                        Ok(_) => timings.push((c.name.to_owned(), i, false)),
                        Err(e) => eprintln!("L={chain} G={groups} case {}: no pipeline: {e}", c.name),
                    }
                }
                for i in [0, 1] {
                    if pipelines[i].is_ok() {
                        timings.push((format!("{} one dispatch", &CASES[i].name[..1]), i, true));
                    }
                }
                let mut samples: Vec<Vec<f64>> = vec![Vec::new(); timings.len()];
                // Warm up, then the cases in turn, so drift falls on all alike.
                for rep in 0..WARMUPS + RUNS {
                    for (k, (_, i, one)) in timings.iter().enumerate() {
                        let (root, pso) = pipelines[*i].as_ref().unwrap();
                        let us = time(&CASES[*i], root, pso, groups, *one);
                        if rep >= WARMUPS {
                            samples[k].push(us);
                        }
                    }
                }
                let total = f64::from(DRAWS * groups);
                let base = timings
                    .iter()
                    .position(|(_, i, one)| *i == 0 && !*one)
                    .map(|k| median(&mut samples[k].clone()));
                eprintln!("L={chain} G={groups} ({} groups):", DRAWS * groups);
                for (k, (name, ..)) in timings.iter().enumerate() {
                    let us = median(&mut samples[k]);
                    eprintln!(
                        "  {name:<26} total {us:9.1} us  {:7.3} us/draw  {:7.4} us/group  ratio to a {}",
                        us / f64::from(DRAWS),
                        us / total,
                        base.map_or("n/a".to_owned(), |b| format!("{:.3}", us / b)),
                    );
                }
            }
        }
    }
}

// What the game changes between its draws, on a small target with small
// triangles (the pixel work is little and the same in every case).

/// Groups of each draw, the target's side, the pipelines cycled, the
/// descriptors of the heap case, loads of the long chain, and the runs of
/// the single-group timing.
const GROUPS: u32 = 2;
const SIDE2: u32 = 256;
const PIPELINES: usize = 64;
const DESCRIPTORS: u32 = 32;
const LONG: u32 = 600;
const LATENCY_RUNS: usize = 50;

const RS_PLAIN: &str = "RootConstants(num32BitConstants=2, b0), SRV(t0)";
const RS_HEAP: &str =
    "RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED), RootConstants(num32BitConstants=3, b0)";

const TEMPLATE2: &str = r#"
#define RS "@RS@"
cbuffer K : register(b0) { @K@ };
@BUF@
struct MV { float4 pos : SV_Position; @MEMBERS@ };
struct PI { float4 pos : SV_Position; @MEMBERS@ };
[RootSignature(RS)] [numthreads(128, 1, 1)] [outputtopology("triangle")]
void ms(uint t : SV_GroupIndex, uint3 g : SV_GroupID,
        out vertices MV verts[128], out indices uint3 tris[128]) {
    SetMeshOutputCounts(128, 128);
    @HEAP@
    uint dd = draw + g.x / per, gg = g.x % per;
    uint h = (dd * 0x9E3779B1u ^ gg * 0x85EBCA6Bu ^ t * 0xC2B2AE35u) ^ @SALT@u;
    h ^= h >> 15; h *= 0x2C1B3C6Du; h ^= h >> 12;
    uint x = h & 0xFFFFFF;
    @CHAIN@
    float f = (x & 255) / 255.0, f2 = ((x >> 8) & 255) / 255.0;
    // A cluster of 16x8 vertices 0.7 pixel apart, placed by the draw and
    // group alone: the same places in every case.
    uint c = (dd * 2 + gg + 1) * 0x9E3779B1u; c ^= c >> 15; c *= 0x2C1B3C6Du; c ^= c >> 13;
    uint c2 = c * 0x85EBCA6Bu; c2 ^= c2 >> 16;
    float2 origin = float2((float)((c & 0xFFFF) % 244), (float)((c2 & 0xFFFF) % 250));
    uint col = t & 15, row = t >> 4;
    float2 px = origin + float2(col, row) * 0.7;
    float2 ndc = float2(px.x / 128.0 - 1.0, 1.0 - px.y / 128.0) + (f - 0.5) * 0.0005;
    verts[t].pos = float4(ndc, 0.5, 1);
    @WRITES@
    uint right = col < 15 ? t + 1 : t - 1;
    uint up = row < 7 ? t + 16 : t - 16;
    tris[t] = uint3(t, right, up);
}
[RootSignature(RS)]
float4 ps(PI i) : SV_Target {
    float4 s = float4(0, 0, 0, 0);
    @SUM@
    return s;
}
"#;

/// The shader of one pipeline: the chain a loop of 128 loads or `LONG`
/// loads written out (each with its own constant), `salt` making the code
/// of each pipeline its own, `heap` reading the buffer through the
/// descriptor heap.
fn source2(unrolled: bool, salt: u32, heap: bool) -> String {
    let (mut members, mut writes, mut sum) = (String::new(), String::new(), String::new());
    for i in 0..8 {
        members += &format!("float4 a{i} : ATTR{i}; ");
        writes += &format!("verts[t].a{i} = float4(f * {}.0, f + {i}.0, f2, (float)t + {i}.0); ", i + 1);
        sum += &format!("s += i.a{i}; ");
    }
    let chain = if unrolled {
        (0..LONG)
            .map(|i| {
                let k = (i + 1).wrapping_mul(0x9E37_79B1) & 0xFF_FFFF;
                format!("x = buf.Load(((x ^ {k}u) & 0xFFFFFFu) << 2) & 0xFFFFFF;\n")
            })
            .collect::<String>()
    } else {
        "[loop] for (uint i = 0; i < 128; i++) x = buf.Load(x << 2) & 0xFFFFFF;".to_owned()
    };
    TEMPLATE2
        .replace("@RS@", if heap { RS_HEAP } else { RS_PLAIN })
        .replace("@K@", if heap { "uint draw; uint per; uint kdesc;" } else { "uint draw; uint per;" })
        .replace("@BUF@", if heap { "" } else { "ByteAddressBuffer buf : register(t0);" })
        .replace("@HEAP@", if heap { "ByteAddressBuffer buf = ResourceDescriptorHeap[kdesc];" } else { "" })
        .replace("@MEMBERS@", &members)
        .replace("@WRITES@", &writes)
        .replace("@SUM@", &sum)
        .replace("@SALT@", &salt.to_string())
        .replace("@CHAIN@", &chain)
}

/// A mesh pipeline of 256x256 colour draws on `root`.
fn make_pso(
    device: &ID3D12Device2,
    root: &ID3D12RootSignature,
    ms: &[u8],
    ps: &[u8],
) -> Result<ID3D12PipelineState, String> {
    let mut blend = D3D12_BLEND_DESC::default();
    blend.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
    let mut targets = D3D12_RT_FORMAT_ARRAY::default();
    targets.NumRenderTargets = 1;
    targets.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    let mut stream = Stream {
        root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
        ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, bytecode(ps)),
        blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, blend),
        mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, u32::MAX),
        raster: Sub(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER,
            D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
        ),
        depth: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL, D3D12_DEPTH_STENCIL_DESC::default()),
        targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, targets),
        dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, DXGI_FORMAT_UNKNOWN),
        samples: Sub(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC,
            DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ),
        ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, bytecode(ms)),
    };
    let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: size_of::<Stream>(),
        pPipelineStateSubobjectStream: (&raw mut stream).cast(),
    };
    // SAFETY: the stream points at bytecode and a root signature that
    // outlive the call.
    unsafe { device.CreatePipelineState(&desc) }.map_err(|e| format!("pipeline: {e}"))
}

fn dxc(text: &str, entry: &str, target: &str) -> Result<Vec<u8>, String> {
    crate::hlsl::dxc_compile_for("mesh_bench", text, entry, target).map_err(|e| format!("{entry} {target}: {e}"))
}

/// One root signature and `PIPELINES` pipelines of distinct code.
fn plain_pipelines(
    device: &ID3D12Device2,
    unrolled: bool,
) -> Result<(ID3D12RootSignature, Vec<ID3D12PipelineState>), String> {
    let ps = dxc(&source2(unrolled, 1, false), "ps", "ps_6_5")?;
    let mut root: Option<ID3D12RootSignature> = None;
    let mut psos = Vec::new();
    for i in 0..PIPELINES as u32 {
        let ms = dxc(&source2(unrolled, 1 + i * 0x1_0001, false), "ms", "ms_6_5")?;
        if root.is_none() {
            // SAFETY: the compiled container holds the root signature.
            root = Some(unsafe { device.CreateRootSignature(0, &ms) }.map_err(|e| format!("root: {e}"))?);
        }
        psos.push(make_pso(device, root.as_ref().unwrap(), &ms, &ps)?);
    }
    Ok((root.unwrap(), psos))
}

/// The heap case's root signature and pipeline (shader model 6.6).
fn heap_pipeline(
    device: &ID3D12Device2,
    unrolled: bool,
) -> Result<(ID3D12RootSignature, ID3D12PipelineState), String> {
    let text = source2(unrolled, 1000, true);
    let ms = dxc(&text, "ms", "ms_6_6")?;
    let ps = dxc(&text, "ps", "ps_6_6")?;
    // SAFETY: the compiled container holds the root signature.
    let root: ID3D12RootSignature =
        unsafe { device.CreateRootSignature(0, &ms) }.map_err(|e| format!("root: {e}"))?;
    let pso = make_pso(device, &root, &ms, &ps)?;
    Ok((root, pso))
}

const NAMES2: [&str; 8] = [
    "1 one pipeline, constant only",
    "2 + root SRV address",
    "3 + SetPipelineState, 2 cycled",
    "4 + SetPipelineState, 64 cycled",
    "5 ExecuteIndirect, constant only",
    "6 EI, 64 pipelines, SRV address",
    "7 as 6, UAV barrier every 10th",
    "8 descriptor heap lookup",
];

#[test]
#[ignore = "benchmark; see the module notes"]
fn bench_mesh_draw_changes() {
    let Some(host) = super::host() else {
        eprintln!("no host GPU");
        return;
    };
    let device = &host.device;
    let device2: ID3D12Device2 = device.cast().expect("ID3D12Device2");
    // SAFETY: plain D3D12 object creation and recording with valid
    // descriptions; the objects outlive every list recorded and run below,
    // and each list is waited for before its allocator is reused.
    unsafe {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
        let supported = device
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS7,
                (&raw mut options).cast(),
                size_of_val(&options) as u32,
            )
            .is_ok()
            && options.MeshShaderTier != D3D12_MESH_SHADER_TIER_NOT_SUPPORTED;
        if !supported {
            eprintln!("no mesh shader support");
            return;
        }
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .unwrap();
        let allocator: ID3D12CommandAllocator =
            device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.Close().unwrap();
        let list6: ID3D12GraphicsCommandList6 = list.cast().expect("ID3D12GraphicsCommandList6");
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let event = CreateEventW(None, false, false, None).unwrap();
        let frequency = queue.GetTimestampFrequency().unwrap() as f64;
        let mut submitted = 0u64;
        let mut run = |list: &ID3D12GraphicsCommandList| {
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            submitted += 1;
            queue.Signal(&fence, submitted).unwrap();
            fence.SetEventOnCompletion(submitted, event).unwrap();
            WaitForSingleObject(event, INFINITE);
        };

        // The buffer the loads chase (random words below WORDS, with room
        // after it for the shifted root SRV addresses of case 2) and the
        // draws' ExecuteIndirect records, copied from upload buffers.
        let bytes = u64::from(WORDS) * 4 + 4096;
        let upload = committed(device, D3D12_HEAP_TYPE_UPLOAD, &buffer_desc(bytes), D3D12_RESOURCE_STATE_GENERIC_READ);
        let mut data = std::ptr::null_mut();
        upload.Map(0, None, Some(&mut data)).unwrap();
        let words = std::slice::from_raw_parts_mut(data.cast::<u32>(), bytes as usize / 4);
        let mut s = 0x1234_5678_9abc_def1u64;
        for (i, w) in words.iter_mut().enumerate() {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            *w = if i < WORDS as usize { (s >> 20) as u32 & (WORDS - 1) } else { 0 };
        }
        upload.Unmap(0, None);
        let chase = committed(device, D3D12_HEAP_TYPE_DEFAULT, &buffer_desc(bytes), D3D12_RESOURCE_STATE_COPY_DEST);
        let args_bytes = u64::from(DRAWS) * 12;
        let args_up = committed(device, D3D12_HEAP_TYPE_UPLOAD, &buffer_desc(args_bytes), D3D12_RESOURCE_STATE_GENERIC_READ);
        args_up.Map(0, None, Some(&mut data)).unwrap();
        let records = std::slice::from_raw_parts_mut(data.cast::<u32>(), DRAWS as usize * 3);
        for r in records.chunks_mut(3) {
            r.copy_from_slice(&[GROUPS, 1, 1]);
        }
        args_up.Unmap(0, None);
        let args = committed(device, D3D12_HEAP_TYPE_DEFAULT, &buffer_desc(args_bytes), D3D12_RESOURCE_STATE_COPY_DEST);
        allocator.Reset().unwrap();
        list.Reset(&allocator, None).unwrap();
        list.CopyResource(&chase, &upload);
        list.CopyResource(&args, &args_up);
        list.ResourceBarrier(&[
            transition(&chase, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE),
            transition(&args, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT),
        ]);
        list.Close().unwrap();
        run(&list);
        drop((upload, args_up));
        let chase_gpu = chase.GetGPUVirtualAddress();

        let signature: ID3D12CommandSignature = {
            let arg = D3D12_INDIRECT_ARGUMENT_DESC {
                Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH,
                ..Default::default()
            };
            let desc = D3D12_COMMAND_SIGNATURE_DESC {
                ByteStride: 12,
                NumArgumentDescs: 1,
                pArgumentDescs: &arg,
                NodeMask: 0,
            };
            let mut sig: Option<ID3D12CommandSignature> = None;
            device
                .CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut sig)
                .unwrap();
            sig.unwrap()
        };

        // The heap case's descriptors: raw views of the chase buffer.
        let dheap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: DESCRIPTORS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                ..Default::default()
            })
            .unwrap();
        let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let first = dheap.GetCPUDescriptorHandleForHeapStart();
        for k in 0..DESCRIPTORS as usize {
            device.CreateShaderResourceView(
                &chase,
                Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: 0,
                            NumElements: WORDS,
                            StructureByteStride: 0,
                            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        },
                    },
                }),
                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: first.ptr + k * step },
            );
        }

        let color = committed(
            device,
            D3D12_HEAP_TYPE_DEFAULT,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(SIDE2),
                Height: SIDE2,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        );
        let rtvs: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })
            .unwrap();
        let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
        device.CreateRenderTargetView(&color, None, rtv);
        let stamps: ID3D12QueryHeap = {
            let mut q: Option<ID3D12QueryHeap> = None;
            device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 },
                    &mut q,
                )
                .unwrap();
            q.unwrap()
        };
        let back = committed(device, D3D12_HEAP_TYPE_READBACK, &buffer_desc(16), D3D12_RESOURCE_STATE_COPY_DEST);
        eprintln!(
            "mesh draw changes: {DRAWS} draws of {GROUPS} groups into {SIDE2}x{SIDE2}, \
             median of {RUNS} runs after {WARMUPS} warm-ups"
        );

        for unrolled in [false, true] {
            let chain = if unrolled { format!("L={LONG} unrolled") } else { "L=128 loop".to_owned() };
            let (root, psos) = match plain_pipelines(&device2, unrolled) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("{chain}: no pipelines for cases 1 to 7: {e}");
                    continue;
                }
            };
            let heap_pipe = heap_pipeline(&device2, unrolled)
                .map_err(|e| eprintln!("{chain}: no pipeline for case 8: {e}"))
                .ok();

            // One list: card us between two stamps around `draws` draws of
            // `groups` groups, set up as the case `mode` (0 to 7) says.
            let mut time = |mode: usize, groups: u32, draws: u32| -> f64 {
                allocator.Reset().unwrap();
                list.Reset(&allocator, None).unwrap();
                let heap_case = mode == 7;
                let (root, pso): (&ID3D12RootSignature, &ID3D12PipelineState) = if heap_case {
                    let h = heap_pipe.as_ref().unwrap();
                    (&h.0, &h.1)
                } else {
                    (&root, &psos[0])
                };
                list.OMSetRenderTargets(1, Some(&rtv), false, None);
                list.RSSetViewports(&[D3D12_VIEWPORT {
                    Width: SIDE2 as f32,
                    Height: SIDE2 as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]);
                list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: SIDE2 as i32, bottom: SIDE2 as i32 }]);
                if heap_case {
                    list.SetDescriptorHeaps(&[Some(dheap.clone())]);
                }
                list.SetGraphicsRootSignature(root);
                list.SetPipelineState(pso);
                list.SetGraphicsRoot32BitConstant(0, 0, 0);
                list.SetGraphicsRoot32BitConstant(0, groups, 1);
                if !heap_case {
                    list.SetGraphicsRootShaderResourceView(1, chase_gpu);
                }
                list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                for d in 0..draws {
                    let slot = d as usize;
                    if mode == 6 && d % 10 == 0 {
                        list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                            ..Default::default()
                        }]);
                    }
                    match mode {
                        2 => list.SetPipelineState(&psos[slot % 2]),
                        3 | 5 | 6 => list.SetPipelineState(&psos[slot % PIPELINES]),
                        _ => {}
                    }
                    if matches!(mode, 1 | 5 | 6) {
                        list.SetGraphicsRootShaderResourceView(1, chase_gpu + 256 * u64::from(d % 16));
                    }
                    list.SetGraphicsRoot32BitConstant(0, d, 0);
                    if heap_case {
                        list.SetGraphicsRoot32BitConstant(0, d % DESCRIPTORS, 2);
                    }
                    if matches!(mode, 4 | 5 | 6) {
                        list.ExecuteIndirect(&signature, 1, &args, u64::from(d) * 12, None, 0);
                    } else {
                        list6.DispatchMesh(groups, 1, 1);
                    }
                }
                list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
                list.Close().unwrap();
                run(&list);
                let mut data = std::ptr::null_mut();
                back.Map(0, None, Some(&mut data)).unwrap();
                let t = std::slice::from_raw_parts(data.cast::<u64>(), 2);
                let us = t[1].saturating_sub(t[0]) as f64 / frequency * 1e6;
                back.Unmap(0, None);
                us
            };

            let modes: Vec<usize> = (0..8).filter(|&m| m != 7 || heap_pipe.is_some()).collect();
            let mut samples: Vec<Vec<f64>> = vec![Vec::new(); modes.len()];
            for rep in 0..WARMUPS + RUNS {
                for (k, &m) in modes.iter().enumerate() {
                    let us = time(m, GROUPS, DRAWS);
                    if rep >= WARMUPS {
                        samples[k].push(us);
                    }
                }
            }
            let mut latency = Vec::new();
            for rep in 0..WARMUPS + LATENCY_RUNS {
                let us = time(0, 1, 1);
                if rep >= WARMUPS {
                    latency.push(us);
                }
            }
            let reference = median(&mut samples[0].clone());
            eprintln!("{chain}:");
            for (k, &m) in modes.iter().enumerate() {
                let us = median(&mut samples[k]);
                eprintln!(
                    "  {:<34} total {us:9.1} us  {:7.3} us/draw  ratio to 1 {:.3}",
                    NAMES2[m],
                    us / f64::from(DRAWS),
                    us / reference,
                );
            }
            eprintln!(
                "  group latency, one draw of one group (case 1 pipeline), median of {LATENCY_RUNS}: {:.2} us",
                median(&mut latency)
            );
        }
    }
}

// The same draws with arithmetic only: the group's time is a chain of
// dependent float operations, so no memory bandwidth can limit how many
// groups run at once.

/// Chain lengths of the latency table, and the latencies (us) the two timed
/// lengths should come close to.
const CHAINS: [u32; 4] = [250, 1000, 4000, 16000];
const TARGETS: [f64; 2] = [60.0, 15.0];

const RS_ALU: &str = "RootConstants(num32BitConstants=2, b0)";

const TEMPLATE3: &str = r#"
#define RS "@RS@"
cbuffer K : register(b0) { uint base; uint n; };
struct MV { float4 pos : SV_Position; @MEMBERS@ };
struct PI { float4 pos : SV_Position; @MEMBERS@ };
[RootSignature(RS)] [numthreads(@T@, 1, 1)] [outputtopology("triangle")]
void ms(uint t : SV_GroupIndex, uint3 g : SV_GroupID,
        out vertices MV verts[@T@], out indices uint3 tris[@T@]) {
    SetMeshOutputCounts(@T@, @T@);
    // Groups of fewer threads fill the rows of the same 16x8 cluster.
    uint v = base + g.x;
    uint cluster = v / @K@, sub = v % @K@;
    float x = (float)((t + v) ^ @SALT@u) * 0.001;
    [loop] for (uint i = 0; i < n; i++) x = mad(x, 1.0001, 0.0001 * (float)(i & 7u));
    float f = frac(x), f2 = frac(x * 0.37);
    uint c = (cluster + 1) * 0x9E3779B1u; c ^= c >> 15; c *= 0x2C1B3C6Du; c ^= c >> 13;
    uint c2 = c * 0x85EBCA6Bu; c2 ^= c2 >> 16;
    float2 origin = float2((float)((c & 0xFFFF) % 244), (float)((c2 & 0xFFFF) % 250));
    uint col = t & 15, row = (t >> 4) + sub * @ROWS@;
    float2 px = origin + float2(col, row) * 0.7;
    float2 ndc = float2(px.x / 128.0 - 1.0, 1.0 - px.y / 128.0) + (f - 0.5) * 0.0005;
    verts[t].pos = float4(ndc, 0.5, 1);
    @WRITES@
    uint right = col < 15 ? t + 1 : t - 1;
    uint up = (t >> 4) < @ROWS@ - 1 ? t + 16 : t - 16;
    tris[t] = uint3(t, right, up);
}
[RootSignature(RS)]
float4 ps(PI i) : SV_Target {
    float4 s = float4(0, 0, 0, 0);
    @SUM@
    return s;
}
"#;

/// The shader with `threads` threads (also its vertices and primitives),
/// `attrs` attributes and its own `salt`.
fn source3(threads: u32, attrs: u32, salt: u32) -> String {
    let (mut members, mut writes, mut sum) = (String::new(), String::new(), String::new());
    for i in 0..attrs {
        members += &format!("float4 a{i} : ATTR{i}; ");
        writes += &format!("verts[t].a{i} = float4(f * {}.0, f + {i}.0, f2, (float)t + {i}.0); ", i + 1);
        sum += &format!("s += i.a{i}; ");
    }
    TEMPLATE3
        .replace("@RS@", RS_ALU)
        .replace("@MEMBERS@", &members)
        .replace("@WRITES@", &writes)
        .replace("@SUM@", &sum)
        .replace("@T@", &threads.to_string())
        .replace("@K@", &(128 / threads).to_string())
        .replace("@ROWS@", &(threads / 16).to_string())
        .replace("@SALT@", &salt.to_string())
}

/// The median card us of one draw of one group on `pipe` with a chain of
/// `n` steps, over `LATENCY_RUNS` runs after the warm-ups.
fn latency(time: &mut impl FnMut(&[ID3D12PipelineState], u32, u32, bool, u32) -> f64, pipe: &[ID3D12PipelineState], n: u32) -> f64 {
    let mut v = Vec::new();
    for rep in 0..WARMUPS + LATENCY_RUNS {
        let us = time(pipe, 1, 1, false, n);
        if rep >= WARMUPS {
            v.push(us);
        }
    }
    median(&mut v)
}

/// What one timed case sets up: the pipeline set and how many of it are
/// cycled, groups a draw, draws, whether all of it is one `DispatchMesh`,
/// and whether its own single-group latency divides it (else the
/// reference's).
struct Spec {
    name: &'static str,
    set: usize,
    cycle: usize,
    groups: u32,
    draws: u32,
    one: bool,
    own_latency: bool,
}

const SPECS: [Spec; 8] = [
    Spec { name: "1 reference (one pipeline)", set: 0, cycle: 1, groups: 2, draws: DRAWS, one: false, own_latency: false },
    Spec { name: "2 64 pipelines cycled", set: 0, cycle: PIPELINES, groups: 2, draws: DRAWS, one: false, own_latency: false },
    Spec { name: "3 2 pipelines cycled", set: 0, cycle: 2, groups: 2, draws: DRAWS, one: false, own_latency: false },
    Spec { name: "4 A=1, one pipeline", set: 1, cycle: 1, groups: 2, draws: DRAWS, one: false, own_latency: false },
    Spec { name: "5 T=V=P=32, G=8", set: 2, cycle: 1, groups: 8, draws: DRAWS, one: false, own_latency: true },
    Spec { name: "6 T=V=P=64, G=4", set: 3, cycle: 1, groups: 4, draws: DRAWS, one: false, own_latency: true },
    Spec { name: "7 one DispatchMesh, 1000 groups", set: 0, cycle: 1, groups: 2, draws: DRAWS, one: true, own_latency: false },
    Spec { name: "8 case 1 with G=1, 1000 draws", set: 0, cycle: 1, groups: 1, draws: 2 * DRAWS, one: false, own_latency: false },
];

#[test]
#[ignore = "benchmark; see the module notes"]
fn bench_mesh_alu() {
    let Some(host) = super::host() else {
        eprintln!("no host GPU");
        return;
    };
    let device = &host.device;
    let device2: ID3D12Device2 = device.cast().expect("ID3D12Device2");
    // SAFETY: plain D3D12 object creation and recording with valid
    // descriptions; the objects outlive every list recorded and run below,
    // and each list is waited for before its allocator is reused.
    unsafe {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
        let supported = device
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS7,
                (&raw mut options).cast(),
                size_of_val(&options) as u32,
            )
            .is_ok()
            && options.MeshShaderTier != D3D12_MESH_SHADER_TIER_NOT_SUPPORTED;
        if !supported {
            eprintln!("no mesh shader support");
            return;
        }
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .unwrap();
        let allocator: ID3D12CommandAllocator =
            device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.Close().unwrap();
        let list6: ID3D12GraphicsCommandList6 = list.cast().expect("ID3D12GraphicsCommandList6");
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let event = CreateEventW(None, false, false, None).unwrap();
        let frequency = queue.GetTimestampFrequency().unwrap() as f64;
        let mut submitted = 0u64;
        let mut run = |list: &ID3D12GraphicsCommandList| {
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            submitted += 1;
            queue.Signal(&fence, submitted).unwrap();
            fence.SetEventOnCompletion(submitted, event).unwrap();
            WaitForSingleObject(event, INFINITE);
        };

        let color = committed(
            device,
            D3D12_HEAP_TYPE_DEFAULT,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(SIDE2),
                Height: SIDE2,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        );
        let rtvs: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })
            .unwrap();
        let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
        device.CreateRenderTargetView(&color, None, rtv);
        let stamps: ID3D12QueryHeap = {
            let mut q: Option<ID3D12QueryHeap> = None;
            device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 },
                    &mut q,
                )
                .unwrap();
            q.unwrap()
        };
        let back = committed(device, D3D12_HEAP_TYPE_READBACK, &buffer_desc(16), D3D12_RESOURCE_STATE_COPY_DEST);

        // The pipeline sets: 0 the reference shader (128 threads, 8
        // attributes) in `PIPELINES` copies of distinct code, 1 with one
        // attribute, 2 with 32 threads, 3 with 64 threads. One root
        // signature serves them all (the same text in every shader).
        let (root, sets): (ID3D12RootSignature, Vec<Vec<ID3D12PipelineState>>) = {
            let build = |threads: u32, attrs: u32, salts: &[u32]| -> Result<(Vec<u8>, Vec<Vec<u8>>), String> {
                let ps = dxc(&source3(threads, attrs, 1), "ps", "ps_6_5")?;
                let mut mss = Vec::new();
                for &s in salts {
                    mss.push(dxc(&source3(threads, attrs, s), "ms", "ms_6_5")?);
                }
                Ok((ps, mss))
            };
            let salts: Vec<u32> = (0..PIPELINES as u32).map(|i| 1 + i * 0x1_0001).collect();
            let shapes: [(u32, u32, &[u32]); 4] = [(128, 8, &salts), (128, 1, &[1]), (32, 8, &[1]), (64, 8, &[1])];
            let mut root: Option<ID3D12RootSignature> = None;
            let mut sets = Vec::new();
            for (threads, attrs, salts) in shapes {
                let (ps, mss) = build(threads, attrs, salts).unwrap_or_else(|e| panic!("T={threads} A={attrs}: {e}"));
                let mut psos = Vec::new();
                for ms in &mss {
                    if root.is_none() {
                        root = Some(device.CreateRootSignature(0, ms).expect("root signature"));
                    }
                    psos.push(make_pso(&device2, root.as_ref().unwrap(), ms, &ps).expect("pipeline"));
                }
                sets.push(psos);
            }
            (root.unwrap(), sets)
        };
        eprintln!(
            "mesh alu: {DRAWS} draws into {SIDE2}x{SIDE2}, median of {RUNS} runs after {WARMUPS} warm-ups, \
             cases interleaved; latency is median of {LATENCY_RUNS} runs of one draw of one group"
        );

        // One list: card us between two stamps around `draws` draws of
        // `groups` groups (or one dispatch of all of them), cycling the
        // pipelines of `pipes`, with a chain of `n` steps.
        let mut time = |pipes: &[ID3D12PipelineState], groups: u32, draws: u32, one: bool, n: u32| -> f64 {
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.RSSetViewports(&[D3D12_VIEWPORT {
                Width: SIDE2 as f32,
                Height: SIDE2 as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]);
            list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: SIDE2 as i32, bottom: SIDE2 as i32 }]);
            list.SetGraphicsRootSignature(&root);
            list.SetPipelineState(&pipes[0]);
            list.SetGraphicsRoot32BitConstant(0, 0, 0);
            list.SetGraphicsRoot32BitConstant(0, n, 1);
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            if one {
                list6.DispatchMesh(draws * groups, 1, 1);
            } else {
                for d in 0..draws {
                    if pipes.len() > 1 {
                        list.SetPipelineState(&pipes[d as usize % pipes.len()]);
                    }
                    list.SetGraphicsRoot32BitConstant(0, d * groups, 0);
                    list6.DispatchMesh(groups, 1, 1);
                }
            }
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
            list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
            list.Close().unwrap();
            run(&list);
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let t = std::slice::from_raw_parts(data.cast::<u64>(), 2);
            let us = t[1].saturating_sub(t[0]) as f64 / frequency * 1e6;
            back.Unmap(0, None);
            us
        };

        // The single-group latency of the reference shader for each chain.
        let table: Vec<f64> = CHAINS.iter().map(|&n| latency(&mut time, &sets[0][..1], n)).collect();
        eprintln!("latency of one draw of one group (reference shader):");
        for (n, us) in CHAINS.iter().zip(&table) {
            eprintln!("  N={n:<6} {us:9.2} us");
        }

        for target in TARGETS {
            let k = (0..CHAINS.len())
                .min_by(|&a, &b| (table[a] - target).abs().total_cmp(&(table[b] - target).abs()))
                .unwrap();
            let n = CHAINS[k];
            eprintln!("\nabout {target} us: N={n} (latency {:.2} us)", table[k]);
            let own: Vec<Option<f64>> =
                SPECS.iter().map(|s| s.own_latency.then(|| latency(&mut time, &sets[s.set][..1], n))).collect();
            let mut samples: Vec<Vec<f64>> = vec![Vec::new(); SPECS.len()];
            for rep in 0..WARMUPS + RUNS {
                for (j, s) in SPECS.iter().enumerate() {
                    let us = time(&sets[s.set][..s.cycle], s.groups, s.draws, s.one, n);
                    if rep >= WARMUPS {
                        samples[j].push(us);
                    }
                }
            }
            let totals: Vec<f64> = samples.iter_mut().map(|v| median(v)).collect();
            for (j, s) in SPECS.iter().enumerate() {
                let draws = if s.one { DRAWS } else { s.draws };
                let per_group = totals[j] / f64::from(s.draws * s.groups);
                let lat = own[j].unwrap_or(table[k]);
                let ratio = match j {
                    1 | 2 => format!("  ratio to 1 {:.3}", totals[j] / totals[0]),
                    _ => String::new(),
                };
                eprintln!(
                    "  {:<34} total {:9.1} us  {:7.3} us/draw  {:7.4} us/group  \
                     groups in flight {:7.1} (latency {:.2} us){ratio}",
                    s.name,
                    totals[j],
                    totals[j] / f64::from(draws),
                    per_group,
                    lat / per_group,
                    lat,
                );
            }
        }
    }
}

// The game's shape: nine attributes, groups of about 59 us, and what its
// draws change between them, added one at a time.

/// The target's side, attributes, descriptors of the heap and how many of
/// them a group reads, and the lists of the multi-list case (one more list
/// clears the depth buffer before each timed run).
const GAME_SIDE: u32 = 512;
const GAME_ATTRS: u32 = 9;
const GAME_HEAP_DESCS: u32 = 32;
const GAME_HEAP_READS: u32 = 16;
const GAME_LISTS: usize = 8;
/// The chain length tried first, the latency (us) it is scaled to, and the
/// vertex spacing (pixels) of the small and the 3x3-pixel-triangle shapes.
const GAME_CALIBRATE: u32 = 5500;
const GAME_TARGET_US: f64 = 59.0;
const GAME_SPACING: f32 = 0.7;
const GAME_SPACING_BIG: f32 = 3.9;

const RS4: &str = "RootConstants(num32BitConstants=4, b0), CBV(b1), SRV(t0)";
const RS4_HEAP: &str = "RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED), \
                        RootConstants(num32BitConstants=4, b0), CBV(b1), SRV(t0)";

const TEMPLATE4: &str = r#"
#define RS "@RS@"
cbuffer K : register(b0) { uint base; uint n; uint kdesc; float spacing; };
cbuffer C : register(b1) { uint4 cv; };
ByteAddressBuffer sb : register(t0);
struct MV { float4 pos : SV_Position; @MEMBERS@ };
struct PI { float4 pos : SV_Position; @MEMBERS@ };
struct PI8 { float4 pos : SV_Position; @MEMBERS8@ };
struct PO { float4 c0 : SV_Target0; float4 c1 : SV_Target1; float4 c2 : SV_Target2;
            float4 c3 : SV_Target3; float4 c4 : SV_Target4; float4 c5 : SV_Target5; };
[RootSignature(RS)] [numthreads(128, 1, 1)] [outputtopology("triangle")]
void ms(uint t : SV_GroupIndex, uint3 g : SV_GroupID,
        out vertices MV verts[128], out indices uint3 tris[128]) {
    SetMeshOutputCounts(@OUT@, @OUT@);
    uint v = base + g.x;
    uint seed = cv.x ^ sb.Load(0);
    @HEAP@
    float x = (float)((t + v + seed) ^ @SALT@u) * 0.001;
    [loop] for (uint i = 0; i < n; i++) x = mad(x, 1.0001, 0.0001 * (float)(i & 7u));
    float f = frac(x), f2 = frac(x * 0.37);
    if (t < @OUT@) {
        uint c = (v + 1) * 0x9E3779B1u; c ^= c >> 15; c *= 0x2C1B3C6Du; c ^= c >> 13;
        uint c2 = c * 0x85EBCA6Bu; c2 ^= c2 >> 16;
        uint range = (uint)(@SIDE@ - 16.0 * spacing - 2.0);
        float2 origin = float2((float)((c & 0xFFFF) % range), (float)((c2 & 0xFFFF) % range));
        uint col = t & 15, row = t >> 4;
        float2 px = origin + float2(col, row) * spacing;
        float2 ndc = float2(px.x / (@SIDE@ * 0.5) - 1.0, 1.0 - px.y / (@SIDE@ * 0.5)) + (f - 0.5) * 0.0005;
        verts[t].pos = float4(ndc, 0.5, 1);
        @WRITES@
        uint right = col < 15 ? t + 1 : t - 1;
        uint up = row < @OUT@ / 16 - 1 ? t + 16 : t - 16;
        tris[t] = uint3(t, right, up);
    }
}
[RootSignature(RS)]
float4 ps(PI i) : SV_Target {
    float4 s = float4(0, 0, 0, 0);
    @SUM9@
    return s;
}
[RootSignature(RS)]
PO ps6(PI i) {
    float4 s = float4(0, 0, 0, 0);
    @SUM9@
    PO o;
    o.c0 = s; o.c1 = s * 2.0; o.c2 = s * 3.0; o.c3 = s * 4.0; o.c4 = s * 5.0; o.c5 = s * 6.0;
    return o;
}
[RootSignature(RS)]
PO pse(PI8 i) {
    float4 s = float4(0, 0, 0, 0);
    @SUM8@
    float x = s.x;
    [loop] for (uint k = 0; k < 200; k++) x = mad(x, 1.0001, s.y * 0.0001 * (float)(k & 7u));
    float4 r = float4(x, x * 0.5, s.z, s.w);
    PO o;
    o.c0 = r; o.c1 = r * 2.0; o.c2 = r * 3.0; o.c3 = r * 4.0; o.c4 = r * 5.0; o.c5 = r * 6.0;
    return o;
}
"#;

/// The text of every shader of one pipeline: `heap` reads
/// `GAME_HEAP_READS` descriptors of the bound heap in the mesh shader and
/// uses the heap root signature, `salt` makes the code its own, `out` is
/// the output count set (the declared arrays stay 128).
fn source4(heap: bool, salt: u32, out: u32) -> String {
    let (mut members, mut members8, mut writes) = (String::new(), String::new(), String::new());
    let (mut sum9, mut sum8) = (String::new(), String::new());
    for i in 0..GAME_ATTRS {
        members += &format!("float4 a{i} : ATTR{i}; ");
        writes += &format!("verts[t].a{i} = float4(f * {}.0, f + {i}.0, f2, (float)t + {i}.0); ", i + 1);
        sum9 += &format!("s += i.a{i}; ");
        if i < 8 {
            members8 += &format!("float4 a{i} : ATTR{i}; ");
            sum8 += &format!("s += i.a{i}; ");
        }
    }
    let heap_code = if heap {
        format!(
            "[unroll] for (uint k = 0; k < {GAME_HEAP_READS}; k++) {{ \
             ByteAddressBuffer hb = ResourceDescriptorHeap[(kdesc + k) & {}u]; \
             seed ^= hb.Load(((t + k * 7u) & 2047u) << 2); }}",
            GAME_HEAP_DESCS - 1
        )
    } else {
        String::new()
    };
    TEMPLATE4
        .replace("@RS@", if heap { RS4_HEAP } else { RS4 })
        .replace("@MEMBERS8@", &members8)
        .replace("@MEMBERS@", &members)
        .replace("@WRITES@", &writes)
        .replace("@SUM9@", &sum9)
        .replace("@SUM8@", &sum8)
        .replace("@HEAP@", &heap_code)
        .replace("@OUT@", &out.to_string())
        .replace("@SALT@", &salt.to_string())
        .replace("@SIDE@", &format!("{GAME_SIDE}.0"))
}

/// The mesh shaders of `salts`, one per pipeline.
fn ms_all(salts: &[u32], heap: bool, out: u32, target: &str) -> Result<Vec<Vec<u8>>, String> {
    salts.iter().map(|&s| dxc(&source4(heap, s, out), "ms", target)).collect()
}

/// A mesh pipeline of `rts` RGBA16F targets (and a D32 depth buffer, test
/// less-or-equal with writes, when `depth`).
fn make_pso4(
    device: &ID3D12Device2,
    root: &ID3D12RootSignature,
    ms: &[u8],
    ps: &[u8],
    rts: u32,
    depth: bool,
) -> Result<ID3D12PipelineState, String> {
    let mut blend = D3D12_BLEND_DESC::default();
    blend.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
    let mut targets = D3D12_RT_FORMAT_ARRAY::default();
    targets.NumRenderTargets = rts;
    for k in 0..rts as usize {
        targets.RTFormats[k] = windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT;
    }
    let mut stream = Stream {
        root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
        ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, bytecode(ps)),
        blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, blend),
        mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, u32::MAX),
        raster: Sub(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER,
            D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
        ),
        depth: Sub(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL,
            D3D12_DEPTH_STENCIL_DESC {
                DepthEnable: depth.into(),
                DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                DepthFunc: D3D12_COMPARISON_FUNC_LESS_EQUAL,
                ..Default::default()
            },
        ),
        targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, targets),
        dsv: Sub(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT,
            if depth { DXGI_FORMAT_D32_FLOAT } else { DXGI_FORMAT_UNKNOWN },
        ),
        samples: Sub(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC,
            DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ),
        ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, bytecode(ms)),
    };
    let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: size_of::<Stream>(),
        pPipelineStateSubobjectStream: (&raw mut stream).cast(),
    };
    // SAFETY: the stream points at bytecode and a root signature that
    // outlive the call.
    unsafe { device.CreatePipelineState(&desc) }.map_err(|e| format!("pipeline: {e}"))
}

/// A set of pipelines of one kind: its root signature (0 plain, 1 heap),
/// targets, depth, vertex spacing, and the pipelines (distinct code).
struct Set4 {
    root: usize,
    rts: u32,
    depth: bool,
    spacing: f32,
    pipes: Vec<ID3D12PipelineState>,
}

/// One timed case: the set, the pipelines cycled (`cycle`, switched every
/// `every` draws; a case that switches also sets a root CBV and SRV each
/// draw), whether each draw sets a root CBV and SRV address, whether two UAV
/// barriers follow every tenth draw, the lists the draws are split over, the
/// groups of each draw, and the draws.
struct Shape4 {
    name: &'static str,
    set: usize,
    cycle: usize,
    every: u32,
    cbv: bool,
    barriers: bool,
    lists: usize,
    groups: u32,
    draws: u32,
}

/// The median card us of one draw of one group of `sh` with a chain of `n`.
fn latency4(time: &mut impl FnMut(&Shape4, u32, u32, u32) -> f64, sh: &Shape4, n: u32) -> f64 {
    let mut v = Vec::new();
    for rep in 0..WARMUPS + LATENCY_RUNS {
        let us = time(sh, n, 1, 1);
        if rep >= WARMUPS {
            v.push(us);
        }
    }
    median(&mut v)
}

#[test]
#[ignore = "benchmark; see the module notes"]
fn bench_mesh_game_shape() {
    let Some(host) = super::host() else {
        eprintln!("no host GPU");
        return;
    };
    let device = &host.device;
    let device2: ID3D12Device2 = device.cast().expect("ID3D12Device2");
    // SAFETY: plain D3D12 object creation and recording with valid
    // descriptions; the objects outlive every list recorded and run below,
    // and each list is waited for before its allocator is reused.
    unsafe {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
        let supported = device
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS7,
                (&raw mut options).cast(),
                size_of_val(&options) as u32,
            )
            .is_ok()
            && options.MeshShaderTier != D3D12_MESH_SHADER_TIER_NOT_SUPPORTED;
        if !supported {
            eprintln!("no mesh shader support");
            return;
        }
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .unwrap();
        let allocators: Vec<ID3D12CommandAllocator> = (0..=GAME_LISTS)
            .map(|_| device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap())
            .collect();
        let lists: Vec<ID3D12GraphicsCommandList> = allocators
            .iter()
            .map(|a| {
                let l: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, a, None).unwrap();
                l.Close().unwrap();
                l
            })
            .collect();
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let event = CreateEventW(None, false, false, None).unwrap();
        let frequency = queue.GetTimestampFrequency().unwrap() as f64;
        let mut submitted = 0u64;
        let mut run = |ls: &[ID3D12GraphicsCommandList]| {
            let all: Vec<Option<ID3D12CommandList>> =
                ls.iter().map(|l| Some(l.cast::<ID3D12CommandList>().unwrap())).collect();
            queue.ExecuteCommandLists(&all);
            submitted += 1;
            queue.Signal(&fence, submitted).unwrap();
            fence.SetEventOnCompletion(submitted, event).unwrap();
            WaitForSingleObject(event, INFINITE);
        };

        // The shaders. A failure leaves its set out, and the cases of it.
        let salts: Vec<u32> = (0..PIPELINES as u32).map(|i| 1 + i * 0x1_0001).collect();
        let plain = source4(false, 1, 128);
        let ps_base = dxc(&plain, "ps", "ps_6_5");
        let ps_six = dxc(&plain, "ps6", "ps_6_5");
        let ps_heavy = dxc(&plain, "pse", "ps_6_5");
        let ms_main = ms_all(&salts, false, 128, "ms_6_5");
        let ms_j = ms_all(&salts, false, 64, "ms_6_5");
        let ms_f = ms_all(&salts, true, 128, "ms_6_6");
        let ps_six_f = dxc(&source4(true, 1, 128), "ps6", "ps_6_6");
        for (what, r) in [("ps", &ps_base), ("ps6", &ps_six), ("pse", &ps_heavy), ("ps6 heap", &ps_six_f)] {
            if let Err(e) = r {
                eprintln!("shader {what}: {e}");
            }
        }
        for (what, r) in [("ms", &ms_main), ("ms J", &ms_j), ("ms F", &ms_f)] {
            if let Err(e) = r {
                eprintln!("shader {what}: {e}");
            }
        }
        let root_of = |ms: &Result<Vec<Vec<u8>>, String>| -> Option<ID3D12RootSignature> {
            let code = ms.as_ref().ok()?.first()?;
            device.CreateRootSignature(0, code).map_err(|e| eprintln!("root signature: {e}")).ok()
        };
        let roots = [root_of(&ms_main), root_of(&ms_f)];

        let mut sets: Vec<Option<Set4>> = Vec::new();
        let mut make = |name: &str,
                        root: usize,
                        rts: u32,
                        depth: bool,
                        spacing: f32,
                        mss: &Result<Vec<Vec<u8>>, String>,
                        ps: &Result<Vec<u8>, String>| {
            let built = (|| -> Result<Set4, String> {
                let mss = mss.as_ref().map_err(|e| e.clone())?;
                let ps = ps.as_ref().map_err(|e| e.clone())?;
                let sig = roots[root].as_ref().ok_or_else(|| "no root signature".to_owned())?;
                let pipes = mss
                    .iter()
                    .map(|ms| make_pso4(&device2, sig, ms, ps, rts, depth))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Set4 { root, rts, depth, spacing, pipes })
            })();
            match built {
                Ok(s) => sets.push(Some(s)),
                Err(e) => {
                    eprintln!("set {name}: not built: {e}");
                    sets.push(None);
                }
            }
        };
        make("base", 0, 1, false, GAME_SPACING, &ms_main, &ps_base);
        make("D", 0, 6, true, GAME_SPACING, &ms_main, &ps_six);
        make("E", 0, 6, true, GAME_SPACING_BIG, &ms_main, &ps_heavy);
        make("F", 1, 6, true, GAME_SPACING, &ms_f, &ps_six_f);
        make("J", 0, 6, true, GAME_SPACING, &ms_j, &ps_six);

        // The cases. Switching cases set the root CBV and SRV on every draw.
        let case = |name, set, cycle, every, cbv, barriers, lists, groups, draws| Shape4 {
            name,
            set,
            cycle,
            every,
            cbv,
            barriers,
            lists,
            groups,
            draws,
        };
        let shapes: Vec<Shape4> = vec![
            case("A  base", 0, 1, 0, false, false, 1, 2, DRAWS),
            case("B  A + root CBV, SRV per draw", 0, 1, 0, true, false, 1, 2, DRAWS),
            case("C  B + 64 pipelines, every 4", 0, PIPELINES, 4, true, false, 1, 2, DRAWS),
            case("D  C + 6 RGBA16F + D32", 1, PIPELINES, 4, true, false, 1, 2, DRAWS),
            case("E  D + heavy PS, 3.9 px", 2, PIPELINES, 4, true, false, 1, 2, DRAWS),
            case("F  D + 16 heap reads", 3, PIPELINES, 4, true, false, 1, 2, DRAWS),
            case("G1 C with 8 pipelines", 0, 8, 4, true, false, 1, 2, DRAWS),
            case("G2 C, switch every draw (64)", 0, PIPELINES, 1, true, false, 1, 2, DRAWS),
            case("G3 8 pipelines, every draw", 0, 8, 1, true, false, 1, 2, DRAWS),
            case("H  A + 2 UAV barriers per 10", 0, 1, 0, false, true, 1, 2, DRAWS),
            case("I  A in 8 lists", 0, 1, 0, false, false, GAME_LISTS, 2, DRAWS),
            case("J  D, counts 64 (declared 128)", 4, PIPELINES, 4, true, false, 1, 2, DRAWS),
            case("K1 A, G=1, 500 draws", 0, 1, 0, false, false, 1, 1, DRAWS),
            case("K1b A, G=1, 1000 draws", 0, 1, 0, false, false, 1, 1, 2 * DRAWS),
            case("K2 A, G=2, 500 draws", 0, 1, 0, false, false, 1, 2, DRAWS),
            case("K4 A, G=4, 250 draws", 0, 1, 0, false, false, 1, 4, DRAWS / 2),
            case("K16 A, G=16, 64 draws", 0, 1, 0, false, false, 1, 16, 64),
        ];
        let shapes: Vec<Shape4> = shapes
            .into_iter()
            .filter(|s| {
                let ok = sets[s.set].is_some();
                if !ok {
                    eprintln!("case {}: skipped, its set was not built", s.name);
                }
                ok
            })
            .collect();
        if shapes.is_empty() || sets[0].is_none() {
            eprintln!("no base set, nothing to time");
            return;
        }

        // Buffers: the draws' argument records (one buffer for each group
        // count) and small default-heap buffers for the root CBV, root SRV
        // and the heap's raw views.
        let group_counts = [1u32, 2, 4, 16];
        let records = 2 * DRAWS as usize;
        let mut ups = Vec::new();
        let mut arg_buffers: Vec<(u32, ID3D12Resource)> = Vec::new();
        for &g in &group_counts {
            let bytes = records as u64 * 12;
            let up = committed(device, D3D12_HEAP_TYPE_UPLOAD, &buffer_desc(bytes), D3D12_RESOURCE_STATE_GENERIC_READ);
            let mut data = std::ptr::null_mut();
            up.Map(0, None, Some(&mut data)).unwrap();
            for r in std::slice::from_raw_parts_mut(data.cast::<u32>(), records * 3).chunks_mut(3) {
                r.copy_from_slice(&[g, 1, 1]);
            }
            up.Unmap(0, None);
            let args = committed(device, D3D12_HEAP_TYPE_DEFAULT, &buffer_desc(bytes), D3D12_RESOURCE_STATE_COPY_DEST);
            arg_buffers.push((g, args));
            ups.push(up);
        }
        let small = || committed(device, D3D12_HEAP_TYPE_DEFAULT, &buffer_desc(8192), D3D12_RESOURCE_STATE_GENERIC_READ);
        let (cbv_buf, srv_buf) = (small(), small());
        allocators[0].Reset().unwrap();
        lists[0].Reset(&allocators[0], None).unwrap();
        for ((_, args), up) in arg_buffers.iter().zip(&ups) {
            lists[0].CopyResource(args, up);
        }
        let to_args: Vec<_> = arg_buffers
            .iter()
            .map(|(_, a)| transition(a, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT))
            .collect();
        lists[0].ResourceBarrier(&to_args);
        lists[0].Close().unwrap();
        run(&lists[..1]);
        drop(ups);
        let (cbv_gpu, srv_gpu) = (cbv_buf.GetGPUVirtualAddress(), srv_buf.GetGPUVirtualAddress());

        let signature: ID3D12CommandSignature = {
            let arg = D3D12_INDIRECT_ARGUMENT_DESC {
                Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH,
                ..Default::default()
            };
            let desc = D3D12_COMMAND_SIGNATURE_DESC {
                ByteStride: 12,
                NumArgumentDescs: 1,
                pArgumentDescs: &arg,
                NodeMask: 0,
            };
            let mut sig: Option<ID3D12CommandSignature> = None;
            device.CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut sig).unwrap();
            sig.unwrap()
        };

        // The heap: raw views of the SRV buffer.
        let dheap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: GAME_HEAP_DESCS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                ..Default::default()
            })
            .unwrap();
        let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let first = dheap.GetCPUDescriptorHandleForHeapStart();
        for k in 0..GAME_HEAP_DESCS as usize {
            device.CreateShaderResourceView(
                &srv_buf,
                Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: 0,
                            NumElements: 8192 / 4,
                            StructureByteStride: 0,
                            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        },
                    },
                }),
                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: first.ptr + k * step },
            );
        }

        // Six RGBA16F targets and a D32 depth buffer (the one-target cases
        // use the first target alone).
        let tex = |format, flags, state| {
            committed(
                device,
                D3D12_HEAP_TYPE_DEFAULT,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: u64::from(GAME_SIDE),
                    Height: GAME_SIDE,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Flags: flags,
                    ..Default::default()
                },
                state,
            )
        };
        let colors: Vec<ID3D12Resource> = (0..6)
            .map(|_| {
                tex(
                    windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT,
                    D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                )
            })
            .collect();
        let depth = tex(
            DXGI_FORMAT_D32_FLOAT,
            D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
            D3D12_RESOURCE_STATE_DEPTH_WRITE,
        );
        let rtvs: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 6,
                ..Default::default()
            })
            .unwrap();
        let dsvs: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
                NumDescriptors: 1,
                ..Default::default()
            })
            .unwrap();
        let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
        let rtv_step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
        for (k, c) in colors.iter().enumerate() {
            device.CreateRenderTargetView(c, None, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: rtv.ptr + k * rtv_step });
        }
        let dsv = dsvs.GetCPUDescriptorHandleForHeapStart();
        device.CreateDepthStencilView(&depth, None, dsv);

        let stamps: ID3D12QueryHeap = {
            let mut q: Option<ID3D12QueryHeap> = None;
            device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 },
                    &mut q,
                )
                .unwrap();
            q.unwrap()
        };
        let back = committed(device, D3D12_HEAP_TYPE_READBACK, &buffer_desc(16), D3D12_RESOURCE_STATE_COPY_DEST);

        // One timed run: card us between two stamps around `draws` draws of
        // `groups` groups, set up as `sh` says, with a chain of `n` steps.
        let mut time = |sh: &Shape4, n: u32, draws: u32, groups: u32| -> f64 {
            let set = sets[sh.set].as_ref().unwrap();
            let root = roots[set.root].as_ref().unwrap();
            let args = &arg_buffers.iter().find(|(g, _)| *g == groups).unwrap().1;
            if set.depth {
                allocators[GAME_LISTS].Reset().unwrap();
                lists[GAME_LISTS].Reset(&allocators[GAME_LISTS], None).unwrap();
                lists[GAME_LISTS].ClearDepthStencilView(dsv, D3D12_CLEAR_FLAG_DEPTH, 1.0, 0, None);
                lists[GAME_LISTS].Close().unwrap();
                run(&lists[GAME_LISTS..]);
            }
            let pipe_of = |d: u32| -> usize {
                if sh.cycle <= 1 { 0 } else { (d / sh.every) as usize % sh.cycle }
            };
            let nl = sh.lists;
            let per = draws.div_ceil(nl as u32);
            let spacing = set.spacing.to_bits();
            for li in 0..nl {
                allocators[li].Reset().unwrap();
                let list = &lists[li];
                list.Reset(&allocators[li], None).unwrap();
                let (d0, d1) = (li as u32 * per, ((li as u32 + 1) * per).min(draws));
                if set.rts == 1 {
                    list.OMSetRenderTargets(1, Some(&rtv), false, None);
                } else {
                    list.OMSetRenderTargets(6, Some(&rtv), true, Some(&dsv));
                }
                list.RSSetViewports(&[D3D12_VIEWPORT {
                    Width: GAME_SIDE as f32,
                    Height: GAME_SIDE as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]);
                list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: GAME_SIDE as i32, bottom: GAME_SIDE as i32 }]);
                if set.root == 1 {
                    list.SetDescriptorHeaps(&[Some(dheap.clone())]);
                }
                list.SetGraphicsRootSignature(root);
                list.SetPipelineState(&set.pipes[pipe_of(d0)]);
                list.SetGraphicsRoot32BitConstant(0, d0 * groups, 0);
                list.SetGraphicsRoot32BitConstant(0, n, 1);
                list.SetGraphicsRoot32BitConstant(0, 0, 2);
                list.SetGraphicsRoot32BitConstant(0, spacing, 3);
                list.SetGraphicsRootConstantBufferView(1, cbv_gpu);
                list.SetGraphicsRootShaderResourceView(2, srv_gpu);
                if li == 0 {
                    list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                }
                for d in d0..d1 {
                    if sh.barriers && d % 10 == 0 && d > 0 {
                        for _ in 0..2 {
                            list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                                ..Default::default()
                            }]);
                        }
                    }
                    if sh.cycle > 1 && d > d0 && d % sh.every == 0 {
                        // Switching sets the root signature again, so the
                        // constants that stay are set again after it.
                        list.SetGraphicsRootSignature(root);
                        list.SetPipelineState(&set.pipes[pipe_of(d)]);
                        list.SetGraphicsRoot32BitConstant(0, n, 1);
                        list.SetGraphicsRoot32BitConstant(0, spacing, 3);
                    }
                    list.SetGraphicsRoot32BitConstant(0, d * groups, 0);
                    if set.root == 1 {
                        list.SetGraphicsRoot32BitConstant(0, (d * 5) % GAME_HEAP_DESCS, 2);
                    }
                    if sh.cbv {
                        let off = 256 * u64::from(d % 16);
                        list.SetGraphicsRootConstantBufferView(1, cbv_gpu + off);
                        list.SetGraphicsRootShaderResourceView(2, srv_gpu + off);
                    }
                    list.ExecuteIndirect(&signature, 1, args, u64::from(d) * 12, None, 0);
                }
                if li + 1 == nl {
                    list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                    list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
                }
                list.Close().unwrap();
            }
            run(&lists[..nl]);
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let t = std::slice::from_raw_parts(data.cast::<u64>(), 2);
            let us = t[1].saturating_sub(t[0]) as f64 / frequency * 1e6;
            back.Unmap(0, None);
            us
        };

        // The chain: N=5500 first, scaled once to about 59 us (a second
        // step through the two measured points only if that missed by more
        // than 10 %).
        let reference = &shapes[0];
        let l1 = latency4(&mut time, reference, GAME_CALIBRATE);
        eprintln!("calibration: N={GAME_CALIBRATE} latency {l1:.2} us");
        let mut n = ((f64::from(GAME_CALIBRATE) * GAME_TARGET_US / l1).round() as u32).max(1);
        let mut lat = latency4(&mut time, reference, n);
        eprintln!("calibration: N={n} latency {lat:.2} us");
        if (lat / GAME_TARGET_US - 1.0).abs() > 0.10 && n != GAME_CALIBRATE {
            let slope = (lat - l1) / (f64::from(n) - f64::from(GAME_CALIBRATE));
            if slope > 0.0 {
                n = (f64::from(GAME_CALIBRATE) + (GAME_TARGET_US - l1) / slope).round().max(1.0) as u32;
                lat = latency4(&mut time, reference, n);
                eprintln!("calibration: second step through both points, N={n} latency {lat:.2} us");
            }
        }
        eprintln!(
            "mesh game shape: N={n}, one group (case A shaders, one draw of one group) latency {lat:.2} us; \
             {GAME_ATTRS} attributes, 128 threads, {GAME_SIDE}x{GAME_SIDE} targets, median of {RUNS} runs after \
             {WARMUPS} warm-ups, cases interleaved"
        );
        if let Some(k) = shapes.iter().position(|s| s.set == 2) {
            let e = latency4(&mut time, &shapes[k], n);
            eprintln!("latency of one draw of one group, case E shaders (6 targets, depth, heavy PS): {e:.2} us");
        }

        let mut samples: Vec<Vec<f64>> = vec![Vec::new(); shapes.len()];
        for rep in 0..WARMUPS + RUNS {
            for (j, s) in shapes.iter().enumerate() {
                let us = time(s, n, s.draws, s.groups);
                if rep >= WARMUPS {
                    samples[j].push(us);
                }
            }
        }
        for (j, s) in shapes.iter().enumerate() {
            let us = median(&mut samples[j]);
            let per_group = us / f64::from(s.draws * s.groups);
            eprintln!(
                "  {:<34} {:4} draws x {:2} groups  total {us:9.1} us  {:7.3} us/draw  {per_group:7.4} us/group  \
                 groups in flight {:6.1}",
                s.name,
                s.draws,
                s.groups,
                us / f64::from(s.draws),
                lat / per_group,
            );
        }
    }
}
