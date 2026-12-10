//! `darner`: the command-line front end.
//!
//! Every command reads the user's own files and writes only to stdout or to
//! the user's cache directory (outside the repository).

/// Asks NVIDIA's driver for the discrete card on a hybrid (Optimus) laptop: the
/// driver looks for this export in the process's executable when it loads.
/// build.rs exports it (an executable exports nothing by itself), as it does
/// `D3D12SDKVersion`.
#[cfg(windows)]
// SAFETY: Exported symbol read by the NVIDIA graphics driver loader at process startup to select the discrete GPU.
#[unsafe(no_mangle)]
#[used]
#[allow(non_upper_case_globals)]
pub static NvOptimusEnablement: u32 = 1;

/// AMD's (`PowerXpress` / switchable graphics) equivalent of [`NvOptimusEnablement`].
#[cfg(windows)]
// SAFETY: Exported symbol read by the AMD graphics driver loader at process startup to select the discrete GPU.
#[unsafe(no_mangle)]
#[used]
#[allow(non_upper_case_globals)]
pub static AmdPowerXpressRequestHighPerformance: i32 = 1;

/// The process-wide settings every command but a look at the help gets: the 1 ms
/// timer for as long as `main` runs, the scheduling boost, and a working-set trim
/// for after shader work. `darner_hle::runtime::use_console_timers` makes the same
/// timer and throttling requests again when a title starts (each request is
/// counted by Windows, so asking twice is harmless).
#[cfg(windows)]
mod win_runtime {
    use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};
    use windows_sys::Win32::System::Memory::SetProcessWorkingSetSizeEx;
    use windows_sys::Win32::System::Threading::{
        ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling,
        SetPriorityClass, SetProcessInformation,
    };

    /// Holds a 1 ms system timer resolution until dropped.
    pub struct TimerResolutionGuard;

    impl TimerResolutionGuard {
        pub(super) fn lock_1ms() -> Self {
            // SAFETY: timeBeginPeriod(1) takes a scalar period value with no pointers.
            unsafe {
                timeBeginPeriod(1);
            }
            Self
        }
    }

    impl Drop for TimerResolutionGuard {
        fn drop(&mut self) {
            // SAFETY: Restores the 1 ms timer resolution acquired in lock_1ms.
            unsafe {
                timeEndPeriod(1);
            }
        }
    }

    /// Above-normal priority class and no execution-speed throttling, honouring the
    /// same opt-outs as `darner_hle::runtime::use_console_timers`:
    /// `DARNER_PROCESS_PRIORITY=normal` (or `0`) keeps the priority it was started
    /// with, and `DARNER_EFFICIENCY_MODE=1` leaves execution speed to Windows.
    pub fn boost_process_scheduling() {
        let priority_normal = std::env::var_os("DARNER_PROCESS_PRIORITY").is_some_and(|v| v == "normal" || v == "0");
        let efficiency = std::env::var_os("DARNER_EFFICIENCY_MODE").is_some_and(|v| v == "1");
        // SAFETY: GetCurrentProcess() returns a valid pseudo-handle for the current process
        // that never needs closing; SetPriorityClass only takes it and a scalar class.
        unsafe {
            let process = GetCurrentProcess();
            if !priority_normal {
                SetPriorityClass(process, ABOVE_NORMAL_PRIORITY_CLASS);
            }
        }
        if efficiency {
            return;
        }
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        // SAFETY: GetCurrentProcess() returns a valid pseudo-handle for the current process,
        // and `state` is a live PROCESS_POWER_THROTTLING_STATE whose exact size is passed;
        // Windows only reads it during the call.
        unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw const state).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            );
        }
    }

    /// Hands the pages the shader work touched back to Windows (they come back on
    /// the next touch). Not with `DARNER_KEEP_RAM_GB`, whose hard working-set
    /// minimum the user asked for (`play::keep_ram`).
    pub fn trim_working_set() {
        if std::env::var_os("DARNER_KEEP_RAM_GB").is_some_and(|v| !v.is_empty()) {
            return;
        }
        // SAFETY: GetCurrentProcess() returns the current process pseudo-handle, and passing
        // usize::MAX for both min and max working set sizes instructs Windows to trim unused
        // physical pages without altering virtual allocations or raising exceptions on failure.
        unsafe {
            let _ = SetProcessWorkingSetSizeEx(GetCurrentProcess(), usize::MAX, usize::MAX, 0);
        }
    }
}

// Global mimalloc allocator is registered once in `darner-gpu` so the binary
// and all workspace crates share it without a duplicate `#[global_allocator]` symbol.
// (the port source's `agility` is left out: Darner's `match_d3d12_core` below picks the runtime and exports
// the same two symbols.)
#[cfg(windows)]
mod advisor;
mod build_stamp;
#[cfg(windows)]
mod audio_lock;
#[cfg(windows)]
mod bvh_memory;
mod census;
#[cfg(windows)]
mod copyback;
#[cfg(windows)]
mod heap_events;
#[cfg(windows)]
mod hooks;
#[cfg(windows)]
mod host_name;
#[cfg(windows)]
mod hud_virtual;
mod inspect;
#[cfg(windows)]
mod mods;
#[cfg(windows)]
mod nvprofile;
#[cfg(windows)]
mod pieces;
#[cfg(windows)]
mod play;
#[cfg(windows)]
mod port_profile;
mod preload_gate;
#[cfg(windows)]
mod preload_resume;
#[cfg(windows)]
mod preload_scope;
#[cfg(windows)]
mod preload_ui;
#[cfg(windows)]
mod rain_range;
#[cfg(windows)]
mod range_allocator;
#[cfg(windows)]
mod record_guard;
#[cfg(all(windows, feature = "diagnostics"))]
mod replay;
#[cfg(windows)]
mod repack;
#[cfg(windows)]
mod rig;
mod run;
mod shader;
mod stream_pager;
#[cfg(windows)]
mod subrender;
#[cfg(windows)]
mod subrender_up;
mod translate;
#[cfg(windows)]
mod warm;
// From the port source (`apps/*`): title hooks and replaced title functions (`DARNER_PORTED_HOOKS=1`),
// the mods' host name, the startup advisor and the port source's log zip (`pieces` is in the list above).
#[cfg(windows)]
mod mips;
#[cfg(windows)]
mod ziplogs;

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use darner_core::i18n;

/// The Direct3D 12 runtime this program asks Windows for: Microsoft's D3D12
/// Agility SDK 1.614, from `D3D12\D3D12Core.dll` beside darner.exe where it
/// is there (exported by build.rs). Windows uses it only where its own is
/// older: Windows 10's stops at shader model 6.5, and the translated shaders
/// are 6.6 (`darner play` fetches it there; 2026-11-27, an RTX 3060 on
/// Windows 10 22H2 had every pipeline refused). Without the folder, nothing changes.
///
/// A `D3D12Core.dll` there of another version (other forks' guides put 1.618
/// or 1.620 there) made Windows refuse Direct3D 12 altogether, "the D3D12 SDK
/// version configuration of the host exe is invalid" (0x887E0003; 2026-11-27,
/// an RTX 5080 and an RTX 3080 Ti on Windows 11): [`match_d3d12_core`] asks
/// for the version of the file that is there, before Direct3D 12 is loaded.
///
/// Without the folder, it asks for [`os_runtime`]: Windows' own runtime,
/// whatever its version. Asking for 614 there made a Windows 11 whose own
/// runtime is older (22H2, build 22623, 11-27) look for 1.614 in the missing
/// folder and refuse Direct3D 12 the same way (0x887E0003; releases before
/// v2026.11.27.2, which asked for nothing, ran there).
/// Windows reads it when `d3d12.dll` is loaded, so build.rs has that load
/// wait for the first use: imported the usual way, it was loaded before
/// `main`, and v2026.11.27.4 and .5 asked for 614 whatever was set here.
/// (An atomic: the same bytes as a `u32`, in memory that can be written.)
#[cfg(windows)]
#[unsafe(no_mangle)]
#[used]
#[allow(non_upper_case_globals)]
pub static D3D12SDKVersion: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(614);

/// The Agility SDK version of a `D3D12Core.dll` (its file version is
/// `1.<sdk>.<patch>.0`, e.g. 1.614.1.0): from the file's `VS_FIXEDFILEINFO`.
fn agility_version(dll: &[u8]) -> Option<u32> {
    let signature = 0xFEEF_04BD_u32.to_le_bytes();
    let at = dll.windows(4).position(|w| w == signature)?;
    let most = u32::from_le_bytes(dll.get(at + 8..at + 12)?.try_into().ok()?);
    let (major, minor) = (most >> 16, most & 0xffff);
    (major == 1 && minor >= 600).then_some(minor)
}

