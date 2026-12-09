//! Our implementation of the Xbox system API surface.
//!
//! A title imports from three kinds of DLLs, and each gets its own policy:
//!
//! | kind | examples | handled by |
//! |------|----------|------------|
//! | Windows API sets the console shares with PC | `api-ms-win-core-synch-*`, `ws2_32.dll` | host pass-through, overridden here where console behaviour differs (paths, memory) |
//! | console-only system APIs | `xgameruntime.dll`, `xmem.dll`, `d3d12_xs.dll` | implemented here, in [`modules`] |
//! | anything else | | an unimplemented-import stub from the loader |
//!
//! Resolution order for every import: an implementation in [`modules`],
//! then the host if [`HostPolicy`] allows that DLL, then `Missing`.

/// Asserts a struct's size and field offsets: the numbers a C++ probe
/// prints for the struct titles pass
/// (`sizeof`/`offsetof`).
#[cfg(test)]
macro_rules! assert_layout {
    ($t:ty, $size:expr, { $($field:ident: $offset:expr),* $(,)? }) => {{
        assert_eq!(::core::mem::size_of::<$t>(), $size, "size of {}", stringify!($t));
        $(
            assert_eq!(
                ::core::mem::offset_of!($t, $field),
                $offset,
                "{}.{}",
                stringify!($t),
                stringify!($field)
            );
        )*
    }};
}

mod host;
mod image_watch;
#[cfg(windows)]
pub use darner_gpu::frame::decline_coupled_interval;
#[cfg(all(windows, feature = "diagnostics"))]
pub use darner_gpu::frame_phase;
pub use darner_gpu::frames_begun;
#[cfg(windows)]
pub use darner_gpu::cpu_mirror_files;

pub mod awake;
pub mod firstperson;
/// The map screen's mouse (the port source, `gameinput::mouse`).
pub mod mapmouse;
/// The rain's height range for the view (ported).
pub mod rainrange;
/// The layer's settings for the title (the port source: settings file, F10 menu,
/// first person) plus Darner's F1 rows (`darner_gpu::settings`, re-exported
/// inside).
pub mod settings;
/// Vehicle camera auto-centre for the port source's mouse and keyboard.
pub mod vehicle;
pub mod modules;
#[cfg(windows)]
pub mod mousehook;
pub mod pager;
mod registry;
#[cfg(windows)]
pub mod tablefill;
pub mod runtime;
/// The title's write-combined heap committed as it is used (`DARNER_WC_ON_DEMAND=1`).
#[cfg(windows)]
pub mod wcdemand;

