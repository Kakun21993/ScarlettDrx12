//! The console CPU's instructions that a PC CPU may lack, done in software,
//! and code of ours placed within reach of the title's.
//!
//! The console's CPU is a Zen 2, and titles use instructions an Intel CPU
//! (and some AMD ones) lacks: `clzero`, `monitorx`/`mwaitx`, `rdpru`, SSE4a's
//! `extrq`/`insertq`, `clwb`, `rdpid`. Each raises an illegal-instruction
//! exception here, and the crash reporter's vectored handler passes it to
//! [`emulate`] first. On the i7-14700K, the known build's start logs
//! `ClzeroLoop { end_reg: 10 }`, `Monitorx`, `Mwaitx` and `Insertq { dst: 0,
//! src: 1, reg: false, len: 16, idx: 16 }`; the emulation counter in the
//! same logs climbs by about 2,000 a second (4,194,304 in 35 minutes).
//!
//! An exception costs about a microsecond, so the hot places are rewritten
//! the first time they run, from the exception path on whichever title
//! thread got there: a `clzero` loop's `clzero; add` becomes a jump to plain
//! stores and back (`DARNER_PATCH_CLZERO`, on unless 0), `monitorx`/`mwaitx` become `pause`
//! (`DARNER_PATCH_WAITS`, on unless 0), and the immediate forms of
//! `extrq`/`insertq` a jump to plain integer code (`DARNER_PATCH_SSE4A=1`,
//! off). Other threads may be running the bytes being changed, so a place is
//! first made a `ud2` (two bytes, one store), then gets its tail and last its
//! first two bytes; a thread that faults at a place being rewritten is sent
//! back to run it again (see [`put`]). What is not rewritten is done on the
//! thread's saved registers, and what this module leaves (it returns 0) the
//! crash reporter's own fallback does. A rewritten `clzero` loop zeroes with
//! plain stores in code of ours, so a line that is not there faults in that
//! code, not at the title's `clzero`, and the crash report names our block.
//!
//! The instructions' effects are from the CPU makers' manuals: AMD64
//! Architecture Programmer's Manual (APM) vol. 3 (24594 rev. 3.39) and
//! vol. 4 (26568 rev. 3.27), Intel SDM vol. 2 (325383-093), each cited where
//! used; the decoding is in `console_insn_decode.rs`.

use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, FlushInstructionCache, M128A};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_NOACCESS, VirtualAlloc,
    VirtualProtect, VirtualQuery,
};
use windows_sys::Win32::System::Threading::{FlushProcessWriteBuffers, GetCurrentProcess, GetCurrentProcessorNumber};

#[path = "console_insn_decode.rs"]
mod decode;

/// The port source's emulation (decoding with iced-x86, every instruction done on the
/// thread's saved registers, no rewriting), used in place of ours with
/// `DARNER_PORTED_CONSOLE_INSN=1`.
#[path = "console_insn_ported.rs"]
mod ported;

use decode::{ConsoleOnly, decode, extrq, insertq};

/// Bytes of a block [`near`] gives: Windows' allocation granularity, so one
/// block is one allocation.
pub(crate) const STUBS_LEN: usize = 64 << 10;

/// A `jmp rel32` (`E9 cd`) placed at `at` that lands on `to`, or `None` if
/// `to` is more than 2 GiB from the jump's end.
pub(crate) fn jump(at: usize, to: usize) -> Option<[u8; 5]> {
    let rel = i32::try_from(to as i128 - at as i128 - 5).ok()?;
    let [a, b, c, d] = rel.to_le_bytes();
    Some([0xe9, a, b, c, d])
}

/// A fresh block of [`STUBS_LEN`] bytes, readable, writable and executable,
/// within 1 GiB and 64 KiB of `at`: a `jmp rel32` or `call rel32` reaches
/// between it and anything less than 1 GiB minus 64 KiB from `at` (a title
/// image around `at`). Leaked, since title code jumps
/// into it for the life of the process. `None` if no room is free.
pub(crate) fn near(at: usize) -> Option<usize> {
    const REACH: usize = 1 << 30;
    let home = at & !(STUBS_LEN - 1);
    (1..=REACH / STUBS_LEN)
        .flat_map(|k| [home.checked_sub(k * STUBS_LEN), home.checked_add(k * STUBS_LEN)])
        .flatten()
        .find_map(|hint| {
            // SAFETY: reserves and commits free memory at `hint`, or fails.
            let got =
                unsafe { VirtualAlloc(hint as *const _, STUBS_LEN, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) };
            (!got.is_null()).then_some(got as usize)
        })
}

/// `EXCEPTION_CONTINUE_EXECUTION`: the thread goes on with its (changed)
/// registers.
const CONTINUE: i32 = -1;
/// Not done here: the crash reporter goes on looking.
const NOT_OURS: i32 = 0;

