//! Instructions the console's CPU (Zen 2) has and an Intel PC's lacks, emulated: the title's
//! code raises STATUS_ILLEGAL_INSTRUCTION on them (the title zeroes memory with a `clzero` loop at
//! its first frames), and the vectored handler steps over them here.
//!
//! Ported from XCL (github.com/ivall/xcl, GPL-2.0-only): `insn.rs` (decoder, as
//! `console_insn_decode.rs`, unchanged) and `eh.rs` `emulate_console_only`.
//!
//! A second thread can fault before the first replaces an instruction, but reach the handler
//! after the replacement is installed (#2393). Take a snapshot under the patch lock and
//! resume only through a replacement recorded at that address whose bytes still match.
//!
//! The places a known build's hook tables name (`darner_game::hooks`, `console_places`) are
//! replaced before any thread of the title runs ([`replace_known`]), with the replacement
//! their first fault would install; every other place that still faults in the title's code
//! is logged once with its offset and bytes, so that the table can be completed.
//!
//! Nothing is replaced that this CPU runs ([`replaces`], one gate for both paths): on an AMD
//! CPU with SSE4a, CLZERO and MONITORX the title's own instructions are the best
//! implementation and never fault. The wait pair becomes `umonitor` and a timed `umwait` where
//! the CPU has WAITPKG ([`wait_form`]); before, `pause` and `Sleep(0)` burnt a core while one
//! of the title's threads waited (19 % of that thread's time).

#[path = "console_insn_decode.rs"]
mod decode;

use crate::{ConsoleKind, ConsolePlace};
use decode::ConsoleOnly;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use windows_sys::Win32::System::Diagnostics::Debug::CONTEXT;

const CONTINUE_EXECUTION: i32 = -1;

/// Whether what Windows said about memory is remembered per thread (the regions it found
/// writable, the code bytes it found readable) and not asked again at every emulated
/// instruction. A query walks the pages of the region it answers for: asked from outside, it
/// took 2-9 ms in the title's heaps of 0.6-2.2 GB and 89 ms in its 6.2 GB page pool (run 30),
/// and the title zeroes blocks of them with `clzero` loops all through a frame: six of its
/// threads spent 25-78 % of their time inside that query (runs 29 and 30), about 27 s of
/// processor time in Windows per 9 s frame. On by default; `DARNER_CLZERO_ASK=1` asks every
/// time, as before.
fn remembers() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_CLZERO_ASK").is_none_or(|v| v != "1"))
}

/// Answers a remembered region gives before Windows is asked about it again: one freed or
/// protected meanwhile is forgotten then.
const ANSWERS: u32 = 4096;

thread_local! {
    /// The regions Windows last said are committed and writable (start, end), newest first,
    /// and the answers they gave since they were emptied.
    static WRITABLE: Cell<([(usize, usize); 4], u32)> = const { Cell::new(([(0, 0); 4], 0)) };
    /// Faulting addresses and the code bytes found readable there, newest first.
    static CODE: Cell<[(usize, usize); 8]> = const { Cell::new([(0, 0); 8]) };
}

/// Instructions emulated, the times Windows was asked about memory for them, and the bytes
/// `clzero` loops zeroed, since the start.
static EMULATED: AtomicU64 = AtomicU64::new(0);
static ASKED: AtomicU64 = AtomicU64::new(0);
static ZEROED: AtomicU64 = AtomicU64::new(0);

/// Whether `monitorx` and `mwaitx` are replaced in the title's code the first time they fault
/// (`monitorx` by a 3-byte no-op, `mwaitx` by `pause` and a no-op), so that they never fault
/// again. Emulated, each pass of such a wait loop is two trips into Windows and back, through
/// every vectored handler, and no lighter a wait for it: the emulation does no more than
/// `pause` either, and the loop looks at its value again after it. On by default;
/// `DARNER_PATCH_WAITS=0` emulates each time, as before.
fn patches_waits() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_PATCH_WAITS").is_none_or(|v| v != "0"))
}

/// What replaces the 3 bytes of a wait instruction.
fn wait_patch(what: ConsoleOnly) -> Option<[u8; 3]> {
    match what {
        ConsoleOnly::Monitorx => Some([0x0f, 0x1f, 0x00]),
        ConsoleOnly::Mwaitx => Some([0xf3, 0x90, 0x90]),
        _ => None,
    }
}

/// What this CPU has of the console's instructions, and of Intel's user-mode waits.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Cpu {
    /// SSE4a (`extrq`, `insertq`): CPUID 0x80000001 ECX bit 6.
    sse4a: bool,
    /// CLZERO: CPUID 0x80000008 EBX bit 0.
    clzero: bool,
    /// MONITORX (`monitorx`, `mwaitx`): CPUID 0x80000001 ECX bit 29.
    monitorx: bool,
    /// WAITPKG (`umonitor`, `umwait`, `tpause`): CPUID 7.0 ECX bit 5.
    waitpkg: bool,
}

impl Cpu {
    fn this() -> Cpu {
        use std::arch::x86_64::{__cpuid, __cpuid_count};
        static CPU: std::sync::OnceLock<Cpu> = std::sync::OnceLock::new();
        *CPU.get_or_init(|| {
            let ext = __cpuid(0x8000_0000).eax;
            let e1 = if ext >= 0x8000_0001 { __cpuid(0x8000_0001).ecx } else { 0 };
            let e8 = if ext >= 0x8000_0008 { __cpuid(0x8000_0008).ebx } else { 0 };
            Cpu {
                sse4a: e1 & (1 << 6) != 0,
                clzero: e8 & 1 != 0,
                monitorx: e1 & (1 << 29) != 0,
                waitpkg: __cpuid(0).eax >= 7 && __cpuid_count(7, 0).ecx & (1 << 5) != 0,
            }
        })
    }
}

/// Whether a place of `kind` is replaced on `cpu`: only where the CPU lacks the instruction
/// (where it has it, the title's code never faults there and stays exactly as it is). The one
/// gate of [`replace_known`] and of the first fault, so that the two never disagree.
fn replaces(kind: ConsoleKind, cpu: Cpu) -> bool {
    match kind {
        ConsoleKind::Insertq | ConsoleKind::Extrq => !cpu.sse4a,
        ConsoleKind::ClzeroLoop => !cpu.clzero,
        ConsoleKind::Monitorx | ConsoleKind::Mwaitx | ConsoleKind::MonitorxMov | ConsoleKind::MwaitxMov => !cpu.monitorx,
    }
}

/// What the wait pair of the table's 6-byte places becomes on a CPU without MONITORX.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitForm {
    /// `umonitor rax` and a `umwait` until the `mwaitx`'s timeout, in stubs
    /// ([`umonitor_stub`], [`umwait_stub`]).
    Umwait,
    /// A 3-byte no-op and `pause` in place ([`wait_patch`]), as before WAITPKG was used.
    Pause,
}

/// The [`WaitForm`] for `cpu` and `DARNER_WAIT_INSN` (`asked`: unset, `auto` or `umwait`:
/// `umwait` where the CPU has WAITPKG; `pause`: the form before), and why.
fn wait_form(cpu: Cpu, asked: Option<&str>) -> (WaitForm, &'static str) {
    match asked {
        Some("pause") => (WaitForm::Pause, "DARNER_WAIT_INSN=pause"),
        _ if cpu.waitpkg => (WaitForm::Umwait, "this CPU has WAITPKG"),
        _ => (WaitForm::Pause, "this CPU lacks WAITPKG"),
    }
}

/// `mov rdx, [rdi]`: what follows each wait of the title's pair (the 6-byte kinds).
const MOV_RDX_RDI: [u8; 3] = [0x48, 0x8b, 0x17];
/// `mov ecx, 2; xor eax, eax`: what comes before the title's `mwaitx` (timer on, timeout in
/// EBX), which [`umwait_stub`] relies on.
const TIMED_MWAITX: [u8; 7] = [0xb9, 0x02, 0x00, 0x00, 0x00, 0x31, 0xc0];

/// `umonitor rax` and the relocated `mov rdx, [rdi]` as code at `stub`, then a jump back past
/// the 6 bytes at `at`. Registers and flags as `monitorx` leaves them (unchanged).
fn umonitor_stub(at: usize, stub: usize) -> Option<Vec<u8>> {
    let mut code = vec![0xf3, 0x0f, 0xae, 0xf0]; // umonitor rax
    code.extend(MOV_RDX_RDI);
    code.extend(jump(stub + code.len(), at + 6)?);
    Some(code)
}

/// A `umwait` until EBX TSC ticks from now (the deadline of the `mwaitx` at `at`, timer on)
/// and the relocated `mov rdx, [rdi]` as code at `stub`, then a jump back past the 6 bytes at
/// `at`. Every register and the flags come out as `mwaitx` leaves them (unchanged): RAX, RCX,
/// RDX and the flags are kept on the stack meanwhile (Windows has no red zone; no call).
fn umwait_stub(at: usize, stub: usize) -> Option<Vec<u8>> {
    let mut code = vec![
        0x9c, // pushfq
        0x50, // push rax
        0x51, // push rcx
        0x52, // push rdx
        0x0f, 0x31, // rdtsc
        0x48, 0xc1, 0xe2, 0x20, // shl rdx, 32
        0x48, 0x09, 0xd0, // or rax, rdx
        0x89, 0xd9, // mov ecx, ebx (zero-extended)
        0x48, 0x01, 0xc8, // add rax, rcx
        0x48, 0x89, 0xc2, // mov rdx, rax
        0x48, 0xc1, 0xea, 0x20, // shr rdx, 32 (the deadline in edx:eax)
        0x31, 0xc9, // xor ecx, ecx (C0.2)
        0xf2, 0x0f, 0xae, 0xf1, // umwait ecx
        0x5a, // pop rdx
        0x59, // pop rcx
        0x58, // pop rax
        0x9d, // popfq
    ];
    code.extend(MOV_RDX_RDI);
    code.extend(jump(stub + code.len(), at + 6)?);
    Some(code)
}

/// Replaces the 6-byte wait place at `at` (`code`: the wait and `mov rdx, [rdi]`) by a jump to
/// its [`umonitor_stub`] or [`umwait_stub`]: whether it did.
///
/// # Safety
/// `at` is in the title's code, which stays mapped, and no thread runs there; the CPU has
/// WAITPKG; for `mwaitx`, [`TIMED_MWAITX`] comes right before it.
unsafe fn patch_wait_mov(at: usize, code: &[u8], what: ConsoleOnly) -> bool {
    if code.len() != 6 || (at & 15) + 6 > 16 {
        return false;
    }
    let stub = match what {
        ConsoleOnly::Monitorx => put_stub(at, |stub| umonitor_stub(at, stub)),
        ConsoleOnly::Mwaitx => put_stub(at, |stub| umwait_stub(at, stub)),
        _ => None,
    };
    let Some(stub) = stub else { return false };
    let Some(jump) = jump(at, stub) else { return false };
    let mut new = [0x90u8; 6];
    new[..5].copy_from_slice(&jump);
    // SAFETY: as this function's contract; the stub does what the two instructions do.
    unsafe { patch(at, code, &new, stub) }
}

/// Whether a `clzero` loop ([`ConsoleOnly::ClzeroLoop`]) is replaced the first time it faults
/// by a jump to the same loop with plain stores ([`clzero_stub`]). Run cpu-5 (the dorm): 25,000
/// exceptions a second, 2,100 a frame, at five such loops of one function of the title, for
/// some kilobytes each; ten times what the wait instructions raised. On by default;
/// `DARNER_PATCH_CLZERO=0` emulates each time, as before.
fn patches_clzero() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_PATCH_CLZERO").is_none_or(|v| v != "0"))
}

/// `jmp rel32` at `at` to `to`, if it reaches.
pub(crate) fn jump(at: usize, to: usize) -> Option<[u8; 5]> {
    let rel = i32::try_from(to as i64 - (at as i64 + 5)).ok()?;
    let [a, b, c, d] = rel.to_le_bytes();
    Some([0xe9, a, b, c, d])
}