/// The `D3D12SDKVersion` a `D3D12Core.dll` exports: Windows' own in
/// System32 says which version it is (616 on Windows 11 25H2), as Microsoft's do.
fn exported_sdk_version(dll: &[u8]) -> Option<u32> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(dll.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_le_bytes(dll.get(at..at + 4)?.try_into().ok()?));
    let pe = u32_at(0x3c)? as usize;
    (dll.get(pe..pe + 4)? == b"PE\0\0").then_some(())?;
    let sections = usize::from(u16_at(pe + 6)?);
    let optional = pe + 24;
    let table = optional + usize::from(u16_at(pe + 20)?);
    // PE32+ only: the export directory is the first data directory, at 112.
    (u16_at(optional)? == 0x20b).then_some(())?;
    let offset = |rva: u32| -> Option<usize> {
        (0..sections).find_map(|i| {
            let s = table + i * 40;
            let (size, va, raw_size, raw) = (u32_at(s + 8)?, u32_at(s + 12)?, u32_at(s + 16)?, u32_at(s + 20)?);
            (va <= rva && rva < va + size.max(raw_size)).then(|| (rva - va + raw) as usize)
        })
    };
    let exports = offset(u32_at(optional + 112)?)?;
    // NumberOfNames, AddressOfFunctions, AddressOfNames, AddressOfNameOrdinals
    let count = u32_at(exports + 24)? as usize;
    let functions_at = offset(u32_at(exports + 28)?)?;
    let names_at = offset(u32_at(exports + 32)?)?;
    let ordinals_at = offset(u32_at(exports + 36)?)?;
    (0..count).find_map(|i| {
        let name = offset(u32_at(names_at + 4 * i)?)?;
        if dll.get(name..name + 16)? != b"D3D12SDKVersion\0" {
            return None;
        }
        let ordinal = usize::from(u16_at(ordinals_at + 2 * i)?);
        u32_at(offset(u32_at(functions_at + 4 * ordinal)?)?)
    })
}

/// The version asked for where no `D3D12\D3D12Core.dll` is beside this
/// program: Windows' own runtime's (from System32's `D3D12Core.dll`), so
/// Windows keeps it, at most 614, the version the exe is tested with.
///
/// It was 4 (the first Agility SDK's) in v2026.11.27.5, but Windows then
/// turned off what came after it: once Direct3D 12 read the version set
/// here, frames held at 14 fps with a white window (Windows 11 25H2,
/// whose own is 616; muted runs, 2026-11-27). Where the file is missing or
/// unreadable (Windows older than 10 2004 reads no `D3D12SDKVersion`), 4.
#[cfg(windows)]
fn os_runtime() -> u32 {
    let system = std::env::var_os("SystemRoot").map_or_else(|| r"C:\Windows".into(), std::path::PathBuf::from);
    std::fs::read(system.join("System32").join("D3D12Core.dll"))
        .ok()
        .and_then(|dll| exported_sdk_version(&dll))
        .map_or(4, |v| v.min(614))
}

/// Windows' build number (19045 is Windows 10 22H2, 22000 and up Windows
/// 11), from `RtlGetVersion`, which no compatibility shim changes.
/// `DARNER_WINDOWS_BUILD` stands in for it (to try Windows 10's path).
#[cfg(windows)]
pub(crate) fn windows_build() -> Option<u32> {
    if let Some(build) = std::env::var("DARNER_WINDOWS_BUILD").ok().and_then(|v| v.trim().parse().ok()) {
        return Some(build);
    }
    #[repr(C)]
    struct OsVersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        service_pack: [u16; 128],
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut OsVersionInfo) -> i32;
    }
    let mut info = OsVersionInfo { size: size_of::<OsVersionInfo>() as u32, major: 0, minor: 0, build: 0, platform: 0, service_pack: [0; 128] };
    // SAFETY: `info` is an OSVERSIONINFOW with its size set, as RtlGetVersion takes.
    (unsafe { RtlGetVersion(&raw mut info) } == 0).then_some(info.build)
}

/// Whether this runs under Wine (Proton included): its ntdll exports
/// `wine_get_version`. Wine reports Windows 10 by default, but its Direct3D
/// 12 is vkd3d-proton, not Microsoft's.
#[cfg(windows)]
pub(crate) fn on_wine() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut core::ffi::c_void;
        fn GetProcAddress(module: *mut core::ffi::c_void, name: *const u8) -> *const core::ffi::c_void;
    }
    let ntdll: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
    // SAFETY: both names end in NUL; ntdll is loaded in every process.
    unsafe {
        let module = GetModuleHandleW(ntdll.as_ptr());
        !module.is_null() && !GetProcAddress(module, c"wine_get_version".as_ptr().cast()).is_null()
    }
}

/// Asks Windows for the Agility SDK version of the `D3D12\D3D12Core.dll`
/// beside this program, or for its own runtime where there is none. First
/// thing in `main`, and again after `darner play` fetched the file: Windows
/// reads `D3D12SDKVersion` when Direct3D 12 is first used.
#[cfg(windows)]
pub(crate) fn match_d3d12_core() {
    use std::sync::atomic::Ordering::Relaxed;
    let Some(core) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("D3D12").join("D3D12Core.dll")))
    else {
        return;
    };
    let Ok(bytes) = std::fs::read(&core) else {
        D3D12SDKVersion.store(os_runtime(), Relaxed);
        return;
    };
    if let Some(v) = agility_version(&bytes) {
        if v != 614 {
            println!("{} is the D3D12 Agility SDK 1.{v}: asking Windows for that version.", core.display());
        }
        D3D12SDKVersion.store(v, Relaxed);
    } else {
        D3D12SDKVersion.store(os_runtime(), Relaxed);
        println!("{} is not a D3D12 Agility SDK runtime Windows can use: Windows' own is used.", core.display());
    }
}

/// `D3D12SDKPath`'s value: a pointer to a C string.
#[cfg(windows)]
#[repr(transparent)]
pub struct SdkPath(*const std::ffi::c_char);
// SAFETY: it points at a string literal, never written.
#[cfg(windows)]
unsafe impl Sync for SdkPath {}

/// Where `D3D12Core.dll` is, from darner.exe's folder.
#[cfg(windows)]
#[unsafe(no_mangle)]
#[used]
#[allow(non_upper_case_globals)]
pub static D3D12SDKPath: SdkPath = SdkPath(c".\\D3D12\\".as_ptr());

/// delayimp.h's `DelayLoadInfo`, as far as [`delay_load_hook`] reads it (the
/// helper hands the whole record; the rest is not read).
#[cfg(windows)]
#[repr(C)]
pub struct DelayLoadInfo {
    _size: u32,
    _descriptor: *const std::ffi::c_void,
    _function: *mut *const std::ffi::c_void,
    dll: *const std::ffi::c_char,
}

/// delayimp.h's `dliNotePreLoadLibrary`: the hook may load the DLL itself.
#[cfg(windows)]
const DLI_NOTE_PRE_LOAD_LIBRARY: u32 = 1;

/// A copy of Windows' own Direct3D 12 lies beside this program
/// ([`check_d3d12_beside`]), so [`delay_load_hook`] loads System32's.
#[cfg(windows)]
static WINDOWS_COPY_BESIDE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether a delay-loaded DLL's name is Direct3D 12's (`d3d12.dll`, in any case).
#[cfg(windows)]
const fn is_d3d12(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"d3d12.dll")
}

/// Whether [`delay_load_hook`] loads the DLL itself: Direct3D 12's, at its
/// pre-load notification, where a copy of Windows' own lies beside the program.
#[cfg(windows)]
const fn loads_system32s(notify: u32, name: &[u8], windows_copy_beside: bool) -> bool {
    windows_copy_beside && notify == DLI_NOTE_PRE_LOAD_LIBRARY && is_d3d12(name)
}

/// The file version of a copy of Windows' own `d3d12.dll`: a version resource
/// in Windows' numbering (10.x) and from "Microsoft Corporation". `None` for
/// anything else, such as vkd3d-proton's `d3d12.dll`, which Wine setups put
/// beside the program on purpose, or a wrapper.
#[cfg(windows)]
fn windows_d3d12_version(dll: &[u8]) -> Option<[u32; 4]> {
    let signature = 0xFEEF_04BD_u32.to_le_bytes();
    let at = dll.windows(4).position(|w| w == signature)?;
    let word = |o: usize| Some(u32::from_le_bytes(dll.get(at + o..at + o + 4)?.try_into().ok()?));
    let (most, least) = (word(8)?, word(12)?);
    let company: Vec<u8> = "Microsoft Corporation".encode_utf16().flat_map(u16::to_le_bytes).collect();
    (most >> 16 == 10 && memchr::memmem::find(dll, &company).is_some())
        .then_some([most >> 16, most & 0xffff, least >> 16, least & 0xffff])
}

/// Called by the delay-load helper (build.rs's `/DELAYLOAD:d3d12.dll`) before
/// it loads a DLL. The helper's own search looks in the program's folder
/// first, and a game folder holding Windows 10 2004's `D3D12.dll`
/// (10.0.19041.423) kept Direct3D 12 at shader model 6.5 on Windows 11 with an
/// RTX 5060, deaf to `D3D12SDKVersion` and to Microsoft's newer runtime beside
/// it, so the start was refused (#1035). So where a copy of Windows' own lies
/// there, `d3d12.dll` is System32's. Anything else is left to the helper, as
/// before: a `d3d12.dll` there that is not Windows' (vkd3d-proton under Wine, a
/// wrapper) is loaded as it was. Null: the helper loads as it would.
///
/// # Safety
///
/// `info` is the helper's own record, valid for the call.
#[cfg(windows)]
unsafe extern "system" fn delay_load_hook(notify: u32, info: *const DelayLoadInfo) -> *mut std::ffi::c_void {
    if info.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: the helper's record; its DLL name is a NUL-terminated string.
    let dll = unsafe { (*info).dll };
    if dll.is_null() {
        return std::ptr::null_mut();
    }
    let name = unsafe { std::ffi::CStr::from_ptr(dll) }.to_bytes();
    let beside = WINDOWS_COPY_BESIDE.load(std::sync::atomic::Ordering::Relaxed);
    if !loads_system32s(notify, name, beside) {
        return std::ptr::null_mut();
    }
    system32_d3d12()
}