/// For an illegal-instruction exception on `ctx`'s thread: does the
/// instruction's job, or rewrites its place to plain code and sends the
/// thread back to run that, and returns -1 (continue); 0 if the instruction
/// is not one this module does.
///
/// # Safety
/// `ctx` is the faulting thread's context, for the exception being
/// dispatched: its instruction's bytes were just fetched.
pub(crate) unsafe fn emulate(ctx: &mut CONTEXT) -> i32 {
    if switches().ported {
        // SAFETY: forwarded from the caller.
        return unsafe { ported::emulate(ctx) };
    }
    let at = ctx.Rip as usize;
    // A fault while this thread rewrites (a Rust abort is a `ud2`) is not ours, and must not wait
    // for the lock the thread holds.
    if REWRITING.get() {
        return NOT_OURS;
    }
    let mut code = [0; CODE];
    // SAFETY: the instruction's own page was just fetched; `code_at` reads past it only when committed.
    let mut n = unsafe { code_at(at, &mut code) };
    // Checked after the read: `put` lists a place before it writes a byte there, so a read that
    // met any of its writes (old bytes and new mixed) is caught here, not decoded.
    {
        let mut p = patched();
        if let Some(k) = p.sites.iter().position(|s| s.0 == at) {
            // No rewrite runs while the lock is held: the place holds what `put` wrote, unless
            // the title's code there has changed since. Then it is forgotten and read afresh.
            // SAFETY: as above.
            n = unsafe { code_at(at, &mut code) };
            let wrote = &p.sites[k].1;
            let m = n.min(wrote.len());
            if code[..m] == wrote[..m] {
                return CONTINUE;
            }
            p.sites.swap_remove(k);
        }
    }
    let Some((what, len)) = decode(&code[..n]) else {
        return NOT_OURS;
    };
    if what == ConsoleOnly::Ud2 {
        // The title's own: ours are all listed.
        return NOT_OURS;
    }
    count(at, what);
    if rewrites(what) && rewrite(at, what, len) {
        return CONTINUE;
    }
    // SAFETY: by the caller.
    if unsafe { run(ctx, what, len) } { CONTINUE } else { NOT_OURS }
}

/// Bytes read at the instruction pointer: the longest shape decoded, the
/// `clzero` loop.
const CODE: usize = 12;

/// The bytes at `at`, up to [`CODE`]: only up to the end of its page unless
/// the next page is committed. How many.
///
/// # Safety
/// `at`'s page is readable.
unsafe fn code_at(at: usize, out: &mut [u8; CODE]) -> usize {
    let room = 0x1000 - (at & 0xfff);
    let n = if room >= CODE || committed(at + room) { CODE } else { room };
    for (i, b) in out[..n].iter_mut().enumerate() {
        // SAFETY: inside the readable range above. Volatile: another thread may be rewriting it.
        *b = unsafe { ((at + i) as *const u8).read_volatile() };
    }
    n
}

/// Does `what` (of `len` bytes at `ctx.Rip`) on the saved registers; false,
/// changing nothing the title would not see, if it is left to the crash
/// reporter.
///
/// # Safety
/// As [`emulate`]; memory a `clzero` loop names is the title's to zero.
unsafe fn run(ctx: &mut CONTEXT, what: ConsoleOnly, len: usize) -> bool {
    match what {
        // The crash reporter's fallback does these, with its whole-loop paths for both.
        ConsoleOnly::Clwb | ConsoleOnly::Clzero | ConsoleOnly::Ud2 => return false,
        // SAFETY: by the caller.
        ConsoleOnly::ClzeroLoop { end_reg } => return unsafe { clzero_loop(ctx, end_reg) },
        ConsoleOnly::Rdpru => rdpru(ctx),
        // APM vol. 3, MONITORX (p. 238): arms the monitor MWAITX waits on; no register or flag changes.
        ConsoleOnly::Monitorx => {}
        // APM vol. 3, MWAITX (p. 268): "the same effect on architectural state as the NOP"; the wait only yields.
        ConsoleOnly::Mwaitx => std::thread::yield_now(),
        // SDM vol. 2B 4-548 and APM vol. 3 p. 307, RDPID: IA32_TSC_AUX, whose meaning is the operating system's; on Windows taken as the processor's number.
        // SAFETY: no arguments, no state.
        ConsoleOnly::Rdpid(reg) => *gpr(ctx, reg) = u64::from(unsafe { GetCurrentProcessorNumber() }),
        ConsoleOnly::Extrq { dst, src, len, idx } => {
            let x = xmm(ctx);
            // APM vol. 4, EXTRQ (pp. 172-173): the register form's length is in bits 5:0 of the source, its index in 13:8.
            let (len, idx) = src.map_or((len, idx), |s| (x[usize::from(s)].Low as u8, (x[usize::from(s)].Low >> 8) as u8));
            let d = &mut x[usize::from(dst)];
            d.Low = extrq(d.Low, len, idx);
        }
        ConsoleOnly::Insertq { dst, src, reg, len, idx } => {
            let x = xmm(ctx);
            let source = x[usize::from(src)];
            // APM vol. 4, INSERTQ (pp. 195-196): the register form's length is in bits 69:64 of the source, its index in 77:72.
            let high = source.High as u64;
            let (len, idx) = if reg { (high as u8, (high >> 8) as u8) } else { (len, idx) };
            let d = &mut x[usize::from(dst)];
            d.Low = insertq(d.Low, source.Low, len, idx);
        }
    }
    ctx.Rip += len as u64;
    true
}

/// A [`ConsoleOnly::ClzeroLoop`] in one go, leaving registers and flags as
/// its last pass would: zero the line at rax, step rax a line, again while
/// it is below `end_reg` (APM vol. 3, CLZERO, p. 156: the line that holds
/// the address, whatever its low bits; 64 bytes on Zen 2). False if a line is not committed
/// memory, with the loop stopped before it: the crash reporter then runs
/// into the fault the console would have.
///
/// # Safety
/// As [`run`].
unsafe fn clzero_loop(ctx: &mut CONTEXT, end_reg: u8) -> bool {
    let end = *gpr(ctx, end_reg);
    loop {
        let line = ctx.Rax & !63;
        if !committed(line as usize) {
            return false;
        }
        // SAFETY: a committed line the title asked to zero. A watched page faults into its own handler.
        unsafe { (line as *mut u8).write_bytes(0, 64) };
        ZEROED.fetch_add(64, Ordering::Relaxed);
        ctx.Rax = ctx.Rax.wrapping_add(64);
        if ctx.Rax >= end {
            break;
        }
    }
    ctx.EFlags = ctx.EFlags & !crate::crash::CMP_FLAGS | crate::crash::cmp_flags(ctx.Rax, end);
    ctx.Rip += 12;
    true
}