/// The `clzero` loop of 12 bytes at `at` with plain stores, as code at `stub`: every register
/// and the flags come out as the loop leaves them. `cmp` is its `cmp rax, reg` (3 bytes, the
/// register not `rax`), `None` for another form. (The scratch register is saved on the stack
/// and back before the compare, whose register it may be.)
fn clzero_stub(at: usize, stub: usize, cmp: [u8; 3]) -> Option<Vec<u8>> {
    if !matches!(cmp[0], 0x48 | 0x4c) || cmp[1] != 0x39 || cmp[2] & 0xc7 != 0xc0 || (cmp[0] == 0x48 && cmp[2] == 0xc0) {
        return None;
    }
    let mut code = vec![
        0x51, // push rcx
        0x48, 0x89, 0xc1, // mov rcx, rax
        0x48, 0x83, 0xe1, 0xc0, // and rcx, -64
    ];
    for k in 0..8 {
        code.extend([0x48, 0xc7, 0x41, k * 8, 0, 0, 0, 0]); // mov qword [rcx + 8k], 0
    }
    code.push(0x59); // pop rcx
    code.extend([0x48, 0x83, 0xc0, 0x40]); // add rax, 0x40
    code.extend(cmp);
    let back = -(code.len() as i64 + 2);
    code.extend([0x72, i8::try_from(back).ok()? as u8]); // jb the start
    let end = stub + code.len();
    code.extend(jump(end, at + 12)?);
    Some(code)
}

/// Whether SSE4a `extrq` / `insertq` with immediate length and index are replaced the first
/// time they fault by a jump to the same operation in SSE2 ([`sse4a_stub`]). Run 19:19 of
/// 2026-11-28: one `insertq xmm0, xmm1, 16, 16` faulted about 3,700 times a second.
///
/// Off by default (`DARNER_PATCH_SSE4A=1` turns it on): on Intel, a second thread that
/// reaches the instruction while the first is replacing it can still end the run with
/// `0xc000001d` (#2393, #3775). The late-fault fix (#2585) makes that much rarer but not
/// impossible; emulating each time never crashes this way.
fn patches_sse4a() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_PATCH_SSE4A").is_some_and(|v| v == "1"))
}

/// `op xmm(reg), xmm(rm)` with `prefix`.
fn xmm_rr(prefix: u8, op: &[u8], reg: u8, rm: u8) -> Vec<u8> {
    let rex = 0x40 | (reg >> 3 & 1) << 2 | (rm >> 3 & 1);
    let mut code = vec![prefix];
    if rex != 0x40 {
        code.push(rex);
    }
    code.push(0x0f);
    code.extend(op);
    code.push(0xc0 | (reg & 7) << 3 | (rm & 7));
    code
}

/// `op xmm(reg), [rsp]` with `prefix`.
fn xmm_rsp(prefix: u8, op: u8, reg: u8) -> Vec<u8> {
    let mut code = vec![prefix];
    if reg >= 8 {
        code.push(0x44);
    }
    code.extend([0x0f, op, 0x04 | (reg & 7) << 3, 0x24]);
    code
}

/// SSE4a `extrq` / `insertq` with immediate length and index as SSE2 code at `stub`, then a
/// jump back past the `len` bytes of the instruction at `at`: the low quadword as
/// [`decode::extrq`] / [`decode::insertq`] give it, the high one zeroed, as the emulation does.
/// Registers other than the destination and the flags come out unchanged (`insertq` borrows a
/// third XMM register, kept on the stack meanwhile).
fn sse4a_stub(at: usize, len: usize, what: ConsoleOnly, stub: usize) -> Option<Vec<u8>> {
    let ones = |l: u8| match l & 63 {
        0 => u64::MAX,
        l => (1u64 << l) - 1,
    };
    // (instruction end, constant index) of each `pand xmm, [rip + constant]`.
    let mut fix = Vec::new();
    let mut code = Vec::new();
    let pand_const = |code: &mut Vec<u8>, fix: &mut Vec<(usize, usize)>, reg: u8, k: usize| {
        code.push(0x66);
        if reg >= 8 {
            code.push(0x44);
        }
        code.extend([0x0f, 0xdb, 0x05 | (reg & 7) << 3, 0, 0, 0, 0]);
        fix.push((code.len(), k));
    };
    let consts: Vec<u64> = match what {
        ConsoleOnly::Extrq { dst, src: None, len: l, idx } => {
            let mut shift = xmm_rr(0x66, &[0x73], 2, dst); // psrlq dst, idx
            shift.push(idx & 63);
            code.extend(shift);
            pand_const(&mut code, &mut fix, dst, 0);
            vec![ones(l)]
        }
        ConsoleOnly::Insertq { dst, src, reg: false, len: l, idx } => {
            let idx = idx & 63;
            let field = ones(l) << idx;
            let t = (0..16).find(|&r| r != dst && r != src)?;
            code.extend([0x48, 0x8d, 0x64, 0x24, 0xf0]); // lea rsp, [rsp - 16]
            code.extend(xmm_rsp(0xf3, 0x7f, t)); // movdqu [rsp], t
            code.extend(xmm_rr(0x66, &[0x6f], t, src)); // movdqa t, src
            pand_const(&mut code, &mut fix, t, 0);
            let mut shift = xmm_rr(0x66, &[0x73], 6, t); // psllq t, idx
            shift.push(idx);
            code.extend(shift);
            pand_const(&mut code, &mut fix, dst, 1);
            code.extend(xmm_rr(0x66, &[0xeb], dst, t)); // por dst, t
            code.extend(xmm_rsp(0xf3, 0x6f, t)); // movdqu t, [rsp]
            code.extend([0x48, 0x8d, 0x64, 0x24, 0x10]); // lea rsp, [rsp + 16]
            vec![ones(l), !field]
        }
        _ => return None,
    };
    code.extend(jump(stub + code.len(), at + len)?);
    // The constants 16-aligned (`pand` from memory wants it; the stub starts 16-aligned).
    code.resize(code.len().next_multiple_of(16), 0xcc);
    let base = code.len();
    for c in &consts {
        code.extend(c.to_le_bytes());
        code.extend(0u64.to_le_bytes());
    }
    for (end, k) in fix {
        let rel = i32::try_from(base + 16 * k - end).ok()?;
        code[end - 4..end].copy_from_slice(&rel.to_le_bytes());
    }
    Some(code)
}

/// Replaces the SSE4a instruction at `at`, whose `len` bytes are `code`, by a jump to its
/// [`sse4a_stub`]: whether it did.
///
/// # Safety
/// `at` is in the title's code, which stays mapped.
unsafe fn patch_sse4a(at: usize, code: &[u8], what: ConsoleOnly) -> bool {
    let len = code.len();
    if !(5..=8).contains(&len) || (at & 15) + len > 16 {
        return false;
    }
    let Some(stub) = put_stub(at, |stub| sse4a_stub(at, len, what, stub)) else {
        return false;
    };
    let Some(jump) = jump(at, stub) else { return false };
    let mut new = [0x90u8; 8];
    new[..5].copy_from_slice(&jump);
    // SAFETY: the title's code, where the instruction just faulted; the stub does what it does.
    unsafe { patch(at, code, &new[..len], stub) }
}

/// Room for [`clzero_stub`]s near the title's code: every region we reserved, with the bytes
/// used in it. A region that cannot reach a later `at` is kept, not freed or overwritten: code
/// already jumps to its stubs. We reserve another region near that address instead. The full
/// suite exposed this: a test that patched one page first left the one region too far away from
/// another test's page, so its loop was emulated but never replaced (`a jump` saw 0x0f).
static STUBS: std::sync::Mutex<Vec<(usize, usize)>> = std::sync::Mutex::new(Vec::new());
pub(crate) const STUBS_LEN: usize = 64 << 10;

/// Writes the stub `body` builds for its address into a [`STUBS`] region within reach of a
/// `jmp rel32` at `at` (a new region when none is): where it is. (Used for [`sse4a_stub`]s;
/// [`patch_clzero`] does the same with its own loop.)
fn put_stub(at: usize, body: impl FnOnce(usize) -> Option<Vec<u8>>) -> Option<usize> {
    let reach = |place: usize| jump(at, place).is_some() && jump(at, place + STUBS_LEN).is_some();
    let mut stubs = STUBS.lock().unwrap_or_else(|e| e.into_inner());
    let room = match stubs.iter().position(|&(place, used)| reach(place) && used + 256 <= STUBS_LEN) {
        Some(i) => i,
        None => {
            stubs.push((near(at)?, 0));
            stubs.len() - 1
        }
    };
    let (place, used) = &mut stubs[room];
    let stub = *place + *used;
    let body = body(stub)?;
    if *used + body.len() > STUBS_LEN {
        return None;
    }
    // SAFETY: inside the memory made for it, which nothing runs yet.
    unsafe { std::ptr::copy_nonoverlapping(body.as_ptr(), stub as *mut u8, body.len()) };
    if !flush_code(stub, body.len()) {
        return None;
    }
    *used += body.len().next_multiple_of(16);
    Some(stub)
}

/// Memory for code within reach of a `jmp rel32` at `at`.
pub(crate) fn near(at: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc};
    let at = at & !0xffff;
    (0x10_0000..0x7000_0000).step_by(0x10_0000).flat_map(|d| [at.checked_sub(d), at.checked_add(d)]).flatten().find_map(|place| {
        // SAFETY: reserves free memory at that address or fails.
        let got = unsafe { VirtualAlloc(place as *const _, STUBS_LEN, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) } as usize;
        (got != 0).then_some(got)
    })
}

/// Zeroes the 64-byte line at `line` with ordinary stores, for a line [`writable`] refused that
/// is committed or reserved all the same: write-protected on purpose, as the write-watch guards
/// over title memory make it (`darner-gpu`'s `watch`), whose vectored handler opens a guarded
/// block for the title's own stores. The console's `clzero` faults into such a handler as any
/// store does; here it is an illegal instruction that handler never sees, so refusing the line
/// left that exception unhandled and ended the run (`0xc000001d` 22 minutes into the opening on
/// an Intel CPU, the 12-byte loop). These stores fault inside this handler instead, the guard
/// opens the block and they complete, as [`writable_to`]'s remembered regions already rely on;
/// a fault nothing resolves ends the run, as the title's own store would. False, with nothing
/// written, for free memory: the exception stays the title's.
///
/// # Safety
/// The title owns the line, as it owns the line of the instruction being emulated.
unsafe fn zero_through_fault(line: usize) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain data filled in by the query.
    let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let found = unsafe { VirtualQuery(line as *const _, &mut m, size_of_val(&m)) } != 0;
    ASKED.fetch_add(1, Relaxed);
    if !found || (m.State != MEM_COMMIT && m.State != MEM_RESERVE) {
        return false;
    }
    let words = line as *mut u64;
    for i in 0..8 {
        // SAFETY: see the function's contract; a fault here is resolved by the runtime's
        // handlers or ends the run, as the title's own store would.
        unsafe { words.add(i).write_volatile(0) };
    }
    true
}

/// Replaces the `clzero` loop at `at`, whose 12 bytes are `code`: whether it did.
///
/// No thread is ever inside the loop's other instructions (the emulation does the whole loop
/// in one), so the five bytes of the jump may take the place of two of them.
///
/// # Safety
/// `at` is in the title's code, which stays mapped.
unsafe fn patch_clzero(at: usize, code: &[u8]) -> bool {
    let &[a, b, c, d, e, _, _, x, y, z, 0x72, 0xf4] = code else {
        return false;
    };
    // (a form the stub has, before any room is taken: a loop of another form would reserve a
    // region at every pass, as it faults again each time)
    if (at & 15) + 5 > 16 || clzero_stub(at, at, [x, y, z]).is_none() {
        return false;
    }
    let cmp = [x, y, z];
    let mut stubs = STUBS.lock().unwrap_or_else(|e| e.into_inner());
    // A region made for code elsewhere may be out of `jmp rel32` reach. Keep it for the code
    // that already uses it and find one that reaches this loop, reserving one if needed.
    let mut chosen = None;
    for (i, (place, used)) in stubs.iter().enumerate() {
        if *used >= STUBS_LEN {
            continue;
        }
        let stub = *place + *used;
        let Some(body) = clzero_stub(at, stub, cmp) else { continue };
        if body.len() > STUBS_LEN - *used {
            continue;
        }
        let Some(jump) = jump(at, stub) else { continue };
        chosen = Some((i, body, jump));
        break;
    }
    if chosen.is_none() {
        let Some(place) = near(at) else {
            return false;
        };
        let pair = (clzero_stub(at, place, cmp), jump(at, place));
        stubs.push((place, 0));
        let (Some(body), Some(jump)) = pair else {
            return false;
        };
        chosen = Some((stubs.len() - 1, body, jump));
    }
    let Some((i, body, jump)) = chosen else {
        return false;
    };
    let (place, used) = &mut stubs[i];
    let stub = *place + *used;
    // SAFETY: inside the memory made for it, which nothing runs yet.
    unsafe { std::ptr::copy_nonoverlapping(body.as_ptr(), stub as *mut u8, body.len()) };
    if !flush_code(stub, body.len()) {
        return false;
    }
    *used += body.len().next_multiple_of(16);
    // SAFETY: the title's code, where the loop just faulted; its stub is ready.
    unsafe { patch(at, &[a, b, c, d, e], &jump, stub) }
}