pub use host::HostPolicy;
pub use registry::{HleExport, HleModule, registry};
pub use darner_gpu::console;
/// The title's acceleration-structure builder, watched for sizes answered
/// at its call (`DARNER_BVH_SIZE_ANSWER`).
#[cfg(windows)]
pub use darner_gpu::dxr;
/// DLSS and frame generation (`DARNER_DLSS`, `DARNER_FRAMEGEN`).
#[cfg(windows)]
pub use darner_gpu::streamline;
#[cfg(windows)]
pub use darner_gpu::pipeline::running_calls_at_crash;
/// The PC's card, memory and monitor, and the F1 settings picked from them (`darner rig`).
#[cfg(windows)]
pub use darner_gpu::rig;
// The F1 menu's rows, presets and settings file, for a launcher
// (`darner_gpu::settings`): re-exported inside `settings` (the port source's module of
// that name), so `darner_hle::settings::{read, write, saved, ...}` still work.
/// What holds the process's RAM (`DARNER_RAM_CENSUS=1`): the launcher places
/// its allocation hook.
#[cfg(windows)]
pub use darner_gpu::ramcensus;
pub use darner_gpu::save_share;
/// The logs for a report in one zip (`darner zip-logs`).
pub use darner_gpu::log_zip;
/// Lines the start adds to the notice at the top of the picture.
#[cfg(windows)]
pub use darner_gpu::start_notice;
#[cfg(windows)]
pub use darner_gpu::reserve_upload_space;
/// The build's graphics heap for `DARNER_HEAP_TWIN` (experimental, off by
/// default; `xmem` and `darner-gpu`'s `heap_twin`).
#[cfg(windows)]
pub use darner_gpu::heap_twin_layout;
/// The title's announcements of graphics heap writes (`DARNER_HEAP_ANNOUNCE`; `apps/darner`'s
/// `heap_events` detours tell it).
#[cfg(windows)]
pub use darner_gpu::heap_announce;
/// The census of the title's transient pool (`DARNER_TRANSIENT_CENSUS`; `apps/darner`
/// gives the pool's globals, and its `heap_events` detours the pages enqueued).
#[cfg(windows)]
pub use darner_gpu::transient_census;
/// The census of the buffer entries of the title's tables (`DARNER_TABLE_BUFFERS=census`;
/// `apps/darner` gives it the transient pool's globals).
#[cfg(windows)]
pub use darner_gpu::table_buffers;
/// The view heap page census (`DARNER_REF_STATS`; `apps/darner` tells it the
/// title's heap size when `DARNER_TRANSIENT_PAGES` shrinks it).
#[cfg(windows)]
pub use darner_gpu::viewpages;
/// The title's ray-tracing structure memory as host buffers
/// (`DARNER_HW_RT_HOST=inplace`, off unless set;`apps/darner`'s `bvh_memory` detours tell it).
#[cfg(windows)]
pub use darner_gpu::hwrt::larp as rt_host;
/// Streamed chunks' final ranges (`DARNER_STREAMED_FINAL`; `apps/darner`'s
/// `stream_pager` detours tell it).
#[cfg(windows)]
pub use darner_gpu::streamed;
/// Write-once stream windows, counted (`DARNER_STREAM_WINDOWS=count`;
/// `apps/darner`'s `stream_pager` detours tell it).
#[cfg(windows)]
pub use darner_gpu::streamwin;
/// Streamed buffers as pieces (`DARNER_PIECES`) and the root views' sizes;
/// `apps/darner`'s `pieces` replacements tell them.
#[cfg(windows)]
pub use darner_gpu::{pieces, rootsize};
/// `DARNER_CBV_ALIGN`'s level (0 without `DARNER_HEAP_TWIN=1`).
#[cfg(windows)]
pub use darner_gpu::cbv_align_level;
#[cfg(all(windows, feature = "diagnostics"))]
pub use darner_gpu::replay;

#[cfg(windows)]
pub use darner_gpu::pipeline::known as known_pipelines;
#[cfg(windows)]
pub use darner_gpu::heap_hooks;
/// The title's recording threads by the machine's rule (`apps/darner`'s `subrender`).
#[cfg(windows)]
pub use darner_gpu::recording_threads_rule;

// Ported from the port source: its re-exports of darner-gpu modules.
pub use darner_gpu::bvh;
pub use darner_gpu::cardmem;
pub use darner_gpu::cardzones;
pub use darner_gpu::dlss;
pub use darner_gpu::dlssfg;
pub use darner_gpu::mfg;
pub use darner_gpu::ffx;
pub use darner_gpu::fsr;
pub use darner_gpu::sharpen;
pub use darner_gpu::slfg;
pub use darner_gpu::copyback;
pub use darner_gpu::descriptor::translate_as_host;
pub use darner_gpu::reflex;
pub use modules::xmem::alias_pool_pages;
pub use darner_gpu::title_wc_heap;
pub use darner_gpu::descriptor::view_slot_freed;
pub use darner_gpu::descriptor::view_slot_freeing;
pub use darner_gpu::heapfeed;
pub use darner_gpu::mips;
pub use darner_gpu::texevents;
pub use darner_gpu::slotfree;
#[cfg(feature = "diagnostics")]
pub use darner_gpu::tableslots;
pub use darner_gpu::wcheap;
/// The port source's darner-gpu versions of the modules Darner keeps here
/// (`crate::pager`, `crate::tablefill`, `crate::wcdemand`).
pub use darner_gpu::pager as ported_pager;
pub use darner_gpu::tablefill as ported_tablefill;
pub use darner_gpu::wcdemand as ported_wcdemand;

use darner_loader::{ImportResolver, Provenance, Resolution};
use darner_pe::ImportSymbol;

/// Resolves a title's imports against our runtime and the host.
#[derive(Debug, Default)]
pub struct HleResolver {
    pub host: HostPolicy,
}