/// APM vol. 3, RDPRU (p. 308): ecx 0 reads MPERF, 1 APERF, to edx:eax, and
/// any unsupported ecx returns zero. Both count cycles, at the nominal and at
/// the actual frequency; the time-stamp counter stands in for both, as for a
/// core that never changes frequency. The flags are left as they are: the
/// manual's flags table clears OF, SF, ZF, AF and PF and modifies CF without
/// saying how, and a Zen 3 measured in user mode changed none (the crash
/// reporter's fallback, `crash.rs`, which does the same).
fn rdpru(ctx: &mut CONTEXT) {
    let known = ctx.Rcx as u32 <= 1;
    // SAFETY: reads the time-stamp counter.
    let value = if known { unsafe { std::arch::x86_64::_rdtsc() } } else { 0 };
    ctx.Rax = value & 0xffff_ffff;
    ctx.Rdx = value >> 32;
}

/// The thread's saved xmm registers.
fn xmm(ctx: &mut CONTEXT) -> &mut [M128A; 16] {
    // SAFETY: an exception's context holds the floating-point state (CONTEXT_FLOATING_POINT).
    unsafe { &mut ctx.Anonymous.FltSave.XmmRegisters }
}

/// The general register numbered `n` as instructions encode it.
fn gpr(ctx: &mut CONTEXT, n: u8) -> &mut u64 {
    match n & 15 {
        0 => &mut ctx.Rax,
        1 => &mut ctx.Rcx,
        2 => &mut ctx.Rdx,
        3 => &mut ctx.Rbx,
        4 => &mut ctx.Rsp,
        5 => &mut ctx.Rbp,
        6 => &mut ctx.Rsi,
        7 => &mut ctx.Rdi,
        8 => &mut ctx.R8,
        9 => &mut ctx.R9,
        10 => &mut ctx.R10,
        11 => &mut ctx.R11,
        12 => &mut ctx.R12,
        13 => &mut ctx.R13,
        14 => &mut ctx.R14,
        _ => &mut ctx.R15,
    }
}

static EMULATED: AtomicU64 = AtomicU64::new(0);
static ASKED: AtomicU64 = AtomicU64::new(0);
static ZEROED: AtomicU64 = AtomicU64::new(0);

/// Counts `what` at `at`: one warning a kind, and the totals at every power
/// of two from 65,536.
fn count(at: usize, what: ConsoleOnly) {
    static LOGGED: AtomicU16 = AtomicU16::new(0);
    let kind = 1u16
        << match what {
            ConsoleOnly::Clwb => 0,
            ConsoleOnly::Clzero => 1,
            ConsoleOnly::ClzeroLoop { .. } => 2,
            ConsoleOnly::Rdpru => 3,
            ConsoleOnly::Monitorx => 4,
            ConsoleOnly::Mwaitx => 5,
            ConsoleOnly::Rdpid(_) => 6,
            ConsoleOnly::Extrq { .. } => 7,
            ConsoleOnly::Insertq { .. } => 8,
            ConsoleOnly::Ud2 => 9,
        };
    if LOGGED.fetch_or(kind, Ordering::Relaxed) & kind == 0 {
        tracing::warn!(
            instruction = ?what,
            at = format_args!("{at:#x}"),
            "a console CPU instruction this CPU lacks: emulated (logged once)"
        );
    }
    let n = EMULATED.fetch_add(1, Ordering::Relaxed) + 1;
    if n >= 1 << 16 && n.is_power_of_two() {
        tracing::info!(
            emulated = n,
            asked = ASKED.load(Ordering::Relaxed),
            zeroed_mb = ZEROED.load(Ordering::Relaxed) >> 20,
            "console CPU instructions emulated so far, the times Windows was asked about memory for them, and what clzero loops zeroed"
        );
    }
}

/// Whether `at` lies in committed memory that is not `PAGE_NOACCESS`.
/// Windows' answers are remembered (a region a hit) unless
/// `DARNER_CLZERO_ASK=1`. shortcut: a region freed after it was remembered
/// still counts, and a write there faults inside the handler, as the
/// title's would have outside it; ask every time if that is ever seen.
fn committed(at: usize) -> bool {
    static KNOWN: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
    let remember = !switches().ask;
    if remember && KNOWN.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(start, end)| (start..end).contains(&at)) {
        return true;
    }
    ASKED.fetch_add(1, Ordering::Relaxed);
    // SAFETY: a plain-data struct, all zeroes valid.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: only fills `info`.
    if unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
        return false;
    }
    let yes = info.State == MEM_COMMIT && info.Protect & PAGE_NOACCESS == 0;
    if yes && remember {
        let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        if known.len() == 64 {
            known.remove(0);
        }
        let start = info.BaseAddress as usize;
        known.push((start, start + info.RegionSize));
    }
    yes
}

/// The switches, read once.
struct Switches {
    ask: bool,
    clzero: bool,
    waits: bool,
    sse4a: bool,
    /// `DARNER_PORTED_CONSOLE_INSN=1`: the port source's emulation instead (see [`ported`]).
    ported: bool,
}

fn switches() -> &'static Switches {
    static ON: OnceLock<Switches> = OnceLock::new();
    ON.get_or_init(|| {
        let value = |name| std::env::var_os(name);
        let on_unless_0 = |name| value(name).is_none_or(|v| v != "0");
        let on_if_1 = |name| value(name).is_some_and(|v| v == "1");
        Switches {
            ask: on_if_1("DARNER_CLZERO_ASK"),
            clzero: on_unless_0("DARNER_PATCH_CLZERO"),
            waits: on_unless_0("DARNER_PATCH_WAITS"),
            sse4a: on_if_1("DARNER_PATCH_SSE4A"),
            ported: on_if_1("DARNER_PORTED_CONSOLE_INSN"),
        }
    })
}