/// The aligned 16 bytes `word` around address `at` with the bytes at `at` replaced; `None`
/// where they do not all lie in those 16. (16 and not 8: the title's busiest one lies over the
/// end of its 8 and took 28,000 exceptions a second, run cpu-6.)
fn with_patch(word: u128, at: usize, patch: &[u8]) -> Option<u128> {
    let offset = at & 15;
    if offset + patch.len() > 16 {
        return None;
    }
    let mut bytes = word.to_le_bytes();
    bytes[offset..offset + patch.len()].copy_from_slice(patch);
    Some(u128::from_le_bytes(bytes))
}

struct Replacement {
    bytes: Box<[u8]>,
    resume: usize,
}

/// Serialises changing code protection, publishing replacements, and reading fault bytes.
static PATCHING: Mutex<BTreeMap<usize, Replacement>> = Mutex::new(BTreeMap::new());

fn flush_code(at: usize, len: usize) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a cache flush for the current process; the address is not a Rust reference.
    unsafe { FlushInstructionCache(GetCurrentProcess(), at as *const _, len) != 0 }
}

/// Replaces the bytes at `at`, which are `was`, by `new`, in one store that other threads
/// see whole: whether they are replaced now (not where they cross 16 aligned bytes, or the page
/// cannot be written).
///
/// # Safety
/// `at` is in code that stays mapped, and `new` and `resume` do for it what `was` does.
/// Any stub at `resume` has already been written and flushed.
unsafe fn patch(at: usize, was: &[u8], new: &[u8], resume: usize) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    let len = new.len();
    if len != was.len() || (at & 15) + len > 16 || !std::is_x86_feature_detected!("cmpxchg16b") {
        return false;
    }
    let mut installed = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
    let word = (at & !15) as *mut u128;
    let here = (at & 15)..(at & 15) + len;
    let mut old = 0u32;
    // SAFETY: the aligned 16 bytes around the instruction lie in one page of mapped code, made
    // writable for the store and put back; the processor has the instruction (asked above).
    unsafe {
        if VirtualProtect(word.cast(), 16, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return false;
        }
        // What is there (zeros are replaced by zeros).
        let mut now = std::arch::x86_64::cmpxchg16b(word, 0, 0, SeqCst, SeqCst);
        let done = loop {
            let bytes = &now.to_le_bytes()[here.clone()];
            let Some(next) = (bytes == was).then(|| with_patch(now, at, new)).flatten() else {
                break false;
            };
            let there = std::arch::x86_64::cmpxchg16b(word, now, next, SeqCst, SeqCst);
            if there == now {
                break true;
            }
            now = there;
        };
        VirtualProtect(word.cast(), 16, old, &mut old);
        if !done {
            return false;
        }
    }
    // Even if the flush fails, the bytes were written and late faults must recognise them.
    let _ = flush_code(at, len);
    installed.insert(at, Replacement { bytes: new.into(), resume });
    true
}

/// Whether the places of the build's table are replaced once the image is mapped and before
/// any thread of the title runs ([`replace_known`]), each with the replacement its first fault
/// would install. Then no thread can be inside one while it changes, which is why `insertq`
/// is replaced here although [`patches_sse4a`] stays off for the first-fault path (#2393,
/// #3775): at standstill the title's `insertq` faulted about 3,300 times a second. On by
/// default; `DARNER_PATCH_AT_LOAD=0` changes not one byte at load (the first-fault path is the
/// same either way).
fn patches_at_load() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_PATCH_AT_LOAD").is_none_or(|v| v != "0"))
}

/// The title's image (base, size), from [`replace_known`]: a fault inside it is logged by its
/// offset ([`note_place`]).
static TITLE: std::sync::OnceLock<(usize, usize)> = std::sync::OnceLock::new();

/// Places in the title's code already logged by [`note_place`] (a set of addresses, open
/// addressing with relaxed atomics), and the lines written.
static PLACES_SEEN: [AtomicUsize; 512] = [const { AtomicUsize::new(0) }; 512];
static PLACES_LOGGED: AtomicUsize = AtomicUsize::new(0);
const MOST_PLACES_LOGGED: usize = 256;

fn kind_name(what: ConsoleOnly) -> &'static str {
    match what {
        ConsoleOnly::Clwb => "clwb",
        ConsoleOnly::Clzero => "clzero",
        ConsoleOnly::ClzeroLoop { .. } => "clzero loop",
        ConsoleOnly::Rdpru => "rdpru",
        ConsoleOnly::Monitorx => "monitorx",
        ConsoleOnly::Mwaitx => "mwaitx",
        ConsoleOnly::Rdpid(_) => "rdpid",
        ConsoleOnly::Extrq { .. } => "extrq",
        ConsoleOnly::Insertq { .. } => "insertq",
        ConsoleOnly::Ud2 => "ud2",
    }
}

/// The table's kind of `what`, for the forms [`replace_known`] replaces.
fn kind_of(what: ConsoleOnly) -> Option<ConsoleKind> {
    match what {
        ConsoleOnly::Insertq { reg: false, .. } => Some(ConsoleKind::Insertq),
        ConsoleOnly::Extrq { src: None, .. } => Some(ConsoleKind::Extrq),
        ConsoleOnly::Monitorx => Some(ConsoleKind::Monitorx),
        ConsoleOnly::Mwaitx => Some(ConsoleKind::Mwaitx),
        ConsoleOnly::ClzeroLoop { .. } => Some(ConsoleKind::ClzeroLoop),
        _ => None,
    }
}

/// The instruction a table place of `kind` holds, if `bytes` are that kind's form: the
/// instruction alone, or for the 6-byte wait kinds the wait and [`MOV_RDX_RDI`].
fn place_insn(kind: ConsoleKind, bytes: &[u8]) -> Option<ConsoleOnly> {
    let (insn, want) = match kind {
        ConsoleKind::MonitorxMov | ConsoleKind::MwaitxMov => {
            if bytes.len() != 6 || bytes[3..] != MOV_RDX_RDI {
                return None;
            }
            (&bytes[..3], if kind == ConsoleKind::MonitorxMov { ConsoleKind::Monitorx } else { ConsoleKind::Mwaitx })
        }
        _ => (bytes, kind),
    };
    let (what, n) = decode::decode(insn)?;
    (n == insn.len() && kind_of(what) == Some(want)).then_some(what)
}

/// The slot of [`Replaced::replaced`] counting `kind`.
fn slot(kind: ConsoleKind) -> usize {
    match kind {
        ConsoleKind::Insertq => 0,
        ConsoleKind::Extrq => 1,
        ConsoleKind::Monitorx | ConsoleKind::MonitorxMov => 2,
        ConsoleKind::Mwaitx | ConsoleKind::MwaitxMov => 3,
        ConsoleKind::ClzeroLoop => 4,
    }
}

/// Logs the first fault at `at` in the title's code (`code` its instruction's bytes): one
/// line per place, at most [`MOST_PLACES_LOGGED`] a run, never one per execution. Places
/// outside the image, and every fault before [`replace_known`] gave the image, are not.
fn note_place(at: usize, what: ConsoleOnly, code: &[u8]) {
    let Some(&(base, size)) = TITLE.get() else { return };
    if !(base..base + size).contains(&at) || PLACES_LOGGED.load(Relaxed) >= MOST_PLACES_LOGGED {
        return;
    }
    let mut i = (at ^ at >> 9) % PLACES_SEEN.len();
    let mut new = false;
    for _ in 0..PLACES_SEEN.len() {
        match PLACES_SEEN[i].compare_exchange(0, at, Relaxed, Relaxed) {
            Ok(_) => {
                new = true;
                break;
            }
            Err(there) if there == at => return,
            Err(_) => i = (i + 1) % PLACES_SEEN.len(),
        }
    }
    // (not new: the set is full, which the cap on lines keeps from happening)
    if new && PLACES_LOGGED.fetch_add(1, Relaxed) < MOST_PLACES_LOGGED {
        let bytes: Vec<String> = code.iter().map(|b| format!("{b:02x}")).collect();
        tracing::info!("console instruction not in the table: {} at title+{:#x} bytes {}", kind_name(what), at - base, bytes.join(" "));
    }
}

/// One line: what this CPU has of the console's instructions ([`Cpu`]), which decides what is
/// replaced ([`replaces`]), and of user-mode waits ([`wait_form`]).
fn cpu_line(cpu: Cpu) {
    let yes = |b: bool| if b { "yes" } else { "no" };
    tracing::info!(
        "this CPU: waitpkg {}, monitorx {}, sse4a {}, clzero {}",
        yes(cpu.waitpkg),
        yes(cpu.monitorx),
        yes(cpu.sse4a),
        yes(cpu.clzero)
    );
}

/// One line: what the title's wait pair gets, and why.
fn wait_line(cpu: Cpu, (form, why): (WaitForm, &str), done: Option<&Replaced>) {
    if cpu.monitorx {
        tracing::info!("console wait pair: left as it is, this CPU has MONITORX");
    } else if !patches_waits() {
        tracing::info!("console wait pair: emulated at every fault (DARNER_PATCH_WAITS=0)");
    } else if let Some(done) = done {
        match form {
            WaitForm::Umwait => tracing::info!(
                "console wait pair: umonitor and a timed umwait ({why}) at {} places, pause and a no-op at {}",
                done.umwait,
                done.replaced[2] + done.replaced[3] - done.umwait
            ),
            WaitForm::Pause => tracing::info!("console wait pair: pause and a no-op ({why})"),
        }
    } else {
        tracing::info!("console wait pair: pause and a no-op at the first fault (DARNER_PATCH_AT_LOAD=0)");
    }
}

/// What [`replace_known`] did with a build's table.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Replaced {
    /// Places replaced, by kind: `insertq`, `extrq`, `monitorx`, `mwaitx`, `clzero` loop (the
    /// 6-byte wait kinds with their 3-byte ones).
    pub replaced: [usize; 5],
    /// Of the wait places replaced, those given `umonitor` / a timed `umwait` (the rest got
    /// `pause` and a no-op).
    pub umwait: usize,
    /// Places whose bytes in the image (or whose kind) were not the table's: nothing written.
    pub mismatched: usize,
    /// Places that matched but were left as they are: their kind's switch is off
    /// (`DARNER_PATCH_WAITS=0`, `DARNER_PATCH_CLZERO=0`), or the replacement does not fit (it
    /// would cross 16 aligned bytes, or no stub room is in reach).
    pub kept: usize,
    /// Places that matched and were left as they are because this CPU runs them ([`replaces`]).
    pub native: usize,
}