/// Windows' own `d3d12.dll`, from System32 only; null where it cannot be loaded
/// (the helper then loads as it would).
#[cfg(windows)]
fn system32_d3d12() -> *mut std::ffi::c_void {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut std::ffi::c_void, flags: u32) -> *mut std::ffi::c_void;
    }
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;
    let name: Vec<u16> = "d3d12.dll".encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated name, looked for in System32 only.
    unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) }
}

/// The delay-load helper's notification hook (delayimp.h's
/// `__pfnDliNotifyHook2`): this definition stands in for delayimp.lib's empty
/// one, as delayimp.h allows.
#[cfg(windows)]
#[unsafe(no_mangle)]
#[used]
#[allow(non_upper_case_globals)]
pub static __pfnDliNotifyHook2: Option<unsafe extern "system" fn(u32, *const DelayLoadInfo) -> *mut std::ffi::c_void> =
    Some(delay_load_hook);

/// Looks at a `d3d12.dll` beside this program before Direct3D 12 is loaded. A
/// copy of Windows' own is set aside for System32's ([`delay_load_hook`]), and
/// that is said; anything else there is loaded as before, unsaid.
#[cfg(windows)]
fn check_d3d12_beside() {
    let Some(beside) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("d3d12.dll"))) else {
        return;
    };
    let Some(v) = std::fs::read(&beside).ok().as_deref().and_then(windows_d3d12_version) else {
        return;
    };
    WINDOWS_COPY_BESIDE.store(true, std::sync::atomic::Ordering::Relaxed);
    println!(
        "{} is a copy of Windows' own Direct3D 12 ({}.{}.{}.{}): not used, Windows' own from System32 is. \
         Loaded from there, an older one held the shader model at 6.5, and even this PC's own failed; \
         it can be deleted.",
        beside.display(),
        v[0],
        v[1],
        v[2],
        v[3]
    );
}

#[derive(Parser)]
#[command(
    name = "darner",
    version,
    about = i18n::text("cli.about")
)]
struct Cli {
    #[arg(long = "language", alias = "lang", global = true, value_name = "LANG", help = i18n::text("cli.arg.language"))]
    _language: Option<String>,

    #[command(subcommand)]
    command: Command,
}

