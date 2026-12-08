//! Runs a title's original x86-64 code natively, inside our process.
//!
//! Xbox Series X|S executables are x86-64 PE32+ images built for a Zen 2
//! CPU, so the machine code needs no translation. What differs is the
//! platform underneath, so the loader's job is to:
//!
//! 1. [`prepare()`] a lightly patched copy of the image (pure, portable): mark
//!    it as a DLL, remove its entry point and import directory, and detach
//!    its TLS callbacks, so the Windows loader maps it, relocates it,
//!    allocates its static TLS and registers its unwind tables, but runs
//!    none of its code and resolves none of its imports;
//! 2. load that copy as a real module (debuggers, profilers, crash dumps
//!    and stack walks all see it); this step is Windows-only;
//! 3. map the DLLs the title ships beside it the same way
//!    (`load_title_dlls`);
//! 4. bind every import ourselves through an [`ImportResolver`], our
//!    runtime (`darner-hle`), the host or the title's DLLs, and route
//!    anything unresolved to a generated stub that reports exactly what
//!    was called;
//! 5. initialise the title's DLLs, then run TLS callbacks and the entry
//!    point on a thread with the stack size the image asks for; from then
//!    on, pass every thread start and end on to the attached images.

#![warn(clippy::undocumented_unsafe_blocks)]

#[cfg(windows)]
mod after;
#[cfg(windows)]
pub mod callhook;
#[cfg(windows)]
mod console_insn;
#[cfg(windows)]
pub mod cbv_align;
#[cfg(windows)]
mod crash;
#[cfg(windows)]
pub mod descriptor_sites;
#[cfg(windows)]
pub mod detour;
#[cfg(windows)]
pub mod heap_sites;
pub mod frame_rate;
// Per-build addresses of the title's watchdog (from the port source).
mod hooks;
pub mod prepare;
#[cfg(any(windows, test))]
pub(crate) mod publish;
pub mod resolve;
pub mod scenes;
#[cfg(all(windows, feature = "diagnostics"))]
mod profile;
// (Built for the tests in every build: its counting and naming are checked
// without the diagnostics feature too.)
#[cfg(all(windows, any(test, feature = "diagnostics")))]
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
mod sampler;
#[cfg(windows)]
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
mod stacks;
#[cfg(windows)]
pub mod ps5_rumble;
#[cfg(windows)]
mod relocate;
#[cfg(windows)]
mod replay;
/// Upstream's port of the same (`DARNER_RECORD_THREADS`); ours is above.
#[cfg(windows)]
pub mod subthreads;
#[cfg(windows)]
mod threads;
#[cfg(windows)]
mod thunks;
#[cfg(windows)]
mod tls;
// The port source's TLS write watch (diagnostics builds, `DARNER_PORTED_TLS_WATCH=1`).
#[cfg(all(windows, feature = "diagnostics"))]
mod tls_watch;
#[cfg(windows)]
pub mod vehicle_notch;
#[cfg(windows)]
pub mod write_sites;
#[cfg_attr(not(windows), allow(dead_code))]
pub mod vi_patch;
#[cfg_attr(not(windows), allow(dead_code))]
pub mod weather;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use crash::{
    locate, log_crash, log_crashes_to, note_title_output, report_crashes, report_unhandled,
};
#[cfg(all(windows, feature = "diagnostics"))]
pub use crash::save_on_crash;
#[cfg(windows)]
pub use crash::note_at_crash;
#[cfg(windows)]
pub use console_insn::{Replaced, replace_known};
pub use prepare::{PrepareError, PreparedImage, prepare};
pub use hooks::{watchdog_heartbeat, watchdog_quit_flag};
#[cfg(all(windows, feature = "diagnostics"))]
pub use tls_watch::{TlsWatchCounts, tls_watch_counts};
pub use resolve::{ImportResolver, Provenance, Resolution};
#[cfg(windows)]
pub use stacks::dump_stacks;
#[cfg(all(windows, feature = "diagnostics"))]
pub use stacks::dump_stacks_on_schedule;
#[cfg(all(windows, feature = "diagnostics"))]
pub use profile::profile_on_schedule;
#[cfg(all(windows, feature = "diagnostics"))]
pub use sampler::sample_on_request;
#[cfg(windows)]
pub use after::call_after;
#[cfg(windows)]
pub use detour::{DetourError, call_site, call_stub, detour, near_data, patch, replace};
#[cfg(windows)]
pub use relocate::{MoveError, Moved, function_ends, move_data};
#[cfg(windows)]
pub use replay::{
    MAX_ADDED, detour_found, replay_bytes, replay_dirty, replay_for, replay_install, replayed,
};
#[cfg(windows)]
pub use tls::title_tls_index;
#[cfg(windows)]
pub use threads::disable_thread_calls;
#[cfg(windows)]
pub use threads::exit_notices;
#[cfg(windows)]
pub use thunks::{UnimplementedPolicy, unimplemented_call_count};
#[cfg(windows)]
pub use windows::{
    BindReport, LoadedImage, MissingImport, SlotError, WithTitleDlls, load, load_title_dll,
    load_title_dlls,
};

/// A console-only instruction of a known build at a place the hook tables name
/// (`darner_game::hooks`): replaced before any thread of the title runs
/// ([`replace_known`]), as its first fault would replace it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleKind {
    /// SSE4a `insertq xmm, xmm, imm8, imm8`.
    Insertq,
    /// SSE4a `extrq xmm, imm8, imm8`.
    Extrq,
    Monitorx,
    Mwaitx,
    /// `clzero; add rax, 40h; cmp rax, reg; jb` (12 bytes).
    ClzeroLoop,
    /// `monitorx; mov rdx, [rdi]` (6 bytes): room for a 5-byte jump to a stub (`umonitor`
    /// on a CPU with WAITPKG), the `mov` run in the stub.
    MonitorxMov,
    /// `mwaitx; mov rdx, [rdi]` (6 bytes), after `mov ecx, 2; xor eax, eax`: a timed
    /// `umwait` in a stub on a CPU with WAITPKG.
    MwaitxMov,
}

/// Where a [`ConsoleKind`] is in a build's image, and its bytes there.
#[derive(Debug, Clone, Copy)]
pub struct ConsolePlace {
    pub rva: usize,
    pub kind: ConsoleKind,
    pub bytes: &'static [u8],
}

/// `DLL_PROCESS_ATTACH`, for TLS callbacks.
pub const DLL_PROCESS_ATTACH: u32 = 1;
/// `DLL_PROCESS_DETACH`.
pub const DLL_PROCESS_DETACH: u32 = 0;