/// Replaces the console-only instructions at the `places` of the title's image (`base`, `size`
/// bytes), unless `DARNER_PATCH_AT_LOAD=0` ([`patches_at_load`]): each one whose bytes there
/// are the table's gets the replacement its first fault would install ([`patch_sse4a`],
/// [`patch`] with [`wait_patch`], [`patch_clzero`]: the same bytes, stubs and [`PATCHING`]
/// record), and nothing is written at one whose bytes differ, nor at one this CPU runs
/// ([`replaces`]). The 6-byte wait places get `umonitor` / a timed `umwait` where the CPU has
/// WAITPKG ([`wait_form`], `DARNER_WAIT_INSN`), else the first fault's `pause` form. Also gives
/// this module the image, so that places still faulting are logged ([`note_place`]), and logs
/// [`cpu_line`]. Info lines say what was done and what the wait pair got.
///
/// # Safety
/// `base..base + size` is the title's mapped image, which stays mapped, and no thread runs
/// its code yet.
pub unsafe fn replace_known(places: &[ConsolePlace], base: usize, size: usize) -> Replaced {
    let _ = TITLE.set((base, size));
    let cpu = Cpu::this();
    cpu_line(cpu);
    let asked = std::env::var("DARNER_WAIT_INSN").ok();
    let form = wait_form(cpu, asked.as_deref());
    if !patches_at_load() {
        tracing::info!("console instructions at known places: none replaced at load (DARNER_PATCH_AT_LOAD=0), {} in the table", places.len());
        wait_line(cpu, form, None);
        return Replaced::default();
    }
    // SAFETY: as this function's contract.
    let done = unsafe { replace_places(places, base, size, cpu, form.0) };
    let [insertq, extrq, monitorx, mwaitx, loops] = done.replaced;
    tracing::info!(
        "console instructions replaced at load: insertq {insertq}, extrq {extrq}, monitorx {monitorx}, mwaitx {mwaitx}, clzero loop {loops}; \
         not matching {}, matching but kept {}, left as they are, this CPU runs them: {} (of {} in the table)",
        done.mismatched,
        done.kept,
        done.native,
        places.len()
    );
    wait_line(cpu, form, Some(&done));
    done
}

/// [`replace_known`]'s work, without its switch, image and lines, for `cpu` and the wait pair
/// in `waits`.
///
/// # Safety
/// As [`replace_known`]; `waits` is [`WaitForm::Pause`] unless the CPU has WAITPKG.
unsafe fn replace_places(places: &[ConsolePlace], base: usize, size: usize, cpu: Cpu, waits: WaitForm) -> Replaced {
    let mut done = Replaced::default();
    for place in places {
        let len = place.bytes.len();
        let at = base.wrapping_add(place.rva);
        let inside = len > 0 && place.rva.checked_add(len).is_some_and(|end| end <= size);
        // SAFETY: `len` bytes inside the mapped image, found readable first.
        let matches = inside && readable(at, len) && unsafe { std::slice::from_raw_parts(at as *const u8, len) } == place.bytes;
        let (true, Some(what)) = (matches, place_insn(place.kind, place.bytes)) else {
            done.mismatched += 1;
            continue;
        };
        if !replaces(place.kind, cpu) {
            done.native += 1;
            continue;
        }
        // Each: the title's code, which stays mapped and which no thread runs yet; each
        // replacement does what the first fault's would (the `umwait` form: what the wait
        // does), and `patch` compares the bytes again in the store that replaces them.
        let pause = |code: &[u8]| {
            wait_patch(what).is_some_and(|new| {
                // SAFETY: as above; both are waits that wait for nothing, as the emulation is.
                unsafe { patch(at, code, &new, at) }
            })
        };
        let mut umwait = false;
        let replaced = match place.kind {
            // SAFETY: as above.
            ConsoleKind::Insertq | ConsoleKind::Extrq => unsafe { patch_sse4a(at, place.bytes, what) },
            ConsoleKind::Monitorx | ConsoleKind::Mwaitx => len == 3 && patches_waits() && pause(place.bytes),
            ConsoleKind::MonitorxMov | ConsoleKind::MwaitxMov if patches_waits() => {
                // The `umwait` stub takes the timeout from EBX: only after the title's
                // `mov ecx, 2; xor eax, eax` (timer on).
                // SAFETY: the 7 bytes before the place, inside the image, found readable first.
                let timed = what == ConsoleOnly::Monitorx
                    || (place.rva >= 7 && readable(at - 7, 7) && unsafe { std::slice::from_raw_parts((at - 7) as *const u8, 7) } == TIMED_MWAITX);
                if waits == WaitForm::Umwait && !timed {
                    tracing::warn!("mwaitx at image+{:#x}: not after `mov ecx, 2; xor eax, eax`, given pause and a no-op", place.rva);
                }
                // SAFETY: as above; the CPU has WAITPKG (this function's contract), and the
                // `mwaitx` comes after `TIMED_MWAITX`.
                umwait = waits == WaitForm::Umwait && timed && unsafe { patch_wait_mov(at, place.bytes, what) };
                umwait || pause(&place.bytes[..3])
            }
            ConsoleKind::MonitorxMov | ConsoleKind::MwaitxMov => false,
            ConsoleKind::ClzeroLoop => {
                // SAFETY: as above.
                len == 12 && patches_clzero() && unsafe { patch_clzero(at, place.bytes) }
            }
        };
        done.umwait += usize::from(umwait);
        if replaced {
            done.replaced[slot(place.kind)] += 1;
            #[cfg(feature = "diagnostics")]
            sites::patched();
        } else {
            done.kept += 1;
        }
    }
    done
}

/// Diagnostics: how often each place in the title's code raises one of these exceptions, the
/// busiest logged every five seconds.
#[cfg(feature = "diagnostics")]
mod sites {
    use super::{AtomicU64, Relaxed};
    use std::sync::atomic::AtomicUsize;

    /// Address, what is there (an index into [`NAMES`]), exceptions since the last line.
    static SITES: [(AtomicUsize, AtomicUsize, AtomicU64); 512] =
        [const { (AtomicUsize::new(0), AtomicUsize::new(0), AtomicU64::new(0)) }; 512];
    const NAMES: [&str; 8] = ["other", "clwb", "monitorx", "mwaitx", "clzero", "clzero loop", "rdpru", "extrq/insertq"];
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    static PATCHED: AtomicU64 = AtomicU64::new(0);

    pub(super) fn patched() {
        PATCHED.fetch_add(1, Relaxed);
    }

    pub(super) fn count(at: usize, what: super::ConsoleOnly) {
        use super::ConsoleOnly as C;
        let kind = match what {
            C::Clwb => 1,
            C::Monitorx => 2,
            C::Mwaitx => 3,
            C::Clzero => 4,
            C::ClzeroLoop { .. } => 5,
            C::Rdpru => 6,
            C::Extrq { .. } | C::Insertq { .. } => 7,
            _ => 0,
        };
        let mut i = (at ^ at >> 9) % SITES.len();
        for _ in 0..8 {
            let s = &SITES[i];
            let there = s.0.compare_exchange(0, at, Relaxed, Relaxed).unwrap_or_else(|there| there);
            if there == 0 || there == at {
                s.1.store(kind, Relaxed);
                s.2.fetch_add(1, Relaxed);
                break;
            }
            i = (i + 1) % SITES.len();
        }
        // Now and then: is a line due? Never waited for.
        if let Ok(mut last) = LAST.try_lock() {
            let since = *last.get_or_insert_with(std::time::Instant::now);
            if since.elapsed().as_secs() >= 5 {
                let s = since.elapsed().as_secs_f64();
                *last = Some(std::time::Instant::now());
                drop(last);
                line(s);
            }
        }
    }

    fn line(seconds: f64) {
        let mut all: Vec<(u64, usize, usize)> =
            SITES.iter().map(|s| (s.2.swap(0, Relaxed), s.0.load(Relaxed), s.1.load(Relaxed))).filter(|s| s.0 > 0).collect();
        all.sort_unstable_by_key(|s| std::cmp::Reverse(s.0));
        let mut kinds = [0u64; NAMES.len()];
        for s in &all {
            kinds[s.2] += s.0;
        }
        let kinds: Vec<String> = NAMES
            .iter()
            .zip(kinds)
            .filter(|(_, n)| *n > 0)
            .map(|(name, n)| format!("{name} {:.0}", n as f64 / seconds))
            .collect();
        let top: Vec<String> =
            all.iter().take(8).map(|s| format!("{:#x} {} {:.0}", s.1, NAMES[s.2], s.0 as f64 / seconds)).collect();
        tracing::info!(
            "console CPU instructions that fault, a second: {}; places replaced so far: {}; the busiest places: {}",
            kinds.join(", "),
            PATCHED.load(Relaxed),
            top.join(", ")
        );
    }
}

fn readable(va: usize, bytes: usize) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery};
    // SAFETY: plain data filled in by the query.
    let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let found = unsafe { VirtualQuery(va as *const _, &mut m, size_of_val(&m)) } != 0;
    ASKED.fetch_add(1, Relaxed);
    found && m.State == MEM_COMMIT && m.Protect & (PAGE_NOACCESS | PAGE_GUARD) == 0 && m.BaseAddress as usize + m.RegionSize >= va + bytes
}

fn writable(va: usize, bytes: usize) -> bool {
    writable_to(va, va + bytes) == Some(va + bytes)
}

/// Where the committed, writable memory that `va` lies in ends, at most `end`; None if `va`
/// is not in such memory. A region found is remembered ([`remembers`]).
/// shortcut: a remembered region that was freed or protected since is written all the same
/// for up to [`ANSWERS`] answers: the write then faults inside the handler, which the guard
/// on view memory opens as it does any write, and which is a crash otherwise (as the
/// unchecked single-line emulation behind this one already is).
fn writable_to(va: usize, end: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_READWRITE, VirtualQuery};
    let remember = remembers();
    if remember {
        let (regions, answers) = WRITABLE.with(Cell::get);
        if let Some(&(_, to)) = regions.iter().find(|&&(from, to)| from <= va && va < to) {
            let next = if answers >= ANSWERS { ([(0, 0); 4], 0) } else { (regions, answers + 1) };
            WRITABLE.with(|w| w.set(next));
            return Some(to.min(end));
        }
    }
    // SAFETY: plain data filled in by the query.
    let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let found = unsafe { VirtualQuery(va as *const _, &mut m, size_of_val(&m)) } != 0;
    ASKED.fetch_add(1, Relaxed);
    if !found || m.State != MEM_COMMIT || m.Protect & (PAGE_READWRITE | PAGE_EXECUTE_READWRITE) == 0 {
        return None;
    }
    let (from, to) = (m.BaseAddress as usize, m.BaseAddress as usize + m.RegionSize);
    if remember {
        WRITABLE.with(|w| {
            let (mut regions, answers) = w.get();
            regions.rotate_right(1);
            regions[0] = (from, to);
            w.set((regions, answers));
        });
    }
    Some(to.min(end))
}