// Parsed once at start: the size of its largest variant does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Command {
    #[command(about = i18n::text("cli.command.inspect"))]
    Inspect {
        file: PathBuf,
        #[arg(help = i18n::text("cli.inspect.imports"), long)]
        imports: bool,
        #[arg(help = i18n::text("cli.inspect.exports"), long)]
        exports: bool,
    },
    #[command(about = i18n::text("cli.command.census"))]
    Census {
        paths: Vec<PathBuf>,
        #[arg(help = i18n::text("cli.census.strict"), long)]
        strict: bool,
        #[arg(help = i18n::text("cli.census.missing"), long)]
        missing: bool,
    },
    #[command(about = i18n::text("cli.command.lib_exports"))]
    LibExports {
        lib: PathBuf,
        #[arg(help = i18n::text("cli.lib_exports.list"), long)]
        list: bool,
    },
    #[command(about = i18n::text("cli.command.shader_info"))]
    ShaderInfo {
        paths: Vec<PathBuf>,
        #[arg(help = i18n::text("cli.shader_info.verbose"), long)]
        verbose: bool,
        #[arg(help = i18n::text("cli.shader_info.disasm"), long)]
        disasm: bool,
    },
    #[command(about = i18n::text("cli.command.translate"))]
    Translate {
        paths: Vec<PathBuf>,
        #[arg(help = i18n::text("cli.translate.validate"), long)]
        validate: bool,
        #[arg(help = i18n::text("cli.translate.pipelines"), long)]
        pipelines: bool,
        #[arg(help = i18n::text("cli.translate.list"), long)]
        list: bool,
        #[arg(help = i18n::text("cli.translate.jobs"), long)]
        jobs: Option<NonZeroUsize>,
        /// Warm the run's shader cache: a file of shader hashes (the 16
        /// hex digits a run's log names a shader by, anywhere in a line);
        /// the containers with those hashes are translated into the
        /// cache and nothing else is done. Set `DARNER_HOST_WAVE` and
        /// `DARNER_VIEW_LIMIT` to what the run's log says of the host.
        #[arg(long)]
        warm: Option<PathBuf>,
    },
    #[command(about = i18n::text("cli.command.shaders"))]
    Shaders {
        paths: Vec<PathBuf>,
        #[arg(help = i18n::text("cli.translate.jobs"), long)]
        jobs: Option<NonZeroUsize>,
    },
    #[cfg(windows)]
    #[command(about = i18n::text("cli.command.warm"))]
    Warm {
        #[arg(help = i18n::text("cli.warm.jobs"), long)]
        jobs: Option<usize>,
        #[arg(help = i18n::text("cli.warm.limit"), long)]
        limit: Option<usize>,
        #[arg(help = i18n::text("cli.warm.again"), long)]
        again: bool,
        #[arg(help = i18n::text("cli.warm.used"), long)]
        used: bool,
        /// (What the processes it starts are given.)
        #[arg(long, hide = true)]
        these: Option<String>,
    },
    #[cfg(windows)]
    #[command(about = i18n::text("cli.command.preload"))]
    Preload {
        #[arg(help = i18n::text("cli.preload.paths"))]
        paths: Vec<PathBuf>,
        #[arg(help = i18n::text("cli.preload.jobs"), long)]
        jobs: Option<usize>,
        #[arg(help = i18n::text("cli.preload.used"), long, conflicts_with = "all")]
        used: bool,
        #[arg(help = i18n::text("cli.preload.all"), long)]
        all: bool,
    },
    #[cfg(windows)]
    #[command(about = i18n::text("cli.command.clear_shaders"))]
    ClearShaders,
    #[cfg(windows)]
    #[command(about = i18n::text("cli.command.play"))]
    Play(play::Play),
    #[cfg(windows)]
    #[command(about = i18n::text("cli.command.get_dlss"))]
    GetDlss,
    #[cfg(windows)]
    #[command(about = i18n::text("cli.command.get_fsr"))]
    GetFsr,
    #[cfg(windows)]
    #[command(about = i18n::text("cli.command.get_d3d12"))]
    GetD3d12,
    #[cfg(windows)]
    #[command(about = i18n::text("cli.command.get_mfg"))]
    GetMfg,
    #[cfg(windows)]
    #[command(about = i18n::text("cli.command.nv_profile"))]
    NvProfile {
        /// The shader heap's size, MiB: 1024 or 2048.
        #[arg(long, default_value_t = 2048)]
        mb: u32,
        /// Delete the profile this made instead.
        #[arg(long, conflicts_with = "status")]
        remove: bool,
        /// Only show what the driver applies now (no administrator needed).
        #[arg(long)]
        status: bool,
        /// Another exe name the game runs as (a renamed darner.exe); may be given again.
        #[arg(long = "exe", value_name = "NAME")]
        exes: Vec<String>,
    },
    /// Re-encode the game's compressed streaming ranges (from texture packs' tables,
    /// an entry table, a streaming log) as `GDeflate` side stores in another folder;
    /// the input is only read.
    #[cfg(windows)]
    Repack {
        /// The game's folder.
        #[arg(long)]
        input: PathBuf,
        /// Where the side stores go (`<archive>.gdeflate` folders).
        #[arg(long)]
        output: PathBuf,
        /// A streaming log of the game's requests (`DARNER_DSTORAGE_LOG`; else requests.log in or beside the output).
        #[arg(long)]
        requests: Option<PathBuf>,
        /// An entry table of the archives' chunks (else entries.tsv in or beside the output).
        #[arg(long)]
        entries: Option<PathBuf>,
        /// Stop after this many GB of `GDeflate` streams written in this run.
        #[arg(long)]
        limit_gb: Option<f64>,
        /// The folder of dstorage.dll and dstoragecore.dll (else `DARNER_DSTORAGE_RUNTIME`, else this program's).
        #[arg(long)]
        runtime: Option<PathBuf>,
        /// Threads that decode, encode and check ranges (0: the logical processors less two, 1 to 16).
        #[arg(long, default_value_t = 0)]
        threads: usize,
    },
    #[cfg(windows)]
    #[command(about = i18n::text("cli.command.pads"))]
    Pads {
        /// How long to watch, in seconds.
        #[arg(long, default_value_t = 60)]
        seconds: u64,
    },
    /// Print the highest shader model the card the game runs on runs here
    /// (`play` asks it in a process of its own).
    #[cfg(windows)]
    #[command(hide = true)]
    ShaderModel,
    /// Print play mode's default switches, `NAME=VALUE` a line: what `scripts\build-darner.ps1`
    /// starts the game with before its options, the F1 menu's choices and `-More` (#205).
    #[cfg(windows)]
    #[command(hide = true)]
    PlayDefaults,
    /// Print whether the card the game runs on runs DXR 1.1, as hardware ray tracing needs
    /// (`play` asks it in a process of its own, as for the shader model).
    #[cfg(windows)]
    #[command(hide = true)]
    HardwareRt,
    /// Show the PC as the game sees it (card, video memory budget, memory, monitor), the
    /// F1 preset and rows picked for it and why. Nothing is written without --write.
    #[cfg(windows)]
    Rig {
        /// The Darner folder whose darner-settings.txt to write (default: `DARNER_HOME`, else
        /// %LOCALAPPDATA%\darner).
        #[arg(long)]
        home: Option<PathBuf>,
        /// Write the picks into darner-settings.txt as your base settings, once: only rows you
        /// have not set, and nothing when auto-detect wrote there before.
        #[arg(long)]
        write: bool,
        /// Run auto-detect again: every pick replaces the file's value, your own included, and
        /// each change is shown.
        #[arg(long)]
        apply: bool,
    },
    #[command(about = i18n::text("cli.command.run"))]
    Run {
        exe: PathBuf,
        /// What unimplemented imports do when called.
        #[arg(long, value_enum, default_value_t = Unimplemented::Trap)]
        unimplemented: Unimplemented,
        /// Disable host pass-through (everything must be implemented by us).
        #[arg(long)]
        strict: bool,
        /// Actually start the title. Without it, stop after binding.
        #[arg(long)]
        execute: bool,
        /// The console model the title sees (device type, memory).
        #[arg(long, value_enum, default_value_t = Console::SeriesX)]
        console: Console,
        /// The title's budget for streamed memory (texture levels and
        /// geometry) in MB, in place of the one it sets for the console it
        /// sees: for a card with less memory than that console. Lower
        /// only; the title drops levels to fit. (From the port source: placed with
        /// `DARNER_PORTED_HOOKS=1`; Darner's own is `DARNER_STREAM_BUDGET_MB`.)
        #[arg(long, value_name = "MB", value_parser = parse_budget_mb)]
        stream_budget: Option<u64>,
        /// The budget of the card's memory the layer goes by, in MB, in
        /// place of the system's where it is lower: for a card other
        /// programs share, or to run as a smaller card. (From the port source.)
        #[arg(long, value_name = "MB", value_parser = parse_budget_mb)]
        card_budget: Option<u64>,
        /// Arguments for the title, after `--` (it reads the whole command
        /// line; a title that relaunches itself passes some).
        #[arg(last = true)]
        title_args: Vec<String>,
    },
    /// Run a captured frame's GPU work again (diagnostics builds; see
    /// docs/replay.md).
    #[cfg(all(windows, feature = "diagnostics"))]
    Replay(replay::Replay),
    #[command(about = i18n::text("cli.command.config"))]
    Config,
    /// Zip the logs a bug report needs (the newest play log, `crashes.log`
    /// and the newest crash log) into `reports` in `%LOCALAPPDATA%\darner`
    /// (or `DARNER_HOME`) and show the zip in File Explorer: attach that zip
    /// to the issue. No saves, settings or game files go in it. F1's ZIP LOGS
    /// FOR A BUG REPORT does the same in the game.
    #[cfg(windows)]
    ZipLogs,
    #[cfg(windows)]
    #[command(about = i18n::text("cli.command.upscaler_check"))]
    UpscalerCheck {
        /// Validate deterministic SR input/output and measure synchronized host latency.
        #[arg(long, conflicts_with_all = ["present", "validate_framegen"])]
        validate: bool,
        /// Strict initialized FG probe; checks SDK frame counts, not physical scanout.
        #[arg(long, conflicts_with = "present")]
        validate_framegen: bool,
        /// Feed actual SR output into the FG probe (static synthetic fixture).
        #[arg(long, requires = "validate_framegen")]
        combined: bool,
        /// Exercise off/on, resize and swap-chain recreation in the FG probe.
        #[arg(long, requires = "validate_framegen")]
        lifecycle: bool,
        /// Base presents per FG phase, including 10 warm-up frames.
        #[arg(long, default_value_t = 90, requires = "validate_framegen", value_parser = clap::value_parser!(u32).range(30..=18000))]
        frames: u32,
        /// Seconds the FG probe keeps warming up for its window to be focused
        /// (DLSS-G makes no frames otherwise; click the window if Windows keeps it behind).
        #[arg(long, default_value_t = 20, requires = "validate_framegen", value_parser = clap::value_parser!(u32).range(0..=300))]
        focus_wait: u32,
        /// Evaluation count for --validate (3 warm-up evaluations, then measurements).
        #[arg(long, default_value_t = 12, requires = "validate", value_parser = clap::value_parser!(u32).range(4..=48))]
        iterations: u32,
        /// The output size, `<width>x<height>`.
        #[arg(long, default_value = "2560x1440")]
        output: String,
        /// Make the host device and run DLSS on it.
        #[arg(long)]
        device: bool,
        /// Present for three seconds with frame generation (with --device).
        #[arg(long)]
        present: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Unimplemented {
    Trap,
    Zero,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Console {
    SeriesX,
    SeriesS,
}

/// The arguments with `play` put first where none or only options follow the
/// program's name (not for a look at the help or the version), on Windows.
fn with_play(mut args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    // The global language option may precede an explicit subcommand.
    let mut next = 1.min(args.len());
    while let Some(arg) = args.get(next).and_then(|a| a.to_str()) {
        match arg {
            "--language" | "--lang" if next + 1 < args.len() => next += 2,
            arg if arg.starts_with("--language=") || arg.starts_with("--lang=") => next += 1,
            _ => break,
        }
    }
    let first = args.get(next).map(|a| a.to_string_lossy());
    let to_play = match first.as_deref() {
        None => true,
        Some("-h" | "--help" | "-V" | "--version") => false,
        Some(a) => a.starts_with('-'),
    };
    if to_play && cfg!(windows) {
        args.insert(next, "play".into());
    }
    if args.get(next).and_then(|a| a.to_str()) == Some("play") {
        normalize_play_args(args, next)
    } else {
        args
    }
}

fn normalize_dlss_value(value: &str) -> Option<&'static str> {
    let folded: String = value.chars().filter(|&c| c != '-' && c != '_').collect::<String>().to_ascii_lowercase();
    match folded.as_str() {
        "off" => Some("off"),
        "dlaa" => Some("dlaa"),
        "quality" => Some("quality"),
        "balanced" => Some("balanced"),
        "performance" => Some("performance"),
        "ultraperformance" => Some("ultraperformance"),
        _ => None,
    }
}

fn normalize_preload_value(value: &str) -> Option<&'static str> {
    match value.to_ascii_lowercase().as_str() {
        "all" => Some("all"),
        "hot" | "used" => Some("hot"),
        _ => None,
    }
}

/// Applies lookahead normalization for `play` subcommand options:
/// - `--preload` without a following mode token (`all`/`hot`/`used`) becomes `--preload=all`
///   so trailing flags (such as `--dlss`) or a trailing executable path are never swallowed.
/// - `--dlss ultra performance` (two non-flag tokens) merges into `ultraperformance`.
fn normalize_play_args(args: Vec<std::ffi::OsString>, play_at: usize) -> Vec<std::ffi::OsString> {
    let mut out = Vec::with_capacity(args.len());
    let mut iter = args.into_iter().peekable();
    for _ in 0..=play_at {
        if let Some(arg) = iter.next() {
            out.push(arg);
        }
    }
    while let Some(arg) = iter.next() {
        let Some(text) = arg.to_str() else {
            out.push(arg);
            continue;
        };
        if text == "--" {
            out.push(arg);
            out.extend(iter);
            break;
        }
        if text == "--preload" {
            if let Some(mode) = iter
                .peek()
                .and_then(|next| next.to_str())
                .filter(|next| !next.starts_with('-'))
                .and_then(normalize_preload_value)
            {
                let _ = iter.next();
                out.push(arg);
                out.push(mode.into());
            } else {
                out.push("--preload=all".into());
            }
            continue;
        }
        if let Some(val) = text.strip_prefix("--preload=") {
            if let Some(mode) = normalize_preload_value(val) {
                out.push(format!("--preload={mode}").into());
            } else {
                out.push(arg);
            }
            continue;
        }
        if text == "--dlss" {
            out.push(arg);
            if let Some(first_raw) = iter.peek().and_then(|n| n.to_str()).filter(|n| !n.starts_with('-')).map(str::to_owned) {
                let _ = iter.next();
                let merged_ultra = iter
                    .peek()
                    .and_then(|n| n.to_str())
                    .filter(|n| !n.starts_with('-'))
                    .is_some_and(|second| format!("{first_raw}{second}").eq_ignore_ascii_case("ultraperformance"));
                if merged_ultra {
                    let _ = iter.next();
                    out.push("ultraperformance".into());
                } else if let Some(norm) = normalize_dlss_value(&first_raw) {
                    out.push(norm.into());
                } else {
                    out.push(first_raw.into());
                }
            }
            continue;
        }
        if let Some(val) = text.strip_prefix("--dlss=") {
            if let Some(norm) = normalize_dlss_value(val) {
                out.push(format!("--dlss={norm}").into());
            } else {
                out.push(arg);
            }
            continue;
        }
        out.push(arg);
    }
    out
}

