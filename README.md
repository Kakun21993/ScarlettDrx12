# Darner-Against-Larp

this fork have fixes:

**-Enable `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT` with `SetMaximumFrameLatency(1)` and bounded waitable sync in `host.rs` (excluding frame-generation proxies).**

**-Implement high-resolution waitable timer (`CreateWaitableTimerExW`) and `QueryPerformanceCounter` pacing with a `<= 0.5 ms` spin-loop in `frame.rs`.**

**-Acquire a 1 ms system timer resolution via an RAII `timeBeginPeriod(1)` guard in `main.rs` and configure `mimalloc` as the global allocator.**

**-Register presentation and playback render threads with MMCSS `"Games"` and `THREAD_PRIORITY_ABOVE_NORMAL` in `host.rs` and `play.rs`.**

**-Pin the presentation thread to fast CPU cores via `darner_gpu::keep_on_fast_cores` in `play.rs` and link `darner-gpu` in `apps/darner/Cargo.toml`.**

**-Reserve at least 2 logical CPU cores of headroom on 4+ core systems and set DirectStorage workers to `THREAD_PRIORITY_BELOW_NORMAL` in `make.rs` and `dstorage.rs`.**

**-Implement active stale I/O cancellation (`cancel_with_tag`) in `dstorage.rs` to drop unstarted reads before disk access or VRAM staging allocation.**

**-Add sub-2ms startup micro-probe calibration in `dstorage.rs` to lock in drive `safe_ceiling` and `spike_threshold` without hardware bus checkers.**

**-Add EWMA and latency-derivative pre-saturation queue clamping with fast-recovery jumps to `safe_ceiling` in `dstorage.rs`.**

**-Route 4096-byte sector-aligned `.rpf` reads through unbuffered overlapped I/O (`FILE_FLAG_NO_BUFFERING`) with buffered fallback and reusable page-aligned scratch buffers in `dstorage.rs`.**

**-Add adjacent read coalescing (gaps `<= 64 KiB` up to `4 MiB`) and strict `Realtime`/`High` priority queue preemption in `dstorage.rs`.**

**-Detect active Windows locale via `GetPreferredUILanguages` and `GetUserDefaultLocaleName` in `i18n.rs` while keeping English language packs always warm.**

**-Defer indexing, worker slots, and RAM allocation for inactive non-English language packs using cold VFS stubs (`Files::new_cold`) in `dstorage.rs`.**

**-Add on-demand cold language pack promotion (`promote_if_cold`) and refcount-based RAM eviction (`LANG_PACK_REFS`) while exempting shared fonts, UI, and common archives.**

**-Suppress or remove the unused legacy `Files::new` constructor warning in `dstorage.rs`.**

**-Sub-allocate up to four small host-copy resources into a single `256 KiB` placed heap and defer physical GPU resource creation until first draw/dispatch bind.**

**-Maintain 360-degree hot VRAM residency and defer null-slot clearing until GPU fence completion plus `LINGER_FRAMES` in `descriptor.rs`.**

**-Add in-place dirty-range compaction, out-of-lock descriptor sweeps, split-barrier transitions, barrier coalescing, and 256-byte aligned per-frame upload ring sub-allocation.**

**-Skip indexing non-runtime debug symbols and telemetry metadata in game archives.**

**-Skip zero-vertex, zero-index, and zero-instance draw calls early in `draw.rs` and enable graphics root-argument redundancy elision (`DARNER_ROOT_ARG_SKIP`) by default in `root_args.rs`.**

**-Preserve `D3D12_CULL_MODE_BACK` and non-blocking `make::ready` base-PSO fallback during asynchronous shader variant compilation.**

**-Fix `shadow.rs` ReBAR card dirty tracking (`self.card_changed`), restore the truncated `copy_at(b, to, caller)` range copy and closing brace, and enforce upload ring fence safety.**

**-Fix raster CSM depth bias/precision, retain off-screen shadow casters, align SSR/denoiser buffer formats and dimensions, and clamp `NaN`/`INF` fireflies in shaders.**

**-Isolate all BLAS/TLAS builds, SBT uploads, UAV barriers, and RT denoisers behind the settings RT toggle for zero overhead when RT is disabled.**

**-Optimize RT-enabled rendering with in-place TLAS `ALLOW_UPDATE` refits, dirty-instance build elision, post-build TLAS UAV barriers, RayQuery descriptor elision, and `mip0` reflection sampling.**

**-Add CPU core-topology thread affinity, sharded/atomic HLE address lookups, and a lock-free SPSC audio ring buffer to prevent audio and simulation stalls.**

**AND MANY MORE**