/// Whether `what`'s place is to be rewritten, by the switches.
fn rewrites(what: ConsoleOnly) -> bool {
    let on = switches();
    match what {
        ConsoleOnly::ClzeroLoop { .. } => on.clzero,
        ConsoleOnly::Monitorx | ConsoleOnly::Mwaitx => on.waits,
        ConsoleOnly::Extrq { src: None, .. } | ConsoleOnly::Insertq { reg: false, .. } => on.sse4a,
        _ => false,
    }
}

/// The places rewritten (with the bytes written there), and the block their
/// code goes in.
struct Patches {
    sites: Vec<(usize, Vec<u8>)>,
    block: usize,
    used: usize,
}

impl Patches {
    fn has(&self, at: usize) -> bool {
        self.sites.iter().any(|s| s.0 == at)
    }

    /// Whether code for `at` needs a fresh block.
    fn full_for(&self, at: usize) -> bool {
        self.block == 0 || self.used + MAX_STUB > STUBS_LEN || jump(at, self.block + self.used).is_none()
    }
}

thread_local! {
    /// Set while this thread is in [`rewrite`].
    static REWRITING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`Patches`], locked. Title threads take it from the exception path.
fn patched() -> MutexGuard<'static, Patches> {
    static PATCHES: Mutex<Patches> = Mutex::new(Patches { sites: Vec::new(), block: 0, used: 0 });
    PATCHES.lock().unwrap_or_else(|e| e.into_inner())
}

/// The longest code [`stub`] makes.
const MAX_STUB: usize = 128;

/// Rewrites `what`, `len` bytes at `at`, to plain code: in place (the
/// waits, to `pause; nop`) or as a jump to code of ours. True once the
/// place runs the new code (or another thread rewrote it first).
fn rewrite(at: usize, what: ConsoleOnly, len: usize) -> bool {
    // A loop's `clzero; add rax, 0x40` only (7 bytes): its `cmp` and `jb` stay where they are,
    // so code that enters the loop at its condition still finds them.
    let len = if matches!(what, ConsoleOnly::ClzeroLoop { .. }) { 7 } else { len };
    struct Rewriting;
    impl Drop for Rewriting {
        fn drop(&mut self) {
            REWRITING.set(false);
        }
    }
    REWRITING.set(true);
    let _rewriting = Rewriting;
    let in_place = matches!(what, ConsoleOnly::Monitorx | ConsoleOnly::Mwaitx);
    // A new block is looked for without the lock, which every fault takes: the search can
    // take thousands of tries. A block not needed after all is left unused.
    // (Its own statement: a guard in a statement lives to the statement's end.)
    let needs_block = !in_place && patched().full_for(at);
    let fresh = needs_block.then(|| near(at)).flatten();
    let mut p = patched();
    if p.has(at) {
        return true;
    }
    let new = match what {
        // SDM vol. 2B, PAUSE: F3 90. The third byte a nop (90).
        ConsoleOnly::Monitorx | ConsoleOnly::Mwaitx => vec![0xf3, 0x90, 0x90],
        _ => {
            if p.full_for(at) {
                let Some(block) = fresh else {
                    return false;
                };
                (p.block, p.used) = (block, 0);
            }
            let to = p.block + p.used;
            let (Some(body), Some(entry)) = (stub(what, to, at + len), jump(at, to)) else {
                return false;
            };
            // SAFETY: our own block, unused from `to` on: nothing runs it yet.
            unsafe {
                std::ptr::copy_nonoverlapping(body.as_ptr(), to as *mut u8, body.len());
                FlushInstructionCache(GetCurrentProcess(), to as *const _, body.len());
            }
            p.used += body.len().next_multiple_of(16);
            let mut new = entry.to_vec();
            new.resize(len, 0x90);
            new
        }
    };
    // SAFETY: `at` holds the `len` bytes of `what`, which were just decoded there.
    unsafe { put(&mut p.sites, at, &new) }
}