/// The most a budget option takes, in MB (1 TiB): more would overflow `<< 20` on the way
/// to bytes (from the port source).
const MAX_BUDGET_MB: u64 = 1_048_576;

/// `--stream-budget` and `--card-budget` (from the port source): 1 to [`MAX_BUDGET_MB`].
fn parse_budget_mb(value: &str) -> Result<u64, String> {
    let mb = value
        .parse::<u64>()
        .map_err(|_| format!("budget must be a positive integer in MB (1..={MAX_BUDGET_MB})"))?;
    if (1..=MAX_BUDGET_MB).contains(&mb) {
        Ok(mb)
    } else {
        Err(format!("budget must be a positive integer in MB (1..={MAX_BUDGET_MB})"))
    }
}

/// The port source's start, before anything that can load a mod: the main module shown under
/// `DARNER_HOST_NAME` while mods load (`host_name`), the port source's advisor
/// (`DARNER_PORTED_ADVISOR=1`), Darner's MFG Unlocker and mods folder unless the port source's loaders are
/// asked for, then the port source's (`mods::load_all`: `DARNER_PORTED_MFG=1`, `DARNER_PORTED_MODS=1`).
#[cfg(windows)]
fn load_mods_and_mfg(darner_mfg: impl FnOnce()) {
    let host = host_name::apply();
    if std::env::var("DARNER_PORTED_ADVISOR").is_ok_and(|v| v.trim() == "1") {
        advisor::check();
    }
    if !mods::ported_mfg_wanted() {
        darner_mfg();
    }
    // The mods folder (off unless DARNER_MODS=1).
    mods::load();
    mods::load_all(host);
}

