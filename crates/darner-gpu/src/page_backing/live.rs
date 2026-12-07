//! Bounded comparison of private tiled buffers with a live XMem snapshot.

use super::{BASE, LENGTH, PAGE, STEP_TILES, plan};
use crate::host::{Host, transition};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Interface;

const CPU_BASE: usize = 0x1_8027_0000;
const STRIDE: usize = STEP_TILES * PAGE;
const MAX_ATTEMPTS: usize = 64;
const RECENT_LIMIT: usize = 2048;

type Views = crate::poolcensus::Views;

static ENABLED: OnceLock<bool> = OnceLock::new();
static ALIAS_COUNT: AtomicU64 = AtomicU64::new(0);
static RECENT: Mutex<VecDeque<usize>> = Mutex::new(VecDeque::new());
static WRITES: Mutex<VecDeque<(usize, usize, usize)>> = Mutex::new(VecDeque::new());

pub(super) fn enabled() -> bool {
    *ENABLED.get_or_init(|| crate::asked_for!("DARNER_PAGE_BACKING_COMPARE"))
}

pub(super) fn note_write(section: usize, first: usize, count: usize) {
    if let Ok(mut writes) = WRITES.try_lock() {
        if writes.len() == RECENT_LIMIT {
            writes.pop_front();
        }
        writes.push_back((section, first, first + count));
    }
}

pub(super) fn note_alias(address: usize) {
    if !enabled() {
        return;
    }
    ALIAS_COUNT.fetch_add(1, Relaxed);
    // The title thread never waits for the diagnostic worker.
    if let Ok(mut recent) = RECENT.try_lock() {
        if recent.len() == RECENT_LIMIT {
            recent.pop_front();
        }
        recent.push_back(address);
    }
}

fn page_at(views: &Views, address: usize) -> Option<(usize, usize)> {
    let end = views.partition_point(|view| view.0 <= address);
    let &(at, len, section, first) = views.get(end.checked_sub(1)?)?;
    (address + PAGE <= at + len).then(|| (section, first + (address - at) / PAGE))
}

fn stream_destinations(views: &Views, writes: Vec<(usize, usize, usize)>) -> Vec<usize> {
    let mut by_section: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
    for (section, first, end) in writes {
        by_section.entry(section).or_default().push((first, end));
    }
    let mut addresses = Vec::new();
    for &(at, len, section, first) in views {
        let start = at.max(BASE + STRIDE);
        let end = (at + len).min(BASE + LENGTH - STRIDE);
        if start >= end {
            continue;
        }
        let Some(ranges) = by_section.get(&section) else {
            continue;
        };
        let lo = first + (start - at) / PAGE;
        let hi = first + (end - at) / PAGE;
        addresses.extend(ranges.iter().filter_map(|&(a, b)| {
            let page = a.max(lo);
            (page < b.min(hi)).then(|| at + (page - first) * PAGE)
        }));
    }
    addresses.sort_unstable();
    addresses.dedup();
    addresses
}

/// An owned sample; no XMem pointer or section is used by queued GPU work.
#[derive(PartialEq, Eq)]
struct Sample {
    gpu_at: usize,
    key: (usize, usize),
    bytes: Vec<u8>,
}

fn sample(views: &Views, preferred: impl IntoIterator<Item = usize>) -> Option<Sample> {
    let mut cpu_pages = HashMap::new();
    for &(at, len, section, first) in views {
        for addr in (at.max(CPU_BASE)..(at + len).min(CPU_BASE + LENGTH)).step_by(PAGE) {
            cpu_pages.insert((section, first + (addr - at) / PAGE), addr);
        }
    }
    let mut tried = 0;
    let mut bytes = vec![0; PAGE];
    let mut reference = vec![0; PAGE];
    let candidates = views.iter().flat_map(|&(at, len, _, _)| {
        (at.max(BASE + STRIDE)..(at + len).min(BASE + LENGTH - STRIDE)).step_by(PAGE)
    });
    for gpu_at in preferred.into_iter().chain(candidates) {
        let Some(key) = page_at(views, gpu_at) else {
            continue;
        };
        let Some(&cpu_at) = cpu_pages.get(&key) else {
            continue;
        };
        if tried >= MAX_ATTEMPTS {
            return None;
        }
        tried += 1;
        if !crate::host::read_into(cpu_at as *const u8, &mut bytes)
            || !bytes.iter().any(|&byte| byte != 0)
            || !crate::host::read_into(gpu_at as *const u8, &mut reference)
            || bytes != reference
        {
            continue;
        }
        let current = crate::poolcensus::physical_views()?;
        if page_at(&current, cpu_at) == Some(key) && page_at(&current, gpu_at) == Some(key) {
            return Some(Sample { gpu_at, key, bytes });
        }
    }
    None
}

struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns the event.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct Probe {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    event: Event,
    heap: ID3D12Heap,
    windows: [ID3D12Resource; 2],
    upload: ID3D12Resource,
    upload_ptr: *mut u8,
    readback: ID3D12Resource,
    ticket: u64,
    pending: bool,
    active_tile: u32,
}

impl Probe {
    fn new(host: &Host) -> windows::core::Result<Self> {
        let device = &host.device;
        // SAFETY: all allocations and COM output pointers belong to the probe.
        unsafe {
            let queue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default())?;
            let allocator: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            list.Close()?;
            let fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let event = Event(CreateEventW(None, false, false, None)?);
            let mut heap = None;
            device.CreateHeap(
                &D3D12_HEAP_DESC {
                    SizeInBytes: (2 * PAGE) as u64,
                    Properties: D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    },
                    Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
                    ..Default::default()
                },
                &mut heap,
            )?;
            let heap = heap.ok_or_else(windows::core::Error::empty)?;
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: (2 * STRIDE) as u64,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let window = || -> windows::core::Result<ID3D12Resource> {
                let mut buffer = None;
                device.CreateReservedResource(
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )?;
                buffer.ok_or_else(windows::core::Error::empty)
            };
            let windows = [window()?, window()?];
            let (upload, upload_ptr) = host
                .upload_buffer_own(PAGE as u64)
                .ok_or_else(windows::core::Error::empty)?;
            let readback = host
                .read_back_buffer(PAGE as u64)
                .ok_or_else(windows::core::Error::empty)?;
            Ok(Self {
                queue,
                allocator,
                list,
                fence,
                event,
                heap,
                windows,
                upload,
                upload_ptr,
                readback,
                ticket: 0,
                pending: false,
                active_tile: 1,
            })
        }
    }

    fn verify(
        &mut self,
        sample: &Sample,
        rebind: bool,
        upload: bool,
    ) -> windows::core::Result<bool> {
        let (section, page) = sample.key;
        let plan = plan(&[(sample.gpu_at, PAGE, section, page)]);
        let tiles: Vec<_> = plan
            .windows
            .iter()
            .flat_map(|window| window.iter().map(|&(tile, _)| tile))
            .collect();
        let &[left, right] = tiles.as_slice() else {
            return Ok(false);
        };
        let offsets = [left as u64 * PAGE as u64, right as u64 * PAGE as u64];
        let [first, second] = &self.windows;
        let list = &self.list;
        // SAFETY: the previous call completed its fence. The queue only uses
        // private resources and never dereferences a title address.
        unsafe {
            self.allocator.Reset()?;
            list.Reset(&self.allocator, None)?;
            if upload {
                std::ptr::copy_nonoverlapping(sample.bytes.as_ptr(), self.upload_ptr, PAGE);
                crate::barstat::rb(&list,&[
                    crate::alias_rt::aliasing_barrier(first),
                    transition(
                        first,
                        D3D12_RESOURCE_STATE_COMMON,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    ),
                ]);
                list.CopyBufferRegion(first, offsets[0], &self.upload, 0, PAGE as u64);
                crate::barstat::rb(&list,&[transition(
                    first,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COMMON,
                )]);
            }
            crate::barstat::rb(&list,&[
                crate::alias_rt::aliasing_barrier(second),
                transition(
                    second,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                ),
            ]);
            list.CopyBufferRegion(&self.readback, 0, second, offsets[1], PAGE as u64);
            crate::barstat::rb(&list,&[transition(
                second,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_COMMON,
            )]);
            list.Close()?;
            let executable = list.cast::<ID3D12CommandList>()?;
            self.pending = true;
            if rebind {
                self.active_tile ^= 1;
                for (window, tile) in self.windows.iter().zip([left, right]) {
                    let at = D3D12_TILED_RESOURCE_COORDINATE {
                        X: tile as u32,
                        ..Default::default()
                    };
                    let region = D3D12_TILE_REGION_SIZE {
                        NumTiles: 1,
                        ..Default::default()
                    };
                    self.queue.UpdateTileMappings(
                        window,
                        1,
                        Some(&at),
                        Some(&region),
                        &self.heap,
                        1,
                        Some(&D3D12_TILE_RANGE_FLAG_NONE),
                        Some(&self.active_tile),
                        Some(&1),
                        D3D12_TILE_MAPPING_FLAG_NONE,
                    );
                }
            }
            self.queue.ExecuteCommandLists(&[Some(executable)]);
            self.ticket += 1;
            self.queue.Signal(&self.fence, self.ticket)?;
            self.fence.SetEventOnCompletion(self.ticket, self.event.0)?;
            if WaitForSingleObject(self.event.0, 5_000) != WAIT_OBJECT_0
                || self.fence.GetCompletedValue() != self.ticket
            {
                return Err(windows::core::Error::empty());
            }
            self.pending = false;
            let mut data = std::ptr::null_mut();
            self.readback.Map(
                0,
                Some(&D3D12_RANGE {
                    Begin: 0,
                    End: PAGE,
                }),
                Some(&mut data),
            )?;
            let equal = std::slice::from_raw_parts(data.cast::<u8>(), PAGE) == sample.bytes;
            self.readback
                .Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
            Ok(equal)
        }
    }
}