/// An illegal instruction at `ctx.Rip`: a console-only one is emulated and stepped over
/// (`CONTINUE_EXECUTION`); anything else returns 0 (the crash report and the title's handlers
/// see it).
///
/// # Safety
/// `ctx` is the faulting thread's context, from the exception being dispatched.
pub(crate) unsafe fn emulate(ctx: &mut CONTEXT) -> i32 {
    let rip = ctx.Rip as usize;
    // The same few instructions fault again and again: their bytes are asked about once.
    let known = if remembers() { CODE.with(Cell::get) } else { [(0, 0); 8] };
    let n = match known.iter().find(|&&(at, n)| at == rip && n > 0) {
        Some(&(_, n)) => n,
        None => {
            if !readable(rip, 1) {
                return 0;
            }
            let n = (1..=16).rev().find(|&n| readable(rip, n)).unwrap_or(0);
            if remembers() {
                let mut known = known;
                known.rotate_right(1);
                known[0] = (rip, n);
                CODE.with(|c| c.set(known));
            }
            n
        }
    };
    let mut snapshot = [0u8; 16];
    let code = &mut snapshot[..n];
    {
        let installed = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `n` bytes at `rip` are readable; the patch lock excludes our code writes.
        unsafe { std::ptr::copy_nonoverlapping(rip as *const u8, code.as_mut_ptr(), n) };
        if let Some(replacement) = installed.get(&rip)
            && code.starts_with(&replacement.bytes)
        {
            // Enter a jump's stub directly, or retry the now-replaced inline instruction.
            ctx.Rip = replacement.resume as u64;
            return CONTINUE_EXECUTION;
        }
    }
    let Some((what, len)) = decode::decode(code) else { return 0 };
    let code_len = len;
    static SEEN: std::sync::Mutex<Vec<std::mem::Discriminant<ConsoleOnly>>> = std::sync::Mutex::new(Vec::new());
    if let Ok(mut seen) = SEEN.lock()
        && !seen.contains(&std::mem::discriminant(&what))
    {
        seen.push(std::mem::discriminant(&what));
        if what != ConsoleOnly::Ud2 {
            tracing::warn!(instruction = ?what, at = format_args!("{rip:#x}"), "a console CPU instruction this CPU lacks: emulated (logged once)");
        }
    }
    if what != ConsoleOnly::Ud2 {
        note_place(rip, what, &code[..len]);
    }
    // The same gate as at load (a CPU that runs the instruction never faults on it here).
    let gated = kind_of(what).is_some_and(|kind| replaces(kind, Cpu::this()));
    #[cfg(feature = "diagnostics")]
    if what != ConsoleOnly::Ud2 {
        sites::count(rip, what);
    }
    match what {
        ConsoleOnly::Ud2 => return 0,
        ConsoleOnly::Clwb => {
            // Nothing to write back on the PC. If it crosses a patch boundary, just emulate.
            // SAFETY: the title's code, where the instruction just faulted.
            unsafe { patch(rip, &code[..len], &[0x90; 16][..len], rip) };
        }
        ConsoleOnly::Monitorx | ConsoleOnly::Mwaitx => {
            // Without a prefix, so 3 bytes: replaced, the next pass does not fault.
            if len == 3
                && patches_waits()
                && gated
                && let Some(new) = wait_patch(what)
                // SAFETY: the title's code, where the instruction just faulted; both
                // replacements are waits that wait for nothing, as the emulation is.
                && unsafe { patch(rip, &code[..len], &new, rip) }
            {
                #[cfg(feature = "diagnostics")]
                sites::patched();
            }
            std::hint::spin_loop();
        }
        ConsoleOnly::Clzero => {
            // with an address-size prefix (0x67) the line is at EAX, zero-extended
            let a32 = code[..len - 3].contains(&0x67);
            let line = (if a32 { ctx.Rax & 0xFFFF_FFFF } else { ctx.Rax } as usize) & !63;
            if writable(line, 64) {
                // SAFETY: the 64-byte line is committed and writable.
                unsafe { std::ptr::write_bytes(line as *mut u8, 0, 64) };
            } else {
                // SAFETY: the line the instruction zeroes.
                if !unsafe { zero_through_fault(line) } {
                    return 0; // free memory: the real instruction faults there too
                }
            }
        }
        ConsoleOnly::ClzeroLoop { end_reg } => {
            // the whole `clzero; add rax,40h; cmp rax,end; jb` loop at once
            // (and not again: the next time it is plain stores)
            if len == 12
                && patches_clzero()
                && gated
                // SAFETY: the title's code, where the loop's first instruction just faulted.
                && unsafe { patch_clzero(rip, &code[..12]) }
            {
                #[cfg(feature = "diagnostics")]
                sites::patched();
            }
            let regs: [u64; 16] = [
                ctx.Rax, ctx.Rcx, ctx.Rdx, ctx.Rbx, ctx.Rsp, ctx.Rbp, ctx.Rsi, ctx.Rdi, ctx.R8, ctx.R9, ctx.R10, ctx.R11, ctx.R12, ctx.R13, ctx.R14, ctx.R15,
            ];
            let end = regs[end_reg as usize & 15] as usize;
            let start = ctx.Rax as usize;
            // A pass zeroes the whole line `rax` is in, wherever in it, and the test comes
            // after it: lines are zeroed past an `end` inside one, and one is for an `end`
            // not above the start. (The bytes from `start` to `end` were, `rax` came out as
            // `end`, and the flags stayed what they were.)
            const MOST: usize = (2 << 30) / 64;
            let wanted = if end > start { (end - start).div_ceil(64) } else { 1 };
            let passes = wanted.min(MOST);
            let first = start & !63;
            let Some(stop) = first.checked_add(passes * 64) else { return 0 };
            // Region by region: a block may lie across several (the title's pages are
            // mapped one view each), and one answer for all of it was a refusal, after
            // which every 64-byte line took an exception of its own.
            let mut at = first;
            while at < stop {
                let Some(to) = writable_to(at, stop) else { break };
                // SAFETY: committed and writable from `at` to `to`.
                unsafe { std::ptr::write_bytes(at as *mut u8, 0, to - at) };
                at = to;
            }
            let mut done = (at - first) / 64;
            if done == 0 {
                // Its first line is not writable: that line through a fault
                // ([`zero_through_fault`]), and the loop goes on after it.
                // SAFETY: the line the loop's instruction zeroes.
                if !unsafe { zero_through_fault(first) } {
                    return 0;
                }
                done = 1;
            }
            ZEROED.fetch_add((done * 64) as u64, Relaxed);
            ctx.Rax = ctx.Rax.wrapping_add((done * 64) as u64);
            if done < wanted {
                // What follows is not writable (or the block is huge): the loop goes on
                // there (the same instruction again), where the real one faults too.
                return CONTINUE_EXECUTION;
            }
            ctx.EFlags = ctx.EFlags & !crate::crash::CMP_FLAGS | crate::crash::cmp_flags(ctx.Rax, end as u64);
        }
        ConsoleOnly::Rdpru => {
            let mut v = 0i64;
            // SAFETY: a valid out pointer.
            unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut v) };
            let v = if ctx.Rcx as u32 <= 1 { v as u64 } else { 0 };
            ctx.Rax = v & 0xFFFF_FFFF;
            ctx.Rdx = v >> 32;
        }
        ConsoleOnly::Rdpid(r) => {
            // SAFETY: no preconditions.
            let cpu = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessorNumber() } as u64;
            let regs: [&mut u64; 16] = [
                &mut ctx.Rax, &mut ctx.Rcx, &mut ctx.Rdx, &mut ctx.Rbx, &mut ctx.Rsp, &mut ctx.Rbp, &mut ctx.Rsi, &mut ctx.Rdi, &mut ctx.R8, &mut ctx.R9, &mut ctx.R10, &mut ctx.R11, &mut ctx.R12, &mut ctx.R13,
                &mut ctx.R14, &mut ctx.R15,
            ];
            *regs[r as usize & 15] = cpu;
        }
        // the low quadword changes; the high one is zeroed, as a Zen 5 does
        ConsoleOnly::Extrq { dst, src, len, idx } => {
            if src.is_none() && patches_sse4a() && gated
                // SAFETY: the title's code, where the instruction just faulted.
                && unsafe { patch_sse4a(rip, &code[..code_len], what) }
            {
                #[cfg(feature = "diagnostics")]
                sites::patched();
            }
            // SAFETY: the context's XMM registers (CONTEXT_FLOATING_POINT is captured for exceptions).
            let x = unsafe { &mut ctx.Anonymous.FltSave.XmmRegisters };
            let (len, idx) = match src {
                Some(s) => {
                    let c = x[s as usize & 15].Low;
                    (c as u8, (c >> 8) as u8)
                }
                None => (len, idx),
            };
            let d = &mut x[dst as usize & 15];
            d.Low = decode::extrq(d.Low, len, idx);
            d.High = 0;
        }
        ConsoleOnly::Insertq { dst, src, reg, len, idx } => {
            if !reg && patches_sse4a() && gated
                // SAFETY: the title's code, where the instruction just faulted.
                && unsafe { patch_sse4a(rip, &code[..code_len], what) }
            {
                #[cfg(feature = "diagnostics")]
                sites::patched();
            }
            // SAFETY: as above.
            let x = unsafe { &mut ctx.Anonymous.FltSave.XmmRegisters };
            let s = x[src as usize & 15];
            let (len, idx) = if reg { (s.High as u8, (s.High >> 8) as u8) } else { (len, idx) };
            let d = &mut x[dst as usize & 15];
            d.Low = decode::insertq(d.Low, s.Low, len, idx);
            d.High = 0;
        }
    }
    ctx.Rip += len as u64;
    // How often this runs at all (each one is an exception: a trip into Windows and back).
    let emulated = EMULATED.fetch_add(1, Relaxed) + 1;
    if emulated >= 1 << 16 && emulated.is_power_of_two() {
        tracing::info!(
            emulated,
            asked = ASKED.load(Relaxed),
            zeroed_mb = ZEROED.load(Relaxed) >> 20,
            "console CPU instructions emulated so far, the times Windows was asked about memory for them, and what clzero loops zeroed"
        );
    }
    CONTINUE_EXECUTION
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether the first fault replaces `kind` on the CPU the tests run on ([`replaces`]).
    fn here(kind: ConsoleKind) -> bool {
        replaces(kind, Cpu::this())
    }

    #[test]
    fn late_faults_resume_only_through_the_exact_installed_replacement() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
        if !std::is_x86_feature_detected!("cmpxchg16b") {
            return;
        }
        let cases: &[(&[u8], bool, bool)] = &[
            (&[0xf2, 0x0f, 0x78, 0xc2, 3, 5], true, patches_sse4a() && here(ConsoleKind::Insertq)),
            (&[0x66, 0x0f, 0x78, 0xc3, 7, 9], true, patches_sse4a() && here(ConsoleKind::Extrq)),
            (&[0x0f, 0x01, 0xfa], false, patches_waits() && here(ConsoleKind::Monitorx)),
            (&[0x0f, 0x01, 0xfb], false, patches_waits() && here(ConsoleKind::Mwaitx)),
            (&[0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x72, 0xf4], true, patches_clzero() && here(ConsoleKind::ClzeroLoop)),
            (&[0x66, 0x0f, 0xae, 0x31], false, true),
        ];
        #[repr(align(64))]
        struct Line([u8; 64]);
        let mut line = Line([0xff; 64]);
        // SAFETY: the test owns the code page and the writable line used by the emulation.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE).cast::<u8>();
            assert!(!page.is_null());
            for (i, &(insn, jumps, enabled)) in cases.iter().enumerate() {
                if !enabled {
                    continue;
                }
                let site = page.add(0x600 + 32 * i);
                let untracked = site.add(16);
                let rip = site as u64;
                std::ptr::copy_nonoverlapping(insn.as_ptr(), site, insn.len());
                let mut first: CONTEXT = std::mem::zeroed();
                first.Rip = rip;
                first.Rax = line.0.as_mut_ptr() as u64;
                first.Rdx = first.Rax + 64;
                let mut late = first;
                assert_eq!(emulate(&mut first), CONTINUE_EXECUTION);
                assert_eq!(first.Rip, rip + insn.len() as u64);

                let patch_len = if insn.len() == 12 { 5 } else { insn.len() };
                let bytes = std::slice::from_raw_parts(site, patch_len).to_vec();
                let resume = if jumps {
                    assert_eq!(bytes[0], 0xe9);
                    let rel = i32::from_le_bytes(bytes[1..5].try_into().unwrap());
                    (rip + 5).wrapping_add_signed(i64::from(rel))
                } else {
                    assert_ne!(bytes, insn);
                    rip
                };
                assert_eq!(emulate(&mut late), CONTINUE_EXECUTION, "{insn:02x?}");
                assert_eq!(late.Rip, resume);

                std::ptr::copy_nonoverlapping(bytes.as_ptr(), untracked, bytes.len());
                late.Rip = untracked as u64;
                assert_eq!(emulate(&mut late), 0, "same replacement bytes at an untracked site");
                site.add(patch_len - 1).write(0xcc);
                late.Rip = rip;
                assert_eq!(emulate(&mut late), 0, "different bytes at a tracked site");
                PATCHING.lock().unwrap_or_else(|e| e.into_inner()).remove(&(site as usize));
            }
            VirtualFree(page.cast(), 0, MEM_RELEASE);
        }
    }

    #[test]
    fn wait_instructions_are_replaced_inside_sixteen_aligned_bytes() {
        let word = u128::from_le_bytes([1, 2, 3, 4, 5, 6, 7, 0x0f, 0x01, 0xfb, 11, 12, 13, 14, 15, 16]);
        let new = with_patch(word, 0x1007, &[0xf3, 0x90, 0x90]).unwrap();
        assert_eq!(new.to_le_bytes(), [1, 2, 3, 4, 5, 6, 7, 0xf3, 0x90, 0x90, 11, 12, 13, 14, 15, 16]);
        assert!(with_patch(word, 0x100d, &[0; 3]).is_some());
        assert!(with_patch(word, 0x100e, &[0; 3]).is_none(), "crosses into the next sixteen");
    }

    /// `monitorx; mwaitx; ret` in a page of its own: each is replaced at its first fault,
    /// and the page is protected as before.
    #[test]
    fn a_wait_faults_once_and_the_page_keeps_its_protection() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc, VirtualFree,
            VirtualProtect, VirtualQuery,
        };
        // SAFETY: memory of our own, read, written and run within its page.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE).cast::<u8>();
            assert!(!page.is_null());
            let code = [0x0f, 0x01, 0xfa, 0x0f, 0x01, 0xfb, 0xc3];
            // The first over the end of its aligned eight bytes, as the title's is; and one
            // over the end of its sixteen (at 46), which is left alone.
            std::ptr::copy_nonoverlapping(code.as_ptr(), page.add(6), code.len());
            std::ptr::copy_nonoverlapping(code.as_ptr(), page.add(46), code.len());
            let mut old = 0;
            assert_ne!(VirtualProtect(page.cast(), 4096, PAGE_EXECUTE_READ, &mut old), 0);
            let at = page as usize;
            let mut context: CONTEXT = std::mem::zeroed();
            for rip in [at + 6, at + 9, at + 46] {
                context.Rip = rip as u64;
                assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
                assert_eq!(context.Rip, rip as u64 + 3);
            }
            if patches_waits() && here(ConsoleKind::Monitorx) {
                let now = std::slice::from_raw_parts(page.add(6), 7);
                assert_eq!(now, [0x0f, 0x1f, 0x00, 0xf3, 0x90, 0x90, 0xc3]);
                // They run now.
                let run: extern "system" fn() = std::mem::transmute(page.add(6));
                run();
                assert!(!patch(at + 46, &[0x0f, 0x01, 0xfa], &[0x0f, 0x1f, 0x00], at + 46), "crosses its sixteen bytes");
            }
            assert_eq!(std::slice::from_raw_parts(page.add(46), 3), [0x0f, 0x01, 0xfa]);
            let mut m: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            VirtualQuery(page.cast(), &mut m, size_of_val(&m));
            assert_eq!(m.Protect, PAGE_EXECUTE_READ);
            VirtualFree(page.cast(), 0, MEM_RELEASE);
        }
    }

    /// A `clzero` on a line that is committed but write-protected, as the write watch guards
    /// title memory, zeroes it through a fault the guard resolves ([`zero_through_fault`]),
    /// alone and as the first line of the 12-byte loop; before, the emulation refused the line
    /// and the illegal instruction ended the run. On free memory it is still the title's.
    #[test]
    fn clzero_on_a_guarded_line_goes_through_the_guard() {
        use std::sync::atomic::AtomicUsize;
        use windows_sys::Win32::Foundation::STATUS_ACCESS_VIOLATION;
        use windows_sys::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_POINTERS, RemoveVectoredExceptionHandler};
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, PAGE_READONLY, PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
        };
        /// The page the stand-in guard opens, and how often it did.
        static GUARDED: AtomicUsize = AtomicUsize::new(0);
        static OPENED: AtomicUsize = AtomicUsize::new(0);
        /// As the write watch's handler: a write to the guarded page opens it.
        unsafe extern "system" fn guard(info: *mut EXCEPTION_POINTERS) -> i32 {
            // SAFETY: Windows hands the handler a valid record.
            let record = unsafe { &*(*info).ExceptionRecord };
            let page = GUARDED.load(Relaxed);
            let at = record.ExceptionInformation[1];
            if record.ExceptionCode == STATUS_ACCESS_VIOLATION && page != 0 && (page..page + 4096).contains(&at) {
                let mut old = 0;
                // SAFETY: the test's own page.
                unsafe { VirtualProtect(page as *const _, 4096, PAGE_READWRITE, &mut old) };
                OPENED.fetch_add(1, Relaxed);
                return CONTINUE_EXECUTION;
            }
            0
        }
        // SAFETY: memory and code of our own; the handler only acts on the guarded page.
        unsafe {
            let code = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize;
            assert!(code != 0 && page != 0);
            let guard_on = |page: usize| {
                std::ptr::write_bytes(page as *mut u8, 0xaa, 4096);
                let mut old = 0;
                assert_ne!(VirtualProtect(page as *const _, 4096, PAGE_READONLY, &mut old), 0);
                GUARDED.store(page, Relaxed);
            };
            let handler = AddVectoredExceptionHandler(1, Some(guard));
            assert!(!handler.is_null());
            let bytes = |at: usize, n: usize| std::slice::from_raw_parts(at as *const u8, n).to_vec();

            // Alone: the line `rax` is in.
            std::ptr::copy_nonoverlapping([0x0f, 0x01, 0xfc, 0xc3].as_ptr(), (code + 16) as *mut u8, 4);
            guard_on(page);
            let mut context: CONTEXT = std::mem::zeroed();
            context.Rip = code as u64 + 16;
            context.Rax = page as u64 + 64 + 8;
            let opened = OPENED.load(Relaxed);
            assert_eq!(emulate(&mut context), CONTINUE_EXECUTION, "a clzero on a guarded line");
            assert_eq!(context.Rip, code as u64 + 19);
            assert!(OPENED.load(Relaxed) > opened, "through the guard");
            assert!(bytes(page + 64, 64).iter().all(|&b| b == 0));
            assert!(bytes(page, 64).iter().chain(&bytes(page + 128, 4096 - 128)).all(|&b| b == 0xaa));

            // The 12-byte loop against rdx, its first line guarded: that line, then the loop
            // goes on at the next one (the same instruction again).
            std::ptr::copy_nonoverlapping(
                [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x72, 0xf4, 0xc3].as_ptr(),
                (code + 32) as *mut u8,
                13,
            );
            guard_on(page);
            let mut context: CONTEXT = std::mem::zeroed();
            context.Rip = code as u64 + 32;
            context.Rax = page as u64;
            context.Rdx = page as u64 + 192;
            assert_eq!(emulate(&mut context), CONTINUE_EXECUTION, "a clzero loop whose first line is guarded");
            assert_eq!(context.Rax, page as u64 + 64, "the first line, then the loop goes on");
            assert!(bytes(page, 64).iter().all(|&b| b == 0));

            RemoveVectoredExceptionHandler(handler);
            GUARDED.store(0, Relaxed);
            // Free memory: the exception stays the title's. (Below 64 KiB, which Windows never
            // gives out: the page just freed could be another test's by now, and its first line
            // was zeroed.)
            VirtualFree(page as *mut _, 0, MEM_RELEASE);
            let mut context: CONTEXT = std::mem::zeroed();
            context.Rip = code as u64 + 16;
            context.Rax = 0x1000;
            assert_eq!(emulate(&mut context), 0, "a clzero on free memory");
            VirtualFree(code as *mut _, 0, MEM_RELEASE);
        }
    }

    /// `clzero` loops run as plain stores: the lines they name are zero and no other byte,
    /// and the pointer, the scratch register and the flags come out as from the loop.
    #[test]
    fn a_clzero_loop_becomes_plain_stores() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
        // Against rdx (rm rax, reg rdx) and against rcx, the scratch register.
        for (cmp, by) in [([0x48, 0x39, 0xd0], 2), ([0x48, 0x39, 0xc8], 1), ([0x4c, 0x39, 0xc0], 8)] {
            // SAFETY: memory of our own, written and run inside it.
            unsafe {
                let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
                assert_ne!(page, 0);
                // A function of (start, end): the start in rax, the end in its register, the
                // loop at 16, and what rax became.
                let mut head = vec![0x48, 0x89, 0xc8]; // mov rax, rcx
                match by {
                    1 => head.extend([0x48, 0x89, 0xd1]),  // mov rcx, rdx
                    8 => head.extend([0x49, 0x89, 0xd0]),  // mov r8, rdx
                    _ => {}
                }
                head.resize(16, 0x90);
                let mut code = head;
                code.extend([0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40]);
                code.extend(cmp);
                code.extend([0x72, 0xf4]);
                code.push(0xc3);
                std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
                let mut context: CONTEXT = std::mem::zeroed();
                let mut block = vec![0xaau8; 64 * 8 + 64];
                let base = block.as_mut_ptr() as usize;
                let first = base.next_multiple_of(64);
                // The fault itself: emulated whole, and replaced.
                context.Rip = page as u64 + 16;
                context.Rax = first as u64;
                context.Rdx = first as u64 + 128;
                context.Rcx = context.Rdx;
                context.R8 = context.Rdx;
                assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
                assert_eq!((context.Rip, context.Rax), (page as u64 + 28, first as u64 + 128));
                if patches_clzero() && here(ConsoleKind::ClzeroLoop) {
                    assert_eq!(*((page + 16) as *const u8), 0xe9, "a jump");
                    block.fill(0xaa);
                    let run: extern "system" fn(usize, usize) -> usize = std::mem::transmute(page);
                    // From inside a line to inside the third: whole lines, one past the end.
                    assert_eq!(run(first + 8, first + 130), first + 8 + 128);
                    let at = first - base;
                    assert!(block[at..at + 128].iter().all(|&b| b == 0));
                    assert!(block[..at].iter().chain(&block[at + 128..]).all(|&b| b == 0xaa));
                    // An end at the start: one line.
                    block.fill(0xaa);
                    assert_eq!(run(first, first), first + 64);
                    assert!(block[at..at + 64].iter().all(|&b| b == 0) && block[at + 64] == 0xaa);
                }
                VirtualFree(page as *mut _, 0, MEM_RELEASE);
            }
        }
        assert!(clzero_stub(0x1000, 0x2000, [0x48, 0x39, 0xc0]).is_none(), "against rax itself");
    }

    /// `extrq` / `insertq` with immediates run as SSE2 after their first fault: the result is
    /// the emulation's, and the borrowed register and the others come out as they went in.
    #[test]
    fn an_sse4a_instruction_becomes_sse2() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
        let (a, b, c) = ([0x0123_4567_89ab_cdefu64, 0x1111_2222_3333_4444], [0xfedc_ba98_7654_3210u64, 0x5555_6666_7777_8888], [7u64, 9]);
        // (instruction, xmm0 then xmm1 then xmm2 expected after it)
        let cases: [([u8; 6], [[u64; 2]; 3]); 6] = [
            ([0xf2, 0x0f, 0x78, 0xc1, 16, 16], [[decode::insertq(a[0], b[0], 16, 16), 0], b, c]),
            ([0xf2, 0x0f, 0x78, 0xc8, 8, 4], [a, [decode::insertq(b[0], a[0], 8, 4), 0], c]),
            ([0xf2, 0x0f, 0x78, 0xc0, 4, 60], [[decode::insertq(a[0], a[0], 4, 60), 0], b, c]),
            ([0xf2, 0x0f, 0x78, 0xc1, 0, 0], [[b[0], 0], b, c]),
            ([0x66, 0x0f, 0x78, 0xc0, 12, 8], [[decode::extrq(a[0], 12, 8), 0], b, c]),
            ([0x66, 0x0f, 0x78, 0xc1, 0, 3], [a, [decode::extrq(b[0], 0, 3), 0], c]),
        ];
        for (insn, want) in cases {
            // SAFETY: memory of our own, written and run inside it.
            unsafe {
                let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
                assert_ne!(page, 0);
                // fn(xmm0 at rcx, xmm1 at rdx, xmm2 at r8): loads them, the instruction at 16,
                // stores them back.
                let mut code = vec![0xf3, 0x0f, 0x6f, 0x01, 0xf3, 0x0f, 0x6f, 0x0a, 0xf3, 0x41, 0x0f, 0x6f, 0x10];
                code.resize(16, 0x90);
                code.extend(insn);
                code.extend([0xf3, 0x0f, 0x7f, 0x01, 0xf3, 0x0f, 0x7f, 0x0a, 0xf3, 0x41, 0x0f, 0x7f, 0x10, 0xc3]);
                std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
                let mut context: CONTEXT = std::mem::zeroed();
                context.Rip = page as u64 + 16;
                assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
                assert_eq!(context.Rip, page as u64 + 22);
                if patches_sse4a() && here(ConsoleKind::Insertq) {
                    assert_eq!(*((page + 16) as *const u8), 0xe9, "a jump");
                    let (mut x0, mut x1, mut x2) = (a, b, c);
                    let run: extern "system" fn(*mut [u64; 2], *mut [u64; 2], *mut [u64; 2]) = std::mem::transmute(page);
                    run(&mut x0, &mut x1, &mut x2);
                    assert_eq!([x0, x1, x2], want, "{insn:02x?}");
                }
                VirtualFree(page as *mut _, 0, MEM_RELEASE);
            }
        }
        let insertq = ConsoleOnly::Insertq { dst: 0, src: 1, reg: true, len: 0, idx: 0 };
        assert!(sse4a_stub(0x1000, 4, insertq, 0x2000).is_none(), "the register form is not replaced");
        assert!(jump(0x1000, 0x9000_0000_0000).is_none(), "out of reach");
    }

    /// The places of a table replaced before anything runs them ([`replace_places`]): an
    /// `insertq` (without and with REX, as the title's) and `monitorx; mwaitx; ret` run without
    /// a fault, the `insertq` giving what the emulation of the same bytes gives, and each
    /// place has the record the first fault would leave. A place whose bytes or kind differ
    /// from the table's is left as it is.
    #[test]
    fn known_places_are_replaced_before_they_run() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
        if !std::is_x86_feature_detected!("cmpxchg16b") {
            return; // nothing is replaced without it
        }
        /// `movdqu xmm(reg), [base]` (`op` 6f) or `movdqu [base], xmm(reg)` (7f), base a
        /// register below r8, or r8 with `disp8`.
        fn movdqu(op: u8, reg: u8, base: u8, disp8: Option<u8>) -> Vec<u8> {
            let rex = 0x40 | (reg >> 3 & 1) << 2 | (base >> 3 & 1);
            let mut code = vec![0xf3];
            if rex != 0x40 {
                code.push(rex);
            }
            code.extend([0x0f, op, (disp8.is_some() as u8) << 6 | (reg & 7) << 3 | (base & 7)]);
            code.extend(disp8);
            code
        }
        let (a, b) = ([0x0123_4567_89ab_cdefu64, 0x1111_2222_3333_4444], [0xfedc_ba98_7654_3210u64, 0x5555_6666_7777_8888]);
        // (instruction, destination, source): the forms of two of the title's places.
        let cases: [(&[u8], u8, u8); 2] = [(&[0xf2, 0x0f, 0x78, 0xc1, 0x10, 0x10], 0, 1), (&[0xf2, 0x44, 0x0f, 0x78, 0xcf, 0x08, 0x00], 9, 7)];
        for (insn, dst, src) in cases {
            // SAFETY: memory of our own, written and run inside it; xmm7 and xmm9, which the
            // caller keeps, are saved at r8 and put back.
            unsafe {
                let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
                assert_ne!(page, 0);
                // fn(destination at rcx, source at rdx, room for two at r8): the instruction at
                // 32, the waits at 64.
                let mut code = movdqu(0x7f, 7, 8, None);
                code.extend(movdqu(0x7f, 9, 8, Some(16)));
                code.extend(movdqu(0x6f, dst, 1, None));
                code.extend(movdqu(0x6f, src, 2, None));
                code.resize(32, 0x90);
                code.extend(insn);
                code.extend(movdqu(0x7f, dst, 1, None));
                code.extend(movdqu(0x7f, src, 2, None));
                code.extend(movdqu(0x6f, 7, 8, None));
                code.extend(movdqu(0x6f, 9, 8, Some(16)));
                code.resize(64, 0x90);
                code.extend([0x0f, 0x01, 0xfa, 0x0f, 0x01, 0xfb, 0xc3]);
                std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
                // What the emulation gives for the same bytes, elsewhere in the page.
                let elsewhere = page + 0x800;
                std::ptr::copy_nonoverlapping(insn.as_ptr(), elsewhere as *mut u8, insn.len());
                let mut context: CONTEXT = std::mem::zeroed();
                context.Rip = elsewhere as u64;
                {
                    let x = &mut context.Anonymous.FltSave.XmmRegisters;
                    (x[dst as usize].Low, x[dst as usize].High) = (a[0], a[1] as i64);
                    (x[src as usize].Low, x[src as usize].High) = (b[0], b[1] as i64);
                }
                assert_eq!(emulate(&mut context), CONTINUE_EXECUTION);
                let x = &context.Anonymous.FltSave.XmmRegisters;
                let want = [[x[dst as usize].Low, x[dst as usize].High as u64], [x[src as usize].Low, x[src as usize].High as u64]];
                assert_eq!(want, [[decode::insertq(a[0], b[0], insn[insn.len() - 2], insn[insn.len() - 1]), 0], b]);

                let table = [
                    ConsolePlace { rva: 32, kind: ConsoleKind::Insertq, bytes: insn },
                    ConsolePlace { rva: 64, kind: ConsoleKind::Monitorx, bytes: &[0x0f, 0x01, 0xfa] },
                    ConsolePlace { rva: 67, kind: ConsoleKind::Mwaitx, bytes: &[0x0f, 0x01, 0xfb] },
                ];
                // (a CPU that lacks them all: what an Intel CPU without WAITPKG gets)
                let done = replace_places(&table, page, 4096, Cpu::default(), WaitForm::Pause);
                let waits = usize::from(patches_waits());
                assert_eq!(done, Replaced { replaced: [1, 0, waits, waits, 0], kept: 2 - 2 * waits, ..Replaced::default() });
                assert_eq!(*((page + 32) as *const u8), 0xe9, "a jump");
                if patches_waits() {
                    assert_eq!(std::slice::from_raw_parts((page + 64) as *const u8, 6), [0x0f, 0x1f, 0x00, 0xf3, 0x90, 0x90]);
                }
                {
                    let installed = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
                    assert!(installed.contains_key(&(page + 32)), "the first fault's record");
                    assert_eq!(installed.contains_key(&(page + 64)), patches_waits());
                }
                if patches_waits() {
                    // No fault: nothing here handles one, and the test would end.
                    let (mut x, mut y, mut saved) = (a, b, [[0u64; 2]; 2]);
                    let run: extern "system" fn(*mut [u64; 2], *mut [u64; 2], *mut [[u64; 2]; 2]) = std::mem::transmute(page);
                    run(&mut x, &mut y, &mut saved);
                    assert_eq!([x, y], want, "{insn:02x?}");
                }
                let mut installed = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
                // (and the emulation's, under DARNER_PATCH_SSE4A=1)
                for at in [32, 64, 67, 0x800] {
                    installed.remove(&(page + at));
                }
                drop(installed);
                VirtualFree(page as *mut _, 0, MEM_RELEASE);
            }
        }

        // Bytes that are not the table's, a kind that is not the bytes', a place past the
        // image: nothing written, nothing recorded.
        // SAFETY: memory of our own.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            assert_ne!(page, 0);
            let code = [0xf2, 0x0f, 0x78, 0xc1, 0x10, 0x10, 0x0f, 0x01, 0xfa, 0xc3];
            std::ptr::copy_nonoverlapping(code.as_ptr(), (page + 16) as *mut u8, code.len());
            let table = [
                ConsolePlace { rva: 16, kind: ConsoleKind::Insertq, bytes: &[0xf2, 0x0f, 0x78, 0xc1, 0x08, 0x10] },
                ConsolePlace { rva: 22, kind: ConsoleKind::Mwaitx, bytes: &[0x0f, 0x01, 0xfa] },
                ConsolePlace { rva: 4094, kind: ConsoleKind::Monitorx, bytes: &[0x0f, 0x01, 0xfa] },
            ];
            // (other tests leave records at addresses of pages they freed, which this page may
            // have now: the records here are compared before and after)
            let records = || {
                let installed = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
                [16, 22].map(|at| installed.get(&(page + at)).map(|r| (r.bytes.clone(), r.resume)))
            };
            let before = records();
            let done = replace_places(&table, page, 4096, Cpu::default(), WaitForm::Pause);
            assert_eq!(done, Replaced { mismatched: 3, ..Replaced::default() });
            assert_eq!(std::slice::from_raw_parts((page + 16) as *const u8, code.len()), code);
            assert_eq!(records(), before);
            VirtualFree(page as *mut _, 0, MEM_RELEASE);
        }
    }

    /// `clzero` loops more than 2 GiB apart (in two images, say) are each replaced. The room
    /// for the stubs was one region, put near the first loop replaced, and a loop out of a
    /// `jmp rel32`'s reach of it was emulated at every pass. (On an Intel CPU,
    /// `crash::tests::clzero_loops_end_like_their_last_pass` runs such a loop in the test
    /// program's image: when it was replaced first, `a_clzero_loop_becomes_plain_stores`,
    /// whose loop is in memory of its own, failed, about one run of this crate's tests in
    /// seven.)
    #[test]
    fn clzero_loops_far_apart_are_each_replaced() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree};
        /// Memory at the highest free address (winnt.h; `windows-sys` has it in a module this
        /// crate does not ask for).
        const MEM_TOP_DOWN: u32 = 0x0010_0000;
        if !std::is_x86_feature_detected!("cmpxchg16b") {
            return; // nothing is replaced without it
        }
        // A function of (start, end): mov rax, rcx; the loop against rdx at 16; what rax became.
        let mut code = vec![0x48, 0x89, 0xc8];
        code.resize(16, 0x90);
        code.extend([0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x72, 0xf4, 0xc3]);
        // SAFETY: memory of our own, written and run inside it.
        unsafe {
            let low = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            let high = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE | MEM_TOP_DOWN, PAGE_EXECUTE_READWRITE) as usize;
            assert!(low != 0 && high != 0);
            assert!(high.abs_diff(low) > 1 << 32, "{low:#x} and {high:#x} are within reach of each other");
            for page in [high, low] {
                std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
                assert!(patch_clzero(page + 16, &code[16..28]), "the loop at {:#x}", page + 16);
                assert_eq!(*((page + 16) as *const u8), 0xe9, "a jump at {:#x}", page + 16);
                let mut block = vec![0xaau8; 64 * 4];
                let base = block.as_mut_ptr() as usize;
                let first = base.next_multiple_of(64);
                let run: extern "system" fn(usize, usize) -> usize = std::mem::transmute(page);
                assert_eq!(run(first, first + 128), first + 128);
                let at = first - base;
                assert!(block[at..at + 128].iter().all(|&b| b == 0));
                assert!(block[..at].iter().chain(&block[at + 128..]).all(|&b| b == 0xaa));
            }
            VirtualFree(low as *mut _, 0, MEM_RELEASE);
            VirtualFree(high as *mut _, 0, MEM_RELEASE);
        }
    }

    /// A loop of a form the stub lacks takes no room. It faults again at every pass, and
    /// each try reserved a region of its own: here `cmp rax, rax`, which the decoder takes as
    /// a loop against rax but the stub refuses.
    #[test]
    fn a_loop_the_stub_cannot_take_reserves_no_room() {
        let code = [0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xc0, 0x72, 0xf4];
        assert_eq!(decode::decode(&code), Some((ConsoleOnly::ClzeroLoop { end_reg: 0 }, 12)));
        let page = [0u8; 64];
        let at = (page.as_ptr() as usize).next_multiple_of(16);
        let regions = || STUBS.lock().unwrap_or_else(|e| e.into_inner()).len();
        let before = regions();
        for _ in 0..50 {
            // SAFETY: nothing is written at `at` for a loop that is not replaced.
            assert!(!unsafe { patch_clzero(at, &code) });
        }
        // (other tests may reserve a region or two meanwhile)
        let more = regions() - before;
        assert!(more < 10, "{more} regions reserved for a loop that was not replaced");
    }

    /// The table's 6-byte wait places: `monitorx; mov rdx, [rdi]` and, after it, the title's
    /// timed `mwaitx; mov rdx, [rdi]`.
    const WAIT_TABLE: [ConsolePlace; 2] = [
        ConsolePlace { rva: 32, kind: ConsoleKind::MonitorxMov, bytes: &[0x0f, 0x01, 0xfa, 0x48, 0x8b, 0x17] },
        ConsolePlace { rva: 64, kind: ConsoleKind::MwaitxMov, bytes: &[0x0f, 0x01, 0xfb, 0x48, 0x8b, 0x17] },
    ];

    /// The title's wait in a page of its own, as `fn(value: *const u64, timeout: u64, out:
    /// *mut [u64; 5])`: `mov rax, rdi; xor ecx, ecx; xor edx, edx; monitorx; mov rdx, [rdi]`
    /// (at 32), `mov ecx, <ecx>; xor eax, eax; mwaitx; mov rdx, [rdi]` (at 64) with the timeout
    /// in EBX, then RAX, RCX, RDX, RBX and the flags stored at `out`.
    fn wait_page(ecx: u8) -> usize {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc};
        let mut code = vec![
            0x53, // push rbx
            0x57, // push rdi
            0x41, 0x50, // push r8
            0x48, 0x89, 0xcf, // mov rdi, rcx
            0x48, 0x89, 0xd3, // mov rbx, rdx
            0x48, 0x89, 0xf8, // mov rax, rdi
            0x31, 0xc9, // xor ecx, ecx
            0x31, 0xd2, // xor edx, edx
        ];
        code.resize(32, 0x90);
        code.extend(WAIT_TABLE[0].bytes);
        code.resize(57, 0x90);
        code.extend([0xb9, ecx, 0, 0, 0, 0x31, 0xc0]); // mov ecx, <ecx>; xor eax, eax
        code.extend(WAIT_TABLE[1].bytes);
        code.extend([
            0x9c, // pushfq
            0x41, 0x59, // pop r9
            0x41, 0x58, // pop r8
            0x49, 0x89, 0x00, // mov [r8], rax
            0x49, 0x89, 0x48, 0x08, // mov [r8 + 8], rcx
            0x49, 0x89, 0x50, 0x10, // mov [r8 + 16], rdx
            0x49, 0x89, 0x58, 0x18, // mov [r8 + 24], rbx
            0x4d, 0x89, 0x48, 0x20, // mov [r8 + 32], r9
            0x5f, // pop rdi
            0x5b, // pop rbx
            0xc3, // ret
        ]);
        // SAFETY: memory of our own, written inside it.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            assert_ne!(page, 0);
            std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
            page
        }
    }

    /// Runs [`wait_page`]'s function: RAX, RCX, RDX, RBX, the flags, and the TSC ticks it took.
    ///
    /// # Safety
    /// Its waits were replaced by forms this CPU runs.
    unsafe fn run_wait(page: usize, timeout: u64) -> ([u64; 5], u64) {
        /// A line of its own: a store to the monitored line (a push to a stack nearby) ends
        /// the wait.
        #[repr(align(64))]
        struct Line(u64);
        let value = Box::new(Line(0x1234_5678_9abc_def0));
        let value = &value.0;
        let mut out = [0u64; 5];
        // SAFETY: the function the page holds, of that signature (this function's contract).
        let run: extern "system" fn(*const u64, u64, *mut [u64; 5]) = unsafe { std::mem::transmute(page) };
        // SAFETY: no preconditions.
        let start = unsafe { std::arch::x86_64::_rdtsc() };
        run(value, timeout, &mut out);
        // SAFETY: no preconditions.
        let ticks = unsafe { std::arch::x86_64::_rdtsc() } - start;
        (out, ticks)
    }

    fn forget_wait_page(page: usize) {
        use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
        let mut installed = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
        for place in &WAIT_TABLE {
            installed.remove(&(page + place.rva));
        }
        drop(installed);
        // SAFETY: the test's own page.
        unsafe { VirtualFree(page as *mut _, 0, MEM_RELEASE) };
    }

    /// The gate over made-up CPUs: an AMD one with SSE4a, CLZERO and MONITORX gets nothing
    /// replaced (and not one byte written), an Intel one everything, the wait pair as `umwait`
    /// with WAITPKG and as `pause` without it or when asked.
    #[test]
    fn the_cpu_decides_what_is_replaced() {
        use ConsoleKind::*;
        let kinds = [Insertq, Extrq, Monitorx, Mwaitx, ClzeroLoop, MonitorxMov, MwaitxMov];
        let amd = Cpu { sse4a: true, clzero: true, monitorx: true, waitpkg: false };
        let intel = Cpu { waitpkg: true, ..Cpu::default() };
        let old_intel = Cpu::default();
        assert!(kinds.iter().all(|&k| !replaces(k, amd)));
        assert!(kinds.iter().all(|&k| replaces(k, intel) && replaces(k, old_intel)));
        // An AMD CPU without CLZERO (before Zen): only the loops.
        let older = Cpu { clzero: false, ..amd };
        assert_eq!(kinds.map(|k| replaces(k, older)), [false, false, false, false, true, false, false]);
        for asked in [None, Some("auto"), Some("umwait")] {
            assert_eq!(wait_form(intel, asked).0, WaitForm::Umwait, "{asked:?}");
            assert_eq!(wait_form(old_intel, asked).0, WaitForm::Pause, "{asked:?}");
        }
        assert_eq!(wait_form(intel, Some("pause")).0, WaitForm::Pause);

        if !std::is_x86_feature_detected!("cmpxchg16b") {
            return; // nothing is replaced without it
        }
        let page = wait_page(2);
        let insertq: &[u8] = &[0xf2, 0x0f, 0x78, 0xc1, 0x10, 0x10];
        let lp: &[u8] = &[0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x72, 0xf4];
        // SAFETY: memory of our own, inside the page.
        unsafe {
            std::ptr::copy_nonoverlapping(insertq.as_ptr(), (page + 0x100) as *mut u8, insertq.len());
            std::ptr::copy_nonoverlapping(lp.as_ptr(), (page + 0x120) as *mut u8, lp.len());
        }
        let table = [
            WAIT_TABLE[0],
            WAIT_TABLE[1],
            ConsolePlace { rva: 0x100, kind: Insertq, bytes: insertq },
            ConsolePlace { rva: 0x120, kind: ClzeroLoop, bytes: lp },
        ];
        // SAFETY: the test's own page.
        let before = unsafe { std::slice::from_raw_parts(page as *const u8, 4096) }.to_vec();
        // SAFETY: the test's own page, which nothing runs.
        let done = unsafe { replace_places(&table, page, 4096, amd, WaitForm::Pause) };
        assert_eq!(done, Replaced { native: 4, ..Replaced::default() });
        // SAFETY: as above.
        assert!(unsafe { std::slice::from_raw_parts(page as *const u8, 4096) } == &before[..], "not one byte written");
        forget_wait_page(page);
    }

    /// The 6-byte wait places on a CPU with WAITPKG: `umonitor` and a timed `umwait` in stubs.
    /// The title's sequence runs, RDX holds the value at RDI, RAX, RCX, RBX and the flags are
    /// what the original leaves (`umwait` itself clears ZF and may set CF), and the wait lasts
    /// about its timeout. An `mwaitx` not after `mov ecx, 2; xor eax, eax` gets `pause`.
    #[test]
    fn a_timed_mwaitx_becomes_umwait() {
        if !std::is_x86_feature_detected!("cmpxchg16b") {
            return; // nothing is replaced without it
        }
        if !Cpu::this().waitpkg {
            eprintln!("this CPU lacks WAITPKG: the umwait form is not tested");
            return;
        }
        let cpu = Cpu { waitpkg: true, ..Cpu::default() };
        let page = wait_page(2);
        // SAFETY: the test's own page, which nothing runs yet; the CPU has WAITPKG.
        let done = unsafe { replace_places(&WAIT_TABLE, page, 4096, cpu, WaitForm::Umwait) };
        assert_eq!(done, Replaced { replaced: [0, 0, 1, 1, 0], umwait: 2, ..Replaced::default() });
        for place in &WAIT_TABLE {
            // SAFETY: inside the page.
            let now = unsafe { std::slice::from_raw_parts((page + place.rva) as *const u8, 6) };
            assert_eq!((now[0], now[5]), (0xe9, 0x90), "a jump at {}", place.rva);
        }
        // SAFETY: replaced by forms this CPU runs.
        let ([rax, rcx, rdx, rbx, flags], _) = unsafe { run_wait(page, 10_000) };
        assert_eq!([rax, rcx, rdx, rbx], [0, 2, 0x1234_5678_9abc_def0, 10_000]);
        assert_eq!(flags & 0x41, 0x40, "ZF and CF as `xor eax, eax` left them: {flags:#x}");
        // A wait ends early at an interrupt (as `mwaitx` may; the title's loop looks again),
        // and the other tests of this module, changing page protection beside it, send the
        // process's processors many: waits until one passes a tenth of its timeout (alone,
        // most reach all of it), for at most two seconds.
        let since = std::time::Instant::now();
        let mut ticks = Vec::new();
        while !ticks.iter().any(|&t| t > 300_000) && since.elapsed().as_secs() < 2 {
            // SAFETY: as above.
            ticks.push(unsafe { run_wait(page, 3_000_000) }.1);
        }
        let longest = ticks.iter().max().copied().unwrap_or(0);
        eprintln!("{} umwaits of 3,000,000 ticks, the longest {longest}", ticks.len());
        assert!(longest > 300_000, "{} umwaits of 3,000,000 ticks, the longest {longest}", ticks.len());
        forget_wait_page(page);

        // Without the timer's `mov ecx, 2`: `umonitor`, but `pause` for the wait.
        let page = wait_page(3);
        // SAFETY: as above.
        let done = unsafe { replace_places(&WAIT_TABLE, page, 4096, cpu, WaitForm::Umwait) };
        assert_eq!(done, Replaced { replaced: [0, 0, 1, 1, 0], umwait: 1, ..Replaced::default() });
        // SAFETY: inside the page.
        assert_eq!(unsafe { std::slice::from_raw_parts((page + 64) as *const u8, 6) }, [0xf3, 0x90, 0x90, 0x48, 0x8b, 0x17]);
        // SAFETY: as above.
        let ([rax, rcx, rdx, rbx, _], _) = unsafe { run_wait(page, 10_000) };
        assert_eq!([rax, rcx, rdx, rbx], [0, 3, 0x1234_5678_9abc_def0, 10_000]);
        forget_wait_page(page);
    }

    /// The 6-byte wait places in the `pause` form (no WAITPKG, or `DARNER_WAIT_INSN=pause`):
    /// today's bytes in place, the `mov` after each untouched.
    #[test]
    fn the_wait_pair_keeps_its_pause_form_without_waitpkg() {
        if !std::is_x86_feature_detected!("cmpxchg16b") || !patches_waits() {
            return;
        }
        let page = wait_page(2);
        // SAFETY: the test's own page, which nothing runs yet.
        let done = unsafe { replace_places(&WAIT_TABLE, page, 4096, Cpu::default(), WaitForm::Pause) };
        assert_eq!(done, Replaced { replaced: [0, 0, 1, 1, 0], ..Replaced::default() });
        // SAFETY: inside the page.
        unsafe {
            assert_eq!(std::slice::from_raw_parts((page + 32) as *const u8, 6), [0x0f, 0x1f, 0x00, 0x48, 0x8b, 0x17]);
            assert_eq!(std::slice::from_raw_parts((page + 64) as *const u8, 6), [0xf3, 0x90, 0x90, 0x48, 0x8b, 0x17]);
        }
        // SAFETY: replaced by forms every CPU runs.
        let ([rax, rcx, rdx, rbx, flags], _) = unsafe { run_wait(page, 10_000) };
        assert_eq!([rax, rcx, rdx, rbx], [0, 2, 0x1234_5678_9abc_def0, 10_000]);
        assert_eq!(flags & 0x41, 0x40);
        forget_wait_page(page);
    }
}