impl HleResolver {
    pub fn new(host: HostPolicy) -> Self {
        HleResolver { host }
    }

    /// Where an import would come from, without binding anything.
    pub fn classify(&self, dll: &str, symbol: &ImportSymbol) -> Option<Provenance> {
        match self.resolve(dll, symbol) {
            Resolution::Found { provenance, .. } => Some(provenance),
            Resolution::Missing => None,
        }
    }
}

impl ImportResolver for HleResolver {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        // Ordinal imports look up `#n`.
        let found = match symbol {
            ImportSymbol::Name { name, .. } => registry::lookup(dll, name),
            ImportSymbol::Ordinal(o) => {
                let mut buf = [b'#'; 7];
                let mut n = *o;
                let mut i = buf.len();
                loop {
                    i -= 1;
                    buf[i] = b'0' + (n % 10) as u8;
                    n /= 10;
                    if n == 0 {
                        break;
                    }
                }
                i -= 1;
                buf[i] = b'#';
                std::str::from_utf8(&buf[i..])
                    .ok()
                    .and_then(|key| registry::lookup(dll, key))
            }
        };
        if let Some(address) = found {
            return Resolution::Found {
                address,
                provenance: Provenance::Hle,
            };
        }
        match self.host.resolve(dll, symbol) {
            Some(address) => Resolution::Found {
                address,
                provenance: Provenance::Host,
            },
            None => Resolution::Missing,
        }
    }
}

// The registry is code-only, so the "Missing" outcome can be checked on any
// host; host pass-through itself needs Windows.
#[cfg(test)]
mod tests {
    use super::*;

    fn name(n: &str) -> ImportSymbol {
        ImportSymbol::Name {
            hint: 0,
            name: n.into(),
        }
    }

    #[test]
    fn console_api_resolves_to_hle() {
        let r = HleResolver::new(HostPolicy::none());
        assert_eq!(
            r.classify("XGameRuntime.dll", &name("XGameRuntimeInitialize")),
            Some(Provenance::Hle)
        );
    }

    #[test]
    fn strict_policy_reports_missing() {
        let r = HleResolver::new(HostPolicy::none());
        assert_eq!(
            r.classify("api-ms-win-core-synch-l1-1-0.dll", &name("Sleep")),
            None
        );
    }

    /// ExitProcess is an exit a title can reach without the CRT's exit:
    /// it must be ours, so the loader's process-detach notices run before
    /// the host ends the process.
    #[test]
    fn exit_process_resolves_to_our_export() {
        let r = HleResolver::default();
        for dll in [
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-processthreads-l1-1-0.dll",
        ] {
            assert_eq!(
                r.classify(dll, &name("ExitProcess")),
                Some(Provenance::Hle),
                "{dll}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn shared_api_sets_pass_through_to_host() {
        let r = HleResolver::default();
        assert_eq!(
            r.classify("api-ms-win-core-synch-l1-2-0.dll", &name("Sleep")),
            Some(Provenance::Host)
        );
        // Console-only DLLs never pass through.
        assert_eq!(
            r.classify("xmem.dll", &name("XMemSetAllocationHooks")),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn overrides_win_over_host() {
        let r = HleResolver::default();
        assert_eq!(
            r.classify(
                "api-ms-win-core-libraryloader-l1-2-0.dll",
                &name("GetModuleHandleW")
            ),
            Some(Provenance::Hle)
        );
    }

    // #510: the RPC runtime's GUID calls are ours, so the DLL itself stays
    // outside the host policy (its own `ws2_32` imports would be a network
    // path `modules::net` never sees).
    #[test]
    fn the_rpc_runtime_is_implemented_here() {
        let r = HleResolver::new(HostPolicy::none());
        for call in [
            "UuidCreate",
            "UuidCreateSequential",
            "UuidFromStringA",
            "UuidFromStringW",
            "UuidToStringA",
            "UuidToStringW",
            "RpcStringFreeA",
            "RpcStringFreeW",
        ] {
            assert_eq!(
                r.classify("rpcrt4.dll", &name(call)),
                Some(Provenance::Hle),
                "{call}"
            );
        }
        // A call we do not implement is not passed to the host either.
        assert_eq!(r.classify("rpcrt4.dll", &name("RpcServerRegisterIf")), None);
    }
}