fn compare_snapshots(snapshots: Receiver<Views>) {
    let Some(host) = crate::host::host() else {
        return;
    };
    let mut probe = match Probe::new(host) {
        Ok(probe) => probe,
        Err(error) => {
            tracing::warn!(%error, "roadmap 5 live page comparison: allocation failed");
            return;
        }
    };
    let mut previous: Option<Sample> = None;
    let mut previous_views: Option<Views> = None;
    for (index, views) in snapshots.iter().take(4).enumerate() {
        let recent: Vec<_> = RECENT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        let notices = ALIAS_COUNT.swap(0, Relaxed);
        let writes: Vec<_> = WRITES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        let write_notices = writes.len();
        let streamed = stream_destinations(&views, writes);
        let mut changed = Vec::new();
        if let Some(before) = &previous_views {
            let mut seen = HashSet::new();
            for address in recent.into_iter().rev() {
                if seen.insert(address)
                    && let (Some(old), Some(new)) =
                        (page_at(before, address), page_at(&views, address))
                    && old != new
                {
                    changed.push(address);
                }
            }
        }
        let (first, second) = if index % 2 == 0 {
            (&streamed, &changed)
        } else {
            (&changed, &streamed)
        };
        let preferred = first
            .iter()
            .chain(second)
            .copied()
            .chain(previous.as_ref().map(|s| s.gpu_at));
        let current = sample(&views, preferred);
        previous_views = Some(views);
        let Some(current) = current else {
            tracing::info!("roadmap 5 live page comparison: no stable nonzero overlapping sample");
            continue;
        };
        let xmem_remap = changed.contains(&current.gpu_at);
        let storage_write = streamed.binary_search(&current.gpu_at).is_ok();
        let source_changed = previous
            .as_ref()
            .is_some_and(|old| (old.gpu_at, old.key) != (current.gpu_at, current.key));
        // Exercise the alternate tile even when the standstill scene keeps
        // this source unchanged. The log distinguishes it from a live remap.
        let probe_rebind = index == 2 && previous.is_some() && !source_changed && !xmem_remap;
        let rebind = previous.is_none() || source_changed || probe_rebind || xmem_remap;
        let upload = rebind || previous.as_ref() != Some(&current);
        match probe.verify(&current, rebind, upload) {
            Ok(true) => tracing::info!(
                bytes = PAGE,
                snapshot = index + 1,
                rebind,
                source_changed,
                xmem_remap,
                storage_write,
                write_notices,
                alias_notices = notices,
                changed_destinations = changed.len(),
                probe_rebind,
                upload,
                "roadmap 5 live page comparison: XMem aliases and GPU readback match"
            ),
            Ok(false) => {
                tracing::warn!(
                    snapshot = index + 1,
                    "roadmap 5 live page comparison: bytes differ"
                );
                break;
            }
            Err(error) => {
                tracing::warn!(%error, snapshot = index + 1, "roadmap 5 live page comparison: GPU probe failed");
                if probe.pending {
                    // The queue may still need the probe's COM objects.
                    std::mem::forget(probe);
                }
                return;
            }
        }
        previous = Some(current);
    }
}

pub(super) fn check(views: Views) {
    static WORKER: OnceLock<Option<SyncSender<Views>>> = OnceLock::new();
    if !enabled() {
        return;
    }
    let worker = WORKER.get_or_init(|| {
        let (sender, receiver) = sync_channel(1);
        match std::thread::Builder::new()
            .name("darner-tile-compare".into())
            .spawn(|| compare_snapshots(receiver))
        {
            Ok(_) => Some(sender),
            Err(error) => {
                tracing::warn!(%error, "roadmap 5 live page comparison: could not start worker");
                None
            }
        }
    });
    if let Some(worker) = worker {
        let _ = worker.try_send(views);
    }
}