fn main() -> Result<()> {
    build_stamp::install();
    let command_line: Vec<_> = std::env::args_os().collect();
    // Settings, saves and caches kept under the project's earlier name are found under this one.
    // Not for a look at the help or the version (old tracker #171): those moved the old folder.
    let only_looking = command_line.iter().skip(1).filter_map(|arg| arg.to_str())
        .any(|arg| matches!(arg, "-h" | "--help" | "-V" | "--version" | "help"));
    darner_core::renamed::carry_over_with(!only_looking);
    // The 1 ms timer for the whole run, as long as `main` does (not for a look at the help).
    #[cfg(windows)]
    let _timer_guard = (!only_looking).then(win_runtime::TimerResolutionGuard::lock_1ms);
    // The folders picked in F1 (TOOLS), and the first start after a pick moves the old ones' files.
    if !only_looking {
        #[cfg(windows)]
        win_runtime::boost_process_scheduling();

        // SAFETY: no other thread is started yet.
        for line in unsafe { darner_core::folders::apply() } {
            println!("{line}");
        }
    }
    // (After the carry-over, which wants the new folder absent, and after the F1 picks,
    // which win.)
    // %LOCALAPPDATA%\darner refused (os error 5): the settings, logs and caches go where this
    // process can write instead.
    #[cfg(windows)]
    if !only_looking
        // SAFETY: no other thread is started yet.
        && let Some(low) = unsafe { darner_core::config::home_fallback() }
    {
        println!(
            r"Darner: %LOCALAPPDATA%\darner cannot be written by this program (access denied), so its settings, logs and caches are kept in {} instead. Set DARNER_HOME to choose another folder.",
            low.display()
        );
    }
    let mut options = command_line.iter().skip(1).take_while(|arg| *arg != "--").filter_map(|arg| arg.to_str());
    let explicit = loop {
        let Some(arg) = options.next() else { break None };
        if arg == "--language" || arg == "--lang" {
            break options.next();
        }
        if let Some(tag) = arg.strip_prefix("--language=").or_else(|| arg.strip_prefix("--lang=")) {
            break Some(tag);
        }
    };
    i18n::initialize(explicit);
    // The Tracy profiler (from the port source; nothing without the `tracy` feature).
    darner_tracy::thread_name("darner-main");
    darner_tracy::wait_for_profiler();
    if let Some(language) = explicit.filter(|tag| !tag.trim().is_empty()) {
        // SAFETY: only the main thread is running; children inherit this CLI override.
        unsafe { std::env::set_var(i18n::LANGUAGE, language) };
    }
    #[cfg(windows)]
    match_d3d12_core();
    #[cfg(windows)]
    check_d3d12_beside();
    // Before anything else can take the address space it needs.
    #[cfg(windows)]
    darner_hle::reserve_upload_space();
    #[cfg(windows)]
    darner_hle::modules::xmem::reserve_title_spare();
    // The audio recorder `run` starts for `DARNER_AUDIO_CAPTURE`.
    #[cfg(all(windows, feature = "diagnostics"))]
    if std::env::var_os("DARNER_AUDIO_CAPTURE").is_some() {
        darner_core::logging::init("info");
        if darner_hle::modules::audio::capture::child() {
            return Ok(());
        }
    }
    // Started with nothing after its name (a double click): play. Started with
    // options and no command (`darner.exe --set X=1` in a shortcut, #324):
    // play's options. An error in what was given stays on screen in a console
    // of its own (a shortcut's), which otherwise closed before it could be read.
    let bare = command_line.len() == 1;
    let parsed = Cli::try_parse_from(with_play(command_line));
    let cli = match parsed {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            #[cfg(windows)]
            if e.use_stderr() && play::console_is_ours() {
                println!("{}", i18n::text("cli.press_enter_to_close"));
                let _ = std::io::stdin().read_line(&mut String::new());
            }
            std::process::exit(e.exit_code());
        }
    };
    // Play puts its settings into the environment and names its log file
    // before anything else is set up.
    #[cfg(windows)]
    if let Command::Play(options) = &cli.command {
        // (Read before `prepare` clears the `DARNER_...` variables: the menu's restart sets it.)
        let preload_mode = options.preload.or_else(|| {
            std::env::var_os("DARNER_PRELOAD")
                .is_some_and(|v| v == "1")
                .then_some(play::PreloadMode::All)
        });
        let clear = std::env::var_os("DARNER_CLEAR_SHADERS").is_some_and(|v| v == "1");
        let named_cache = darner_core::folders::cache_named();
        let own_console = play::console_is_ours();
        let done = play::one_at_a_time()
            .and_then(|()| play::prepare(options))
            .inspect_err(play::record_startup_error)
            .and_then(|ready| {
            // Shaders of an earlier translator are never read again: deleted (and the preload makes them).
            play::clear_stale_shaders(named_cache);
            // Not clearing is said and the start goes on: the game makes what it finds missing.
            if clear && let Err(e) = play::clear_shaders() {
                println!("{}", i18n::format("play.cache_clear_failed", &[&format!("{e:#}")]));
            }
            // An explicit request also runs when the automatic preload already completed.
            // (After the clearing above: a cache left without made pipelines is preloaded as well, #4176.)
            let mark = play::preload_needed(&ready);
            if preload_mode.is_some() || mark.is_some() {
                // F1's PRELOAD SHADERS records a completed preload too: the next start does not ask again.
                play::preload(&ready.exe, mark.as_deref().or(ready.preload_mark.as_deref()), preload_mode);
                // Before the title's device and frames: what the preload left touched goes back.
                win_runtime::trim_working_set();
            }
            darner_core::logging::init("info");
            // F1's MFG UNLOCKER: the mod, before the layer makes its device or loads Streamline.
            // The mods folder (off unless DARNER_MODS=1): after MFG's slot, before the title runs.
            // (the port source's host name, advisor and loaders around them: `load_mods_and_mfg`.)
            load_mods_and_mfg(play::load_mfg);
            let console = if ready.series_s { Console::SeriesS } else { Console::SeriesX };
            // Every question is asked and answered: the console goes out of the way.
            play::minimise_console(own_console);
            play::elevate_render_thread();
            run::run(&ready.exe, Unimplemented::Trap, false, true, console).inspect_err(|error| {
                darner_core::logging::flush(std::time::Duration::from_millis(250));
                if let Err(log_error) = ready.log_run_error(error) {
                    eprintln!("{}", i18n::format("play.log_run_error_failed", &[&format_args!("{log_error:#}")]));
                }
            })
        });
        if let Err(e) = &done
            && bare
        {
            eprintln!("{}", i18n::format("play.startup_error", &[&format!("{e:#}")]));
            play::restore_console();
            play::hold_window();
        }
        return done;
    }
    // Their shader cache key and pipelines must be the ones a start uses,
    // and standalone shaders/warm/preload clear stale translator artifacts and
    // stamp `translator.txt` so the next `darner play` keeps what they built.
    #[cfg(windows)]
    if matches!(cli.command, Command::Shaders { .. } | Command::Warm { .. } | Command::Preload { .. }) {
        let named_cache = darner_core::folders::cache_named();
        play::apply_defaults();
        if !matches!(cli.command, Command::Warm { these: Some(_), .. }) {
            play::clear_stale_shaders(named_cache);
        }
    }
    darner_core::logging::init("info");
    match cli.command {
        Command::Inspect {
            file,
            imports,
            exports,
        } => inspect::run(&file, imports, exports),
        Command::Census {
            paths,
            strict,
            missing,
        } => census::run(paths, strict, missing),
        Command::LibExports { lib, list } => inspect::lib_exports(&lib, list),
        Command::ShaderInfo {
            paths,
            verbose,
            disasm,
        } => shader::run(paths, verbose || disasm, disasm),
        Command::Translate {
            paths,
            validate,
            pipelines,
            list,
            jobs,
            warm,
        } => {
            // `DARNER_VIEW_LIMIT=<null slot>`: translate as on a host whose view heap is capped
            if let Some(n) = view_limit_from_env(std::env::var("DARNER_VIEW_LIMIT").ok().as_deref()) {
                darner_shader::emit::set_view_heap_limit(n);
            }
            // `DARNER_HOST_WAVE=32`: translate as for a GPU whose waves are at most 32 lanes
            if let Some(n) = std::env::var("DARNER_HOST_WAVE").ok().and_then(|v| v.parse().ok()) {
                darner_shader::emit::set_host_max_wave(n);
            }
            let jobs = jobs.map(NonZeroUsize::get);
            let done = match warm {
                Some(file) => translate::warm(paths, &file, jobs),
                None => translate::run(paths, validate, pipelines, list, jobs),
            };
            #[cfg(windows)]
            win_runtime::trim_working_set();
            done
        }
        Command::Shaders { paths, jobs } => {
            let done = translate::precompile(paths, jobs.map(NonZeroUsize::get));
            #[cfg(windows)]
            win_runtime::trim_working_set();
            done
        }
        #[cfg(windows)]
        Command::Warm { jobs, limit, again, used, these } => {
            let done = warm::run(jobs, limit, again, used, these);
            win_runtime::trim_working_set();
            done
        }
        #[cfg(windows)]
        Command::Preload { paths, jobs, used, all } => {
            // The launcher and the F1 menu's restart pass it as a switch.
            let jobs = jobs
                .or_else(|| std::env::var("DARNER_PRELOAD_JOBS").ok()?.trim().parse().ok())
                .filter(|&n| n > 0);
            if let Some(n) = jobs {
                println!("Preloading on {n} threads at a time (DARNER_PRELOAD_JOBS / --jobs).");
            }
            play::explain_preload();
            // DARNER_PRELOAD_CONTROLS=1: the window's limit and pause arrive on stdin.
            preload_gate::start();
            // The whole title, as the window preloads it: none given (the configured folders), or
            // each one the title's folder. A subfolder or a file is part of it: not recorded below.
            let whole_title = paths.iter().all(|p| play::is_title_folder(p));
            translate::precompile(paths, jobs)?;
            let recorded = warm::used_pipelines_recorded()?;
            let used = preload_used(used, all, recorded);
            println!(
                "Pipeline warm-up: {}",
                if used {
                    "only pipelines used by earlier runs (--all warms every known pipeline)"
                } else if recorded {
                    "every known pipeline (--all)"
                } else {
                    "every known pipeline (no earlier run left a list of enough pipelines; --used skips the full warm-up)"
                }
            );
            warm::run(jobs, None, false, used, None)?;
            warm::into_library(jobs)?;
            // The translations and pipelines are made: their scratch memory goes back to Windows.
            win_runtime::trim_working_set();
            // Every known pipeline made, for the whole title: what the first start's preload
            // window runs, so recorded the same way (the next start of this darner.exe does not
            // preload again).
            // DARNER_WARM_SHARED: here in the environment only (the window's child gets it from the
            // start's settings, which `prepare` puts there), so given, not read again.
            if !used && whole_title {
                play::record_preload(warm::shared_on());
            }
            Ok(())
        }
        #[cfg(windows)]
        Command::ClearShaders => play::clear_shaders(),
        #[cfg(windows)]
        Command::Play(_) => unreachable!("handled above"),
        #[cfg(windows)]
        Command::GetDlss => play::get_dlss(),
        #[cfg(windows)]
        Command::GetFsr => play::get_fsr(),
        #[cfg(windows)]
        Command::GetD3d12 => play::get_d3d12(),
        #[cfg(windows)]
        Command::GetMfg => play::get_mfg(),
        #[cfg(windows)]
        Command::NvProfile { mb, remove, status, exes } => {
            let own = std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
            let exes = nvprofile::exe_names(own.as_deref(), &exes);
            if remove {
                nvprofile::remove()
            } else if status {
                nvprofile::status(&exes)
            } else {
                nvprofile::install(mb, &exes)
            }
        }
        #[cfg(windows)]
        Command::Pads { seconds } => {
            play::pad_settings();
            darner_hle::modules::gameinput::monitor_pads(seconds);
            Ok(())
        }
        #[cfg(windows)]
        Command::Repack { input, output, requests, entries, limit_gb, runtime, threads } => {
            repack::run(&input, &output, requests.as_deref(), entries.as_deref(), limit_gb, runtime.as_deref(), threads)
        }
        #[cfg(windows)]
        Command::PlayDefaults => {
            play::print_defaults();
            Ok(())
        }
        #[cfg(windows)]
        Command::ShaderModel => {
            // The card asked: the game's (`darner play` reads the last line, the model).
            if let Some(card) = darner_hle::streamline::adapter_name() {
                println!("card {card}");
            }
            let model = darner_hle::streamline::highest_shader_model();
            if let Some(core) = darner_hle::streamline::d3d12_core_path() {
                println!("runtime {}", core.display());
            }
            match model {
                Some((major, minor)) => println!("{major}.{minor}"),
                None => println!("none"),
            }
            Ok(())
        }
        #[cfg(windows)]
        Command::Rig { home, write, apply } => rig::run(home, write, apply),
        #[cfg(windows)]
        Command::HardwareRt => {
            match darner_hle::streamline::card_hardware_rt() {
                Some(true) => println!("dxr 1.1"),
                Some(false) => println!("no dxr 1.1"),
                None => println!("no device"),
            }
            match darner_hle::streamline::card_upload_heaps() {
                Some(true) => println!("gpu upload heaps"),
                Some(false) => println!("no gpu upload heaps"),
                None => {}
            }
            Ok(())
        }
        Command::Run {
            exe,
            unimplemented,
            strict,
            execute,
            console,
            stream_budget,
            card_budget,
            title_args,
        } => {
            darner_hle::runtime::set_title_args(title_args);
            // The port source's start options chosen in its settings menu, where the environment and the
            // command line leave them, and its two budgets (`run::ported_start`).
            #[cfg(windows)]
            {
                let (stream_budget, card_budget) = run::menu_choices(&exe, stream_budget, card_budget);
                run::ported_budgets(stream_budget, card_budget);
            }
            #[cfg(not(windows))]
            let _ = (stream_budget, card_budget);
            // MFG Unlocker named by the script launcher (`build-darner.ps1 -ForceMfg` sets
            // DARNER_MFG_UNLOCKER_DLL), loaded as `play` loads it: before the device and Streamline.
            // MFG Unlocker when the F1 menu (or darner-settings.txt) turned it on: `darner play`
            // names the DLL itself in `DARNER_MFG_UNLOCKER_DLL`, while this path — what
            // scripts\build-darner.ps1 and the Steam program that runs it use — only ever set
            // `DARNER_MFG_UNLOCKER=1`, so the mod was on in the settings and never loaded in the
            // game. Only a start that runs the title loads it (`darner run` without `--execute`
            // binds the image and stops).
            // (A DLL the launcher names wins: one MFG Unlocker, not two.)
            #[cfg(windows)]
            if execute {
                // The mods folder (off unless DARNER_MODS=1), only when the title is executed:
                // `darner run` without `--execute` binds the image and loads no third-party code.
                load_mods_and_mfg(|| {
                    if std::env::var_os("DARNER_MFG_UNLOCKER_DLL").is_some_and(|v| !v.is_empty()) {
                        play::load_mfg();
                    } else {
                        play::load_mfg_from_menu();
                    }
                });
            }
            run::run(&exe, unimplemented, strict, execute, console)
        }
        #[cfg(all(windows, feature = "diagnostics"))]
        Command::Replay(options) => replay::run(options),
        Command::Config => show_config(),
        #[cfg(windows)]
        // The port source's zip (the Windows user name taken out of the logs) with DARNER_PORTED_ZIP_LOGS=1.
        Command::ZipLogs => {
            if std::env::var("DARNER_PORTED_ZIP_LOGS").is_ok_and(|v| v.trim() == "1") {
                ziplogs::run()
            } else {
                zip_logs()
            }
        }
        #[cfg(windows)]
        Command::UpscalerCheck { output, device, present, validate, iterations, validate_framegen, lifecycle, frames, focus_wait, combined } => {
            let size = output
                .split_once(['x', 'X'])
                .and_then(|(w, h)| Some([w.trim().parse().ok()?, h.trim().parse().ok()?]))
                .ok_or_else(|| anyhow::anyhow!("--output {output}: not <width>x<height>"))?;
            let lines = if combined {
                darner_hle::streamline::combined_check(size, frames, lifecycle, focus_wait).map_err(anyhow::Error::msg)?
            } else if validate_framegen {
                darner_hle::streamline::framegen_check(size, frames, lifecycle, focus_wait).map_err(anyhow::Error::msg)?
            } else if validate {
                darner_hle::streamline::verified_check(size, iterations).map_err(anyhow::Error::msg)?
            } else {
                darner_hle::streamline::check(size, device || present, present)
            };
            for line in lines {
                println!("{line}");
            }
            Ok(())
        }
    }
}

