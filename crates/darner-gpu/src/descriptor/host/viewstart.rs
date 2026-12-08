//! The 16-byte alignment of a D3D12 raw buffer view can put its beginning
//! before the logical start. The stride word records the difference for
//! translated shaders. The descriptor stays on the original host buffer.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use darner_shader::emit::view_start_remainder;

static VIEWS: [[AtomicU64; 5]; 2] = [const { [const { AtomicU64::new(0) }; 5] }; 2];
pub(super) static REWRITTEN: AtomicU64 = AtomicU64::new(0);

pub(super) fn fits(start: u64, bytes: u64, stride: u32, width: u64) -> bool {
    let prefix = start & 15;
    bytes > 0 && stride.is_multiple_of(4) && prefix.is_multiple_of(4)
        && bytes.checked_add(prefix).is_some_and(|n| n <= u64::from(darner_shader::emit::VIEW_START_OUTSIDE))
        && start.checked_add(bytes).is_some_and(|end| end <= width)
}

/// Where a structured buffer view lies, as its description says: `offset` is
/// where the buffer's first byte is in its host copy, `first` and `count` count
/// elements of `stride` bytes, and `width` is the host copy's size in bytes.
pub(super) struct Geometry {
    pub(super) offset: u64,
    pub(super) first: u64,
    pub(super) count: u32,
    pub(super) stride: u32,
    pub(super) width: u64,
}

pub(super) fn window(view: Geometry, write: bool, carries_bias: bool, writable: bool) -> Option<(u64, u32, u32)> {
    let Geometry { offset, first, count, stride, width } = view;
    let start = first.checked_mul(u64::from(stride))?.checked_add(offset)?;
    let bias = (start & 15) as u32;
    if bias == 0 {
        return None;
    }
    let counts = &VIEWS[usize::from(write)];
    let bytes = u64::from(count) * u64::from(stride);
    let widened = bytes + u64::from(bias);
    let reason = if !view_start_remainder() {
        1
    } else if !carries_bias {
        2
    } else if !writable || !fits(start, bytes, stride, width)
    {
        3 + usize::from(!writable)
    } else {
        0
    };
    counts[reason].fetch_add(1, Relaxed);
    (reason == 0).then_some(((start & !15) / 4, (widened / 4) as u32, bias))
}

pub(in crate::descriptor) fn line(frames: f64) {
    static FAST: std::sync::Once = std::sync::Once::new();
    if view_start_remainder() && darner_shader::emit::view_start_fast() {
        FAST.call_once(|| tracing::info!(
            "DARNER_VIEW_START_FAST=1: views that start early add their remainder without a size query or check (the descriptor's bounds stop accesses past the end)"
        ));
    }
    let rewritten = REWRITTEN.swap(0, Relaxed);
    let counts = VIEWS.each_ref().map(|kind| kind.each_ref().map(|n| n.swap(0, Relaxed)));
    if rewritten == 0 && counts.iter().flatten().all(|&n| n == 0) {
        return;
    }
    let rates = |kind: [u64; 5]| (kind.iter().sum::<u64>() as f64 / frames, kind.map(|n| n as f64 / frames));
    let [(seen_read, [read, read_off, read_meta, read_range, read_backing]),
        (seen_write, [write, write_off, write_meta, write_range, write_backing])] = counts.map(rates);
    tracing::info!(
        "unaligned structured views per frame: SRV {seen_read:.1} seen, {read:.1} with remainder, {read_off:.1} disabled, {read_meta:.1} without metadata, {read_range:.1} invalid range, {read_backing:.1} read-only backing; UAV {seen_write:.1} seen, {write:.1} with remainder, {write_off:.1} disabled, {write_meta:.1} without metadata, {write_range:.1} invalid range, {write_backing:.1} read-only backing; {:.1} persistent slot remainder changes",
        rewritten as f64 / frames
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{compile, transition};
    use crate::indirect::tests::WarpHarness;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS;
    use windows::core::s;

    #[test]
    fn unaligned_view_reads_each_copy_in_submission_order() {
        if !view_start_remainder() { return; }
        let (first, count, bias) = window(Geometry { offset: 0, first: 1, count: 1, stride: 24, width: 64 }, false, true, true).expect("widened test view");
        let Some(mut harness) = WarpHarness::new() else { return };
        const CODE: &str = r#"
#define RS "RootConstants(num32BitConstants=2,b0),DescriptorTable(SRV(t0)),UAV(u0),UAV(u1)"
cbuffer args : register(b0) { uint action; uint bias; };
ByteAddressBuffer view : register(t0);
RWByteAddressBuffer source : register(u0);
RWByteAddressBuffer output : register(u1);
[RootSignature(RS)]
[numthreads(1,1,1)]
void main() {
    if (action == 0) source.Store(0, 73);
    else output.Store(4 * (action - 1), view.Load(bias));
}
"#;
        let code = compile(CODE, s!("main"), s!("cs_5_1")).expect("ordering shader");
        let src = harness.default_uav(64);
        let target = harness.default_uav(64);
        let (_output, output, output_gpu) = harness.shared_buffer(64);
        let (upload, data, _) = harness.upload_buffer(64);
        // SAFETY: all bindings and mapped words belong to the harness.
        unsafe {
            data.cast::<u32>().write(88);
            data.cast::<u32>().add(1).write(99);
            let root: ID3D12RootSignature = harness.device.CreateRootSignature(0, &code).unwrap();
            let pso: ID3D12PipelineState = harness.device.CreateComputePipelineState(
                &D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                },
            ).unwrap();
            let heap: ID3D12DescriptorHeap = harness.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                ..Default::default()
            }).unwrap();
            let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Buffer: D3D12_BUFFER_SRV {
                    FirstElement: first, NumElements: count, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                } },
            };
            harness.device.CreateShaderResourceView(&target, Some(&desc), heap.GetCPUDescriptorHandleForHeapStart());
            let list = &harness.list;
            list.SetPipelineState(&pso);
            list.SetDescriptorHeaps(&[Some(heap.clone())]);
            list.SetComputeRootSignature(&root);
            list.SetComputeRootDescriptorTable(1, heap.GetGPUDescriptorHandleForHeapStart());
            list.SetComputeRootUnorderedAccessView(2, src.GetGPUVirtualAddress());
            list.SetComputeRootUnorderedAccessView(3, output_gpu);
            list.ResourceBarrier(&[transition(&src, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            let dispatch = |action| {
                let args = [action, bias];
                list.SetComputeRoot32BitConstants(0, 2, args.as_ptr().cast(), 0);
                list.Dispatch(1, 1, 1);
            };
            dispatch(0);
            list.ResourceBarrier(&[transition(&src, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            let mut state = D3D12_RESOURCE_STATE_COMMON;
            for (action, source, offset) in [(1, &src, 0), (2, &upload, 0), (3, &upload, 4)] {
                list.ResourceBarrier(&[transition(&target, state, D3D12_RESOURCE_STATE_COPY_DEST)]);
                list.CopyBufferRegion(&target, 24, source, offset, 4);
                state = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
                list.ResourceBarrier(&[transition(&target, D3D12_RESOURCE_STATE_COPY_DEST, state)]);
                dispatch(action);
            }
            // Keep descriptors and backing resources alive through completion.
            harness.submit_and_wait();
            let got = std::array::from_fn(|i| output.cast::<u32>().add(i).read_volatile());
            assert_eq!(got, [73, 88, 99]);
        }
    }
}