/// Writes `new` over the instruction of the same length at `at`, which other
/// threads may be running: `ud2` over its first two bytes, then its tail,
/// then its own first two bytes, each pair one store. A thread fetching it
/// meanwhile runs the old instruction (and faults), or `ud2` (and faults), or
/// the new one, and [`emulate`] sends the faulting ones back to `at`, which
/// is in `sites` from the start. (This way of changing code other threads
/// run is our own design. Each two-byte store is one `mov`, and a place
/// whose first two bytes straddle a cache line is left as it is, so that
/// the store never splits.) False if nothing was written.
///
/// # Safety
/// `at` is code of `new.len()` bytes, one instruction or a run of them
/// nothing else jumps into.
unsafe fn put(sites: &mut Vec<(usize, Vec<u8>)>, at: usize, new: &[u8]) -> bool {
    if new.len() < 2 || at % 64 == 63 {
        return false;
    }
    let mut old = 0;
    // SAFETY: the caller's code.
    if unsafe { VirtualProtect(at as *const _, new.len(), PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
        return false;
    }
    sites.push((at, new.to_vec()));
    // SAFETY: writable now (above); the caller's code. Volatile: other threads read it.
    // FlushProcessWriteBuffers between the steps is our own hardening: every other processor
    // has seen the guard before the tail changes, and the tail before the head.
    unsafe {
        store2(at, [0x0f, 0x0b]);
        FlushProcessWriteBuffers();
        for (i, &b) in new.iter().enumerate().skip(2) {
            ((at + i) as *mut u8).write_volatile(b);
        }
        FlushInstructionCache(GetCurrentProcess(), at as *const _, new.len());
        FlushProcessWriteBuffers();
        store2(at, [new[0], new[1]]);
        VirtualProtect(at as *const _, new.len(), old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, new.len());
    }
    true
}

/// Two bytes at `at` in one store.
///
/// # Safety
/// `at..at + 2` is writable.
unsafe fn store2(at: usize, bytes: [u8; 2]) {
    // SAFETY: by the caller.
    unsafe {
        std::arch::asm!(
            "mov word ptr [{at}], {value:x}",
            at = in(reg) at,
            value = in(reg) u16::from_le_bytes(bytes),
            options(nostack, preserves_flags),
        );
    }
}

/// Code of ours at `to` that does `what` with plain instructions and jumps
/// to `back`; `None` for what has none, or out of reach.
fn stub(what: ConsoleOnly, to: usize, back: usize) -> Option<Vec<u8>> {
    let mut c = match what {
        ConsoleOnly::ClzeroLoop { .. } => clzero_stub(),
        ConsoleOnly::Insertq { dst, src, reg: false, len, idx } => insertq_stub(dst, src, len, idx)?,
        ConsoleOnly::Extrq { dst, src: None, len, idx } => extrq_stub(dst, len, idx)?,
        _ => return None,
    };
    c.extend(jump(to + c.len(), back)?);
    debug_assert!(c.len() <= MAX_STUB);
    Some(c)
}

/// A loop's `clzero; add rax, 0x40` with plain stores: eight `mov qword
/// [line+8k], 0`, then the loop's own `add`, before the jump back to its
/// `cmp`.
fn clzero_stub() -> Vec<u8> {
    let mut c = vec![0x50, 0x48, 0x83, 0xe0, 0xc0]; // push rax; and rax, -64
    for k in 0..8 {
        c.extend([0x48, 0xc7, 0x40, k * 8, 0, 0, 0, 0]); // mov qword [rax+8k], 0
    }
    c.extend([0x58, 0x48, 0x83, 0xc0, 0x40]); // pop rax; add rax, 0x40
    c
}

/// REX.W, with REX.R for a register number of 8 or more in ModRM.reg.
fn rex_w(reg: u8) -> u8 {
    0x48 | (reg & 8) >> 1
}

/// The field a length and index give (length 0: 64), or `None` past bit 63,
/// which the manual leaves undefined and the emulation keeps.
fn field(len: u8, idx: u8) -> Option<(u8, u8)> {
    let len = if len == 0 { 64 } else { len };
    (len + idx <= 64).then_some((len, idx))
}

/// `insertq xmm dst, xmm src, len, idx` in integer code: rax and rcx and the
/// flags saved on the stack (no red zone on Windows), the low halves moved
/// out with `movq`, the field cleared by rotating it to the bottom, the
/// source's bits shifted into place, back with `pinsrq` (the high half kept).
fn insertq_stub(dst: u8, src: u8, len: u8, idx: u8) -> Option<Vec<u8>> {
    let (len, idx) = field(len, idx)?;
    let mut c = vec![0x50, 0x51, 0x9c]; // push rax; push rcx; pushfq
    c.extend([0x66, rex_w(dst), 0x0f, 0x7e, 0xc0 | (dst & 7) << 3]); // movq rax, xmm dst
    c.extend([0x66, rex_w(src), 0x0f, 0x7e, 0xc1 | (src & 7) << 3]); // movq rcx, xmm src
    if len == 64 {
        c.extend([0x48, 0x89, 0xc8]); // mov rax, rcx
    } else {
        c.extend([0x48, 0xc1, 0xe1, 64 - len]); // shl rcx, 64 - len
        c.extend([0x48, 0xc1, 0xe9, 64 - len - idx]); // shr rcx, 64 - len - idx
        c.extend([0x48, 0xc1, 0xc8, idx]); // ror rax, idx
        c.extend([0x48, 0xc1, 0xe8, len]); // shr rax, len
        c.extend([0x48, 0xc1, 0xe0, len]); // shl rax, len
        c.extend([0x48, 0xc1, 0xc0, idx]); // rol rax, idx
        c.extend([0x48, 0x09, 0xc8]); // or rax, rcx
    }
    c.extend([0x66, rex_w(dst), 0x0f, 0x3a, 0x22, 0xc0 | (dst & 7) << 3, 0]); // pinsrq xmm dst, rax, 0
    c.extend([0x9d, 0x59, 0x58]); // popfq; pop rcx; pop rax
    Some(c)
}

/// `extrq xmm dst, len, idx` in integer code, as [`insertq_stub`]: the field
/// shifted to the top, then down to the bottom.
fn extrq_stub(dst: u8, len: u8, idx: u8) -> Option<Vec<u8>> {
    let (len, idx) = field(len, idx)?;
    let mut c = vec![0x50, 0x9c]; // push rax; pushfq
    c.extend([0x66, rex_w(dst), 0x0f, 0x7e, 0xc0 | (dst & 7) << 3]); // movq rax, xmm dst
    if len < 64 {
        c.extend([0x48, 0xc1, 0xe0, 64 - len - idx]); // shl rax, 64 - len - idx
        c.extend([0x48, 0xc1, 0xe8, 64 - len]); // shr rax, 64 - len
    }
    c.extend([0x66, rex_w(dst), 0x0f, 0x3a, 0x22, 0xc0 | (dst & 7) << 3, 0]); // pinsrq xmm dst, rax, 0
    c.extend([0x9d, 0x58]); // popfq; pop rax
    Some(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> CONTEXT {
        // SAFETY: a plain-data struct, all zeroes valid.
        unsafe { std::mem::zeroed() }
    }

    /// Fresh code memory of ours, near this test code.
    fn block() -> usize {
        near(block as fn() -> usize as usize).expect("room for code")
    }

    #[test]
    fn jump_reaches_2_gib_each_way_and_no_further() {
        let at = 0x7ff6_0000_0000usize;
        assert_eq!(jump(at, at + 5), Some([0xe9, 0, 0, 0, 0]));
        assert_eq!(jump(at, at), Some([0xe9, 0xfb, 0xff, 0xff, 0xff]));
        assert_eq!(jump(at, at + 5 + i32::MAX as usize), Some([0xe9, 0xff, 0xff, 0xff, 0x7f]));
        assert_eq!(jump(at, at + 5 + i32::MAX as usize + 1), None);
        assert_eq!(jump(at, at + 5 - (1 << 31)), Some([0xe9, 0, 0, 0, 0x80]));
        assert_eq!(jump(at, at + 5 - (1 << 31) - 1), None);
        assert_eq!(jump(usize::MAX - 4, 0), None);
    }

    /// The farthest blocks `near` tries, 1 GiB either side of `at`'s granule: both ends of the
    /// block reach `at` and are reached from it, with 1 GiB to spare.
    #[test]
    fn a_block_at_the_far_edge_reaches_both_ways() {
        let at = 0x7ff6_1234_5678usize;
        let home = at & !(STUBS_LEN - 1);
        for block in [home - (1 << 30), home + (1 << 30)] {
            for end in [block, block + STUBS_LEN - 5] {
                assert!(jump(at, end).is_some() && jump(end, at).is_some(), "{end:#x}");
                assert!(end.abs_diff(at) < (1 << 30) + STUBS_LEN);
            }
        }
    }

    #[test]
    fn near_gives_fresh_writable_blocks_within_reach() {
        let here = near_gives_fresh_writable_blocks_within_reach as fn() as usize;
        let (a, b) = (near(here).unwrap(), near(here).unwrap());
        assert_ne!(a, b);
        for block in [a, b] {
            assert!(block.abs_diff(here) < 1 << 30);
            assert!(jump(here, block + STUBS_LEN - 1).is_some());
            assert!(jump(block + STUBS_LEN - 5, here).is_some());
            // SAFETY: the block just made, STUBS_LEN bytes.
            unsafe {
                (block as *mut u8).write_bytes(0xcc, STUBS_LEN);
                assert_eq!(*((block + STUBS_LEN - 1) as *const u8), 0xcc);
            }
        }
    }

    #[test]
    fn clzero_loop_zeroes_up_to_its_end() {
        #[repr(align(64))]
        struct Lines([u8; 256]);
        let mut lines = Lines([0xff; 256]);
        let base = lines.0.as_mut_ptr() as u64;
        let mut ctx = context();
        (ctx.Rax, ctx.R10, ctx.Rip) = (base + 8, base + 192, 0x1000);
        // SAFETY: the lines are ours.
        assert!(unsafe { run(&mut ctx, ConsoleOnly::ClzeroLoop { end_reg: 10 }, 12) });
        assert!(lines.0[..192].iter().all(|&b| b == 0) && lines.0[192..].iter().all(|&b| b == 0xff));
        assert_eq!((ctx.Rax, ctx.Rip), (base + 200, 0x100c));
        assert_eq!(ctx.EFlags & crate::crash::CMP_FLAGS, crate::crash::cmp_flags(base + 200, base + 192));
    }

    #[test]
    fn clzero_loop_zeroes_one_line_when_already_at_its_end() {
        #[repr(align(64))]
        struct Lines([u8; 128]);
        let mut lines = Lines([0xff; 128]);
        let base = lines.0.as_mut_ptr() as u64;
        let mut ctx = context();
        (ctx.Rax, ctx.Rdx) = (base, base);
        // SAFETY: the lines are ours.
        assert!(unsafe { run(&mut ctx, ConsoleOnly::ClzeroLoop { end_reg: 2 }, 12) });
        assert!(lines.0[..64].iter().all(|&b| b == 0) && lines.0[64..].iter().all(|&b| b == 0xff));
        assert_eq!(ctx.Rax, base + 64);
    }

    #[test]
    fn clzero_loop_stops_at_memory_that_is_not_there() {
        let mut ctx = context();
        (ctx.Rax, ctx.R10, ctx.Rip) = (0x40, 0x1000, 0x1000);
        // SAFETY: the first page is never committed, so nothing is written.
        assert!(!unsafe { run(&mut ctx, ConsoleOnly::ClzeroLoop { end_reg: 10 }, 12) });
        assert_eq!((ctx.Rax, ctx.Rip), (0x40, 0x1000));
    }

    #[test]
    fn clwb_clzero_and_ud2_are_left_to_the_crash_reporter() {
        for what in [ConsoleOnly::Clwb, ConsoleOnly::Clzero, ConsoleOnly::Ud2] {
            let mut ctx = context();
            ctx.Rip = 0x1000;
            // SAFETY: nothing is touched.
            assert!(!unsafe { run(&mut ctx, what, 3) });
            assert_eq!(ctx.Rip, 0x1000);
        }
    }

    #[test]
    fn rdpru_reads_two_counters_and_zero_for_others() {
        let mut ctx = context();
        ctx.Rcx = 1;
        // SAFETY: registers only.
        assert!(unsafe { run(&mut ctx, ConsoleOnly::Rdpru, 3) });
        assert!(ctx.Rax | ctx.Rdx != 0 && ctx.Rax >> 32 == 0 && ctx.Rdx >> 32 == 0);
        assert_eq!(ctx.EFlags, 0); // flags untouched
        (ctx.Rcx, ctx.Rax, ctx.Rdx, ctx.EFlags) = (2, 7, 7, 0x8d5 | 0x200);
        // SAFETY: registers only.
        assert!(unsafe { run(&mut ctx, ConsoleOnly::Rdpru, 3) });
        assert_eq!((ctx.Rax, ctx.Rdx, ctx.Rip, ctx.EFlags), (0, 0, 6, 0x8d5 | 0x200));
    }

    #[test]
    fn monitorx_and_mwaitx_go_on() {
        let mut ctx = context();
        // SAFETY: registers only.
        assert!(unsafe { run(&mut ctx, ConsoleOnly::Monitorx, 3) });
        // SAFETY: registers only.
        assert!(unsafe { run(&mut ctx, ConsoleOnly::Mwaitx, 3) });
        assert_eq!(ctx.Rip, 6);
    }

    #[test]
    fn rdpid_gives_the_processor_number() {
        let mut ctx = context();
        ctx.R11 = u64::MAX;
        // SAFETY: registers only.
        assert!(unsafe { run(&mut ctx, ConsoleOnly::Rdpid(11), 5) });
        assert!(ctx.R11 < 4096);
        assert_eq!(ctx.Rip, 5);
    }

    #[test]
    fn extrq_both_forms() {
        let mut ctx = context();
        xmm(&mut ctx)[2] = M128A { Low: 0x1234_5678_9abc_def0, High: 5 };
        // SAFETY: registers only.
        assert!(unsafe { run(&mut ctx, ConsoleOnly::Extrq { dst: 2, src: None, len: 8, idx: 4 }, 6) });
        assert_eq!((xmm(&mut ctx)[2].Low, xmm(&mut ctx)[2].High), (0xef, 5));
        xmm(&mut ctx)[9].Low = 0xffff_0000;
        xmm(&mut ctx)[3].Low = 16 << 8 | 12; // index 16, length 12
        // SAFETY: registers only.
        assert!(unsafe { run(&mut ctx, ConsoleOnly::Extrq { dst: 9, src: Some(3), len: 0, idx: 0 }, 5) });
        assert_eq!(xmm(&mut ctx)[9].Low, 0xfff);
    }

    #[test]
    fn insertq_both_forms() {
        let mut ctx = context();
        xmm(&mut ctx)[0] = M128A { Low: u64::MAX, High: 5 };
        xmm(&mut ctx)[1].Low = 0x1234;
        let what = ConsoleOnly::Insertq { dst: 0, src: 1, reg: false, len: 16, idx: 16 };
        // SAFETY: registers only.
        assert!(unsafe { run(&mut ctx, what, 6) });
        assert_eq!((xmm(&mut ctx)[0].Low, xmm(&mut ctx)[0].High), (0xffff_ffff_1234_ffff, 5));
        xmm(&mut ctx)[12].Low = 0;
        xmm(&mut ctx)[1] = M128A { Low: 0xab, High: 4 << 8 | 8 }; // index 4 (bits 77:72), length 8 (69:64)
        // SAFETY: registers only.
        assert!(unsafe { run(&mut ctx, ConsoleOnly::Insertq { dst: 12, src: 1, reg: true, len: 0, idx: 0 }, 5) });
        assert_eq!(xmm(&mut ctx)[12].Low, 0xab0);
    }

    /// `code` then `ret`, in fresh code memory: where it starts.
    fn place(code: &[u8]) -> usize {
        let at = block() + 0x100;
        // SAFETY: our fresh block.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, code.len());
            *((at + code.len()) as *mut u8) = 0xc3;
        }
        at
    }

    /// Rewrites the instruction at `at` as on its first run.
    fn rewritten(at: usize) -> ConsoleOnly {
        // SAFETY: our block, with room past the code.
        let (what, len) = decode(unsafe { std::slice::from_raw_parts(at as *const u8, CODE) }).unwrap();
        assert!(rewrite(at, what, len));
        assert!(patched().has(at));
        what
    }

    #[test]
    fn a_rewritten_clzero_loop_runs_plain_stores() {
        let at = place(&[0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xd0, 0x72, 0xf4]);
        assert_eq!(rewritten(at), ConsoleOnly::ClzeroLoop { end_reg: 10 });
        // SAFETY: our block.
        assert_eq!(unsafe { *(at as *const u8) }, 0xe9);
        #[repr(align(64))]
        struct Lines([u8; 256]);
        let mut lines = Lines([0xff; 256]);
        let base = lines.0.as_mut_ptr() as u64;
        let rax: u64;
        // SAFETY: the rewritten loop and its `ret`, zeroing our lines.
        unsafe {
            std::arch::asm!("call {f}", f = in(reg) at, inout("rax") base => rax, in("r10") base + 128, clobber_abi("C"));
        }
        assert!(lines.0[..128].iter().all(|&b| b == 0) && lines.0[128..].iter().all(|&b| b == 0xff));
        assert_eq!(rax, base + 128);
        // SAFETY: our block; the `cmp` and `jb` were left in place.
        assert_eq!(unsafe { *((at + 7) as *const [u8; 5]) }, [0x4c, 0x39, 0xd0, 0x72, 0xf4]);
    }

    /// A loop entered at its condition (`jmp cond; top: clzero; add; cond: cmp; jb top`) still
    /// works once rewritten: nothing when rax starts at the end, every line below it otherwise.
    #[test]
    fn a_rewritten_clzero_loop_entered_at_its_compare() {
        // jmp +7 (EB 07) to the cmp, then the loop.
        let start = place(&[0xeb, 0x07, 0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xd0, 0x72, 0xf4]);
        rewritten(start + 2);
        #[repr(align(64))]
        struct Lines([u8; 256]);
        let mut lines = Lines([0xff; 256]);
        let base = lines.0.as_mut_ptr() as u64;
        for (end, zeroed) in [(base, 0), (base + 192, 192)] {
            let rax: u64;
            // SAFETY: the rewritten loop and its `ret`, zeroing our lines.
            unsafe {
                std::arch::asm!("call {f}", f = in(reg) start, inout("rax") base => rax, in("r10") end, clobber_abi("C"));
            }
            assert!(lines.0[..zeroed].iter().all(|&b| b == 0) && lines.0[zeroed..].iter().all(|&b| b == 0xff));
            assert_eq!(rax, end);
        }
    }

    /// Runs `at` (an SSE4a instruction on xmm0 and xmm1, and `ret`) with
    /// those low halves: xmm0's after.
    fn call_sse(at: usize, x0: u64, x1: u64) -> u64 {
        let out: u64;
        // SAFETY: rewritten code of ours, on xmm0 and xmm1 only, then `ret`.
        unsafe {
            std::arch::asm!(
                "movq xmm0, {a}",
                "movq xmm1, {b}",
                "call {f}",
                "movq rax, xmm0",
                a = in(reg) x0,
                b = in(reg) x1,
                f = in(reg) at,
                lateout("rax") out,
                out("xmm0") _,
                out("xmm1") _,
                clobber_abi("C"),
            );
        }
        out
    }

    #[test]
    fn rewritten_insertq_and_extrq_give_what_the_emulation_gives() {
        for (len, idx) in [(16, 16), (1, 0), (8, 56), (0, 0), (63, 1)] {
            let at = place(&[0xf2, 0x0f, 0x78, 0xc1, len, idx]);
            rewritten(at);
            let (x0, x1) = (0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210);
            assert_eq!(call_sse(at, x0, x1), insertq(x0, x1, len, idx), "insertq {len} {idx}");
            let at = place(&[0x66, 0x0f, 0x78, 0xc0, len, idx]);
            rewritten(at);
            assert_eq!(call_sse(at, x0, x1), extrq(x0, len, idx), "extrq {len} {idx}");
        }
    }

    #[test]
    fn a_field_past_bit_63_is_not_rewritten() {
        assert_eq!(stub(ConsoleOnly::Insertq { dst: 0, src: 1, reg: false, len: 16, idx: 56 }, 0x1000, 0x2000), None);
        assert_eq!(stub(ConsoleOnly::Extrq { dst: 0, src: None, len: 0, idx: 1 }, 0x1000, 0x2000), None);
    }

    #[test]
    fn waits_become_pause_and_a_thread_at_a_rewritten_place_goes_back() {
        let at = place(&[0x0f, 0x01, 0xfb]);
        let mut ctx = context();
        ctx.Rip = at as u64;
        // SAFETY: our code memory; the instruction is rewritten in place, as the default asks.
        assert_eq!(unsafe { emulate(&mut ctx) }, CONTINUE);
        // SAFETY: our block.
        assert_eq!(unsafe { *(at as *const [u8; 3]) }, [0xf3, 0x90, 0x90]);
        assert_eq!(ctx.Rip, at as u64);
        // A thread that faulted on the old bytes runs the new ones.
        // SAFETY: as above.
        assert_eq!(unsafe { emulate(&mut ctx) }, CONTINUE);
        // SAFETY: `pause; nop; ret`.
        unsafe { std::mem::transmute::<usize, extern "C" fn()>(at)() };
    }

    /// Plain `clwb` and `clzero` stay the crash reporter's: its fallback does whole write-back
    /// and zeroing loops in one exception, which this module's decoding cannot see.
    #[test]
    fn plain_clwb_and_clzero_go_to_the_crash_reporters_loops() {
        for code in [&[0x66, 0x0f, 0xae, 0x30][..], &[0x0f, 0x01, 0xfc]] {
            let at = place(code);
            let mut ctx = context();
            ctx.Rip = at as u64;
            // SAFETY: our code memory; nothing is written for either.
            assert_eq!(unsafe { emulate(&mut ctx) }, NOT_OURS);
            assert_eq!(ctx.Rip, at as u64);
            assert!(!patched().has(at));
        }
    }

    /// A rewritten place whose code the title has changed since is forgotten and decoded afresh,
    /// not sent back to run forever.
    #[test]
    fn a_rewritten_place_that_changed_is_read_afresh() {
        let at = place(&[0x0f, 0x01, 0xfa]);
        let mut ctx = context();
        ctx.Rip = at as u64;
        // SAFETY: our code memory, rewritten in place by default.
        assert_eq!(unsafe { emulate(&mut ctx) }, CONTINUE);
        // The title's code changes: a `ud2` of its own where the `pause` was.
        // SAFETY: our block.
        unsafe { *(at as *mut [u8; 3]) = [0x0f, 0x0b, 0x90] };
        // SAFETY: as above.
        assert_eq!(unsafe { emulate(&mut ctx) }, NOT_OURS);
        assert!(!patched().has(at));
    }

    /// A fault on a thread that is rewriting (a Rust abort while it holds the lock) is not ours.
    #[test]
    fn a_fault_while_rewriting_does_not_wait_for_the_lock() {
        let at = place(&[0x0f, 0x01, 0xfd]);
        let mut ctx = context();
        ctx.Rip = at as u64;
        let _held = patched();
        REWRITING.set(true);
        // SAFETY: our code memory; returns before the lock.
        let r = unsafe { emulate(&mut ctx) };
        REWRITING.set(false);
        assert_eq!(r, NOT_OURS);
    }

    #[test]
    fn the_titles_own_ud2_is_not_ours() {
        let at = place(&[0x0f, 0x0b]);
        let mut ctx = context();
        ctx.Rip = at as u64;
        // SAFETY: our code memory.
        assert_eq!(unsafe { emulate(&mut ctx) }, NOT_OURS);
    }

    #[test]
    fn a_place_whose_first_two_bytes_straddle_a_line_is_left() {
        let at = block() + 63;
        let mut sites = Vec::new();
        // SAFETY: our block.
        assert!(!unsafe { put(&mut sites, at, &[0xf3, 0x90, 0x90]) });
        assert!(sites.is_empty());
    }
}