/// `darner zip-logs`: the logs for a report in one zip (`darner_hle::log_zip`).
#[cfg(windows)]
fn zip_logs() -> Result<()> {
    use anyhow::Context;
    use darner_hle::log_zip;
    let home = log_zip::home().context("no %LOCALAPPDATA% (or DARNER_HOME) to find the logs in")?;
    let data = darner_core::Config::load()?.data_dir;
    let (zip, names) = log_zip::make(&home, &log_zip::titles_in(&data), None)
        .with_context(|| format!("zipping the logs in {} and {}", home.join("logs").display(), data.display()))?;
    for name in &names {
        println!("in the zip: {name}");
    }
    if names.is_empty() {
        println!("No log file is in the zip.");
    }
    let size = std::fs::metadata(&zip).map_or(0, |m| m.len());
    println!("Logs zipped ({} KB): {}", size.div_ceil(1024), zip.display());
    println!("Attach this zip to your issue.");
    log_zip::show(&zip);
    Ok(())
}

fn show_config() -> Result<()> {
    let cfg = darner_core::Config::load()?;
    let status = |p: &Option<PathBuf>| match p {
        Some(p) if p.exists() => format!("{}", p.display()),
        Some(p) => format!("{}  (does not exist)", p.display()),
        None => "(not set)".to_owned(),
    };
    println!(
        "config file : {}",
        cfg.source
            .as_ref()
            .map_or("(none)".into(), |p| p.display().to_string())
    );
    // The display language (from the port source).
    let tag = darner_core::i18n::language();
    let lang_name = darner_core::i18n::language_name(tag).unwrap_or(tag);
    println!("language    : {tag} ({lang_name})");
    println!("game_dir    : {}", status(&cfg.game_dir));
    println!("cache_dir   : {}", cfg.cache_dir.display());
    println!("data_dir    : {}", cfg.data_dir.display());
    if let Some(pages) = &cfg.physical_pages_dir {
        println!("physical_pages_dir : {}", pages.display());
    }
    for t in &cfg.test_titles {
        println!("test_title  : {}", status(&Some(t.clone())));
    }
    report_policy_violations(cfg.configured_paths(), |line| println!("{line}"))
}

fn report_policy_violations<P: AsRef<Path>>(
    paths: impl IntoIterator<Item = P>,
    mut report: impl FnMut(&str),
) -> Result<()> {
    let mut violations = 0;
    for path in paths {
        if let Err(e) = darner_core::ensure_outside_repo(path.as_ref()) {
            report(&format!("POLICY VIOLATION: {e}"));
            violations += 1;
        }
    }
    anyhow::ensure!(
        violations == 0,
        "configuration has {violations} policy violation(s)"
    );
    Ok(())
}

#[cfg(windows)]
const fn preload_used(requested: bool, all: bool, recorded: bool) -> bool {
    !all && (requested || recorded)
}

/// Paths given on the command line, or the configured game + test titles.
pub(crate) fn default_paths(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if !paths.is_empty() {
        return Ok(paths);
    }
    let cfg = darner_core::Config::load()?;
    let all: Vec<PathBuf> = cfg.game_dir.into_iter().chain(cfg.test_titles).collect();
    anyhow::ensure!(
        !all.is_empty(),
        "no paths given and none configured (see darner.example.toml)"
    );
    Ok(all)
}

/// Parses the diagnostic null-slot override. Trim shell-added whitespace, as other DARNER switches do.
fn view_limit_from_env(value: Option<&str>) -> Option<u32> {
    value.and_then(|value| value.trim().parse().ok())
}

#[cfg(test)]
mod view_limit_tests {
    use super::view_limit_from_env;

    #[test]
    fn view_limit_accepts_shell_whitespace() {
        assert_eq!(view_limit_from_env(Some(" 1024 ")), Some(1024));
        assert_eq!(view_limit_from_env(Some("1024 ")), Some(1024));
        assert_eq!(view_limit_from_env(Some("\t1024\n")), Some(1024));
    }

    #[test]
    fn view_limit_ignores_missing_or_invalid_values() {
        for value in [None, Some(""), Some("   "), Some("abc"), Some("4294967296")] {
            assert_eq!(view_limit_from_env(value), None, "{value:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Cli, Command};
    use clap::Parser;

    const SHADER_COMMANDS: &[&[&str]] = &[
        &["translate", "synthetic-input"],
        &["translate", "synthetic-input", "--warm", "synthetic-hashes"],
        &["shaders", "synthetic-input"],
    ];

    /// #324: options with no command are play's; a command or a look at the
    /// help is left as it is.
    #[cfg(windows)]
    #[test]
    fn options_alone_are_plays() {
        let with = |a: &[&str]| -> Vec<String> {
            super::with_play(a.iter().map(Into::into).collect()).iter().map(|a| a.to_string_lossy().into_owned()).collect()
        };
        assert_eq!(with(&["darner"]), ["darner", "play"]);
        assert_eq!(with(&["darner", "--set", "DARNER_X=1"]), ["darner", "play", "--set", "DARNER_X=1"]);
        assert_eq!(with(&["darner", "play", "--set", "DARNER_X=1"]), ["darner", "play", "--set", "DARNER_X=1"]);
        assert_eq!(with(&["darner", "--help"]), ["darner", "--help"]);
        assert_eq!(with(&["darner", "preload"]), ["darner", "preload"]);
        assert_eq!(with(&["darner", "--language", "zh-CN", "preload"]), ["darner", "--language", "zh-CN", "preload"]);
        assert_eq!(with(&["darner", "--language=zh-CN", "--help"]), ["darner", "--language=zh-CN", "--help"]);
        assert_eq!(with(&["darner", "--language=zh-CN", "--set", "DARNER_X=1"]), ["darner", "--language=zh-CN", "play", "--set", "DARNER_X=1"]);
        assert!(Cli::try_parse_from(with(&["darner", "--set", "DARNER_TEX_PARK_MAX_MB=3072"])).is_ok());
    }

    fn parse_shader_jobs(args: &[&str], job_args: &[&str]) -> Result<Option<usize>, clap::Error> {
        let cli = Cli::try_parse_from(
            std::iter::once("darner")
                .chain(args.iter().copied())
                .chain(job_args.iter().copied()),
        )?;
        match cli.command {
            Command::Translate { jobs, .. } | Command::Shaders { jobs, .. } => {
                Ok(jobs.map(usize::from))
            }
            _ => unreachable!("expected a shader command"),
        }
    }

    #[test]
    fn shader_jobs_reject_zero() {
        let mut accepted = Vec::new();
        for args in SHADER_COMMANDS {
            match parse_shader_jobs(args, &["--jobs", "0"]) {
                Ok(jobs) => accepted.push((args, jobs)),
                Err(error) => {
                    assert_eq!(error.exit_code(), 2, "{args:?}: {error}");
                    assert!(error.to_string().contains("--jobs"), "{error}");
                }
            }
        }
        assert!(accepted.is_empty(), "accepted --jobs 0: {accepted:?}");
    }

    #[test]
    fn shader_jobs_reject_negative_and_overflow() {
        let overflow = format!("{}0", usize::MAX);
        for args in SHADER_COMMANDS {
            for job_args in [&["--jobs=-1"][..], &["--jobs", &overflow]] {
                let error = parse_shader_jobs(args, job_args).expect_err("invalid worker count");
                assert_eq!(error.exit_code(), 2, "{args:?} {job_args:?}: {error}");
                assert!(error.to_string().contains("--jobs"), "{error}");
            }
            assert!(parse_shader_jobs(args, &["--jobs", "-1"]).is_err());
        }
    }

    #[test]
    fn shader_jobs_preserve_positive_values_and_defaults() {
        let maximum = usize::MAX.to_string();
        for args in SHADER_COMMANDS {
            assert_eq!(parse_shader_jobs(args, &[]).unwrap(), None, "{args:?}");
            for (value, expected) in [("1", 1), ("4", 4), (maximum.as_str(), usize::MAX)] {
                assert_eq!(
                    parse_shader_jobs(args, &["--jobs", value]).unwrap(),
                    Some(expected),
                    "{args:?}"
                );
            }
        }
    }

    use std::path::Path;

    #[test]
    fn config_policy_reports_all_violations() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let paths = [root.join("cache"), root.join("data")];
        let mut lines = Vec::new();
        let error = super::report_policy_violations(&paths, |line| {
            lines.push(line.to_owned());
        })
        .unwrap_err();

        assert_eq!(lines.len(), 2);
        assert!(lines
            .iter()
            .all(|line| line.starts_with("POLICY VIOLATION: ")));
        assert!(error.to_string().contains('2'));
    }

    #[test]
    fn config_policy_accepts_outside_paths() {
        let outside = std::env::temp_dir().join("darner-config-policy-outside");
        let mut lines = Vec::new();
        super::report_policy_violations([&outside], |line| lines.push(line.to_owned())).unwrap();
        assert!(lines.is_empty());
    }

    #[test]
    fn config_policy_checks_physical_pages_dir() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let outside = std::env::temp_dir().join("darner-config-policy-outside");
        let cfg = darner_core::Config {
            game_dir: None,
            physical_pages_dir: Some(root.join("pages")),
            cache_dir: outside.join("cache"),
            data_dir: outside.join("data"),
            test_titles: Vec::new(),
            source: None,
        };
        let mut lines = Vec::new();
        let error = super::report_policy_violations(cfg.configured_paths(), |line| {
            lines.push(line.to_owned());
        })
        .unwrap_err();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(error.to_string().contains('1'), "{error}");
    }

    /// Real Windows is not Wine, so the Direct3D 12 check still runs here.
    /// Under Wine, ntdll has the export the check looks for.
    #[test]
    fn windows_is_not_wine() {
        let ntdll = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\ntdll.dll");
        let wine = std::fs::read(ntdll).is_ok_and(|bytes| bytes.windows(16).any(|name| name == b"wine_get_version"));
        assert_eq!(super::on_wine(), wine);
    }

    /// A D3D12Core.dll's `VS_FIXEDFILEINFO`: signature, structure version, then
    /// the file version's high and low words (1.620.2.0 here).
    fn core_bytes(major: u32, minor: u32) -> Vec<u8> {
        let mut b = vec![0u8; 40];
        for w in [0xFEEF_04BD_u32, 0x0001_0000, (major << 16) | minor, 2 << 16] {
            b.extend_from_slice(&w.to_le_bytes());
        }
        b.extend_from_slice(&[0u8; 16]);
        b
    }

    #[test]
    fn agility_versions_are_read_from_the_file() {
        assert_eq!(super::agility_version(&core_bytes(1, 620)), Some(620));
        assert_eq!(super::agility_version(&core_bytes(1, 614)), Some(614));
        // Windows' own D3D12Core.dll (10.0.x) and files without the structure are not one.
        assert_eq!(super::agility_version(&core_bytes(10, 0)), None);
        assert_eq!(super::agility_version(&[0u8; 64]), None);
        assert_eq!(super::agility_version(&core_bytes(1, 620)[..48]), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_own_runtime_tells_its_version() {
        let system = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap();
        if let Ok(dll) = std::fs::read(system.join("System32").join("D3D12Core.dll")) {
            let v = super::exported_sdk_version(&dll).expect("System32's D3D12Core.dll exports D3D12SDKVersion");
            // Older Windows runtimes may export versions below 4.
            assert_eq!(super::os_runtime(), v.min(614));
        }
        assert_eq!(super::exported_sdk_version(&[0u8; 64]), None);
        assert_eq!(super::exported_sdk_version(b"MZ"), None);
    }

    /// A copy of Windows' own Direct3D 12 beside the program is set aside for
    /// System32's (#1035); a `d3d12.dll` there that is not Windows' (vkd3d-proton
    /// under Wine, a wrapper), other DLLs and other notifications are left to the
    /// delay-load helper, as before.
    #[cfg(windows)]
    #[test]
    fn a_copy_of_windows_own_direct3d_12_is_set_aside_for_system32s() {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetModuleFileNameW(module: *mut std::ffi::c_void, name: *mut u16, size: u32) -> u32;
        }
        let pre = super::DLI_NOTE_PRE_LOAD_LIBRARY;
        assert!(super::loads_system32s(pre, b"D3D12.dll", true) && super::loads_system32s(pre, b"d3d12.dll", true));
        assert!(!super::loads_system32s(pre, b"d3d12.dll", false), "nothing beside it, or not Windows' own");
        assert!(!super::loads_system32s(pre, b"dxgi.dll", true) && !super::loads_system32s(pre, b"D3D12Core.dll", true));
        assert!(!super::loads_system32s(0, b"d3d12.dll", true), "dliStartProcessing is not a load");

        // Windows' own file reads as one; a version resource of its numbering
        // without Microsoft's name, Microsoft's name in another numbering, and
        // no version resource do not.
        let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        let own = std::fs::read(system.join("d3d12.dll")).unwrap();
        // Under Wine, System32's d3d12.dll is vkd3d-proton's, not Windows' own.
        let windows_own = if super::on_wine() { None } else { Some(10) };
        assert_eq!(super::windows_d3d12_version(&own).map(|v| v[0]), windows_own);
        let fixed = |v: [u32; 4]| -> Vec<u8> {
            let mut b = vec![0u8; 40];
            for w in [0xFEEF_04BD_u32, 0x0001_0000, (v[0] << 16) | v[1], (v[2] << 16) | v[3]] {
                b.extend_from_slice(&w.to_le_bytes());
            }
            b.extend_from_slice(&[0u8; 16]);
            b
        };
        let company: Vec<u8> = "Microsoft Corporation".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let windows_10_2004 = [fixed([10, 0, 19041, 423]), company.clone()].concat();
        assert_eq!(super::windows_d3d12_version(&windows_10_2004), Some([10, 0, 19041, 423]));
        assert_eq!(super::windows_d3d12_version(&fixed([10, 0, 19041, 423])), None);
        assert_eq!(super::windows_d3d12_version(&[fixed([2, 13, 0, 0]), company].concat()), None);
        assert_eq!(super::windows_d3d12_version(b"not a dll"), None);

        // and what the hook then loads is System32's
        let module = super::system32_d3d12();
        assert!(!module.is_null());
        let mut buf = [0u16; 1024];
        // SAFETY: a loaded module, its file name into a buffer of the given size.
        let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
        let path = String::from_utf16_lossy(&buf[..len]).to_ascii_lowercase();
        assert_eq!(path, system.join("d3d12.dll").to_string_lossy().to_ascii_lowercase());
    }

    #[cfg(windows)]
    #[test]
    fn preload_prefers_used_pipelines_once_a_list_exists() {
        assert!(!super::preload_used(false, false, false));
        assert!(super::preload_used(false, false, true));
        assert!(super::preload_used(true, false, false));
        assert!(!super::preload_used(false, true, true));
        assert!(!super::preload_used(true, true, true));
    }

    #[cfg(windows)]
    #[test]
    fn preload_used_and_all_are_mutually_exclusive() {
        use clap::Parser;

        assert!(super::Cli::try_parse_from(["darner", "preload", "--used", "--all"]).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn play_preload_and_dlss_lookahead_parsing_covers_all_forms() {
        let parse = |args: &[&str]| {
            let normalized = super::with_play(args.iter().map(Into::into).collect());
            let cli = super::Cli::try_parse_from(normalized).expect("cli parses");
            let super::Command::Play(opts) = cli.command else {
                panic!("expected Play command");
            };
            opts
        };

        let a = parse(&["darner", "play", "--preload"]);
        assert_eq!(a.preload, Some(crate::play::PreloadMode::All));

        let b = parse(&["darner", "play", "--preload", "--dlss", "ultraperformance"]);
        assert_eq!(b.preload, Some(crate::play::PreloadMode::All));
        assert_eq!(b.dlss, "ultraperformance");

        let c = parse(&["darner", "play", "--preload", "all", "--dlss", "ultra", "performance"]);
        assert_eq!(c.preload, Some(crate::play::PreloadMode::All));
        assert_eq!(c.dlss, "ultraperformance");

        let d = parse(&["darner", "play", "--preload=all"]);
        assert_eq!(d.preload, Some(crate::play::PreloadMode::All));

        let e = parse(&["darner", "play", "--preload", "hot"]);
        assert_eq!(e.preload, Some(crate::play::PreloadMode::Hot));

        let f = parse(&["darner", "play", "--preload", r"C:\game\game.exe"]);
        assert_eq!(f.preload, Some(crate::play::PreloadMode::All));
        assert_eq!(f.exe, Some(std::path::PathBuf::from(r"C:\game\game.exe")));
    }

}

#[cfg(test)]
mod budget_tests {
    use super::{Cli, parse_budget_mb};
    use clap::Parser;

    #[test]
    fn budget_parser_accepts_positive_values_without_shift_overflow() {
        assert_eq!(parse_budget_mb("1").unwrap(), 1);
        assert_eq!(parse_budget_mb("1048576").unwrap(), 1_048_576);
        assert!(parse_budget_mb("0").is_err());
        assert!(parse_budget_mb("1048577").is_err());
        assert!(parse_budget_mb("18446744073709551615").is_err());
    }

    #[test]
    fn run_budgets_reject_zero_and_values_above_one_tib() {
        for option in ["--stream-budget", "--card-budget"] {
            for value in ["0", "1048577"] {
                let parsed = Cli::try_parse_from(["darner", "run", "game.exe", option, value]);
                assert!(parsed.is_err(), "{option} {value} should be rejected");
            }
        }
        assert!(
            Cli::try_parse_from(["darner", "run", "game.exe", "--stream-budget", "1048576", "--card-budget", "1"]).is_ok()
        );
    }
}
