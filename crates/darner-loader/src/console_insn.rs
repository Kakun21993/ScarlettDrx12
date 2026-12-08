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
//!
//! The places a known build's hook tables name (`darner_game::hooks`, `console_places`) are
//! rewritten before any thread of the title runs ([`replace_known`], `DARNER_PATCH_AT_LOAD`,
//! on unless 0), with the code their first fault would get; every other place that still
//! faults in the title's code is logged once with its offset and bytes, so that the table can
//! be completed ([`note_place`]).
//!
//! Nothing is rewritten that this CPU runs ([`replaces`], one gate for both paths): on an AMD
//! CPU with SSE4a, CLZERO and MONITORX the title's own instructions are the best
//! implementation and never fault. The table's 6-byte wait places become `umonitor` and a
//! timed `umwait` where the CPU has WAITPKG ([`wait_form`], `DARNER_WAIT_INSN`); `pause`
//! burnt a core while one of the title's threads waited.

use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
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

use crate::{ConsoleKind, ConsolePlace};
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
    note_place(at, what, &code[..len.min(n)]);
    // The same gate as at load (a CPU that runs the instruction never faults on it here).
    let gated = kind_of(what).is_some_and(|kind| replaces(kind, Cpu::this()));
    if gated && rewrites(what) && rewrite(at, what, len) {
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
    // SDM vol. 2B, PAUSE: F3 90. The third byte a nop (90).
    let in_place = matches!(what, ConsoleOnly::Monitorx | ConsoleOnly::Mwaitx).then_some(&[0xf3, 0x90, 0x90][..]);
    replace(at, len, in_place, |to| stub(what, to, at + len))
}

/// Rewrites the `len` bytes at `at`: to `in_place` (of `len` bytes), or else to a jump to the
/// code `body` makes for the address it is given in our block (code that ends in its own jump
/// back), the rest of the `len` bytes `nop`s. True once the place runs the new code (or
/// another thread rewrote it first).
fn replace(at: usize, len: usize, in_place: Option<&[u8]>, body: impl FnOnce(usize) -> Option<Vec<u8>>) -> bool {
    struct Rewriting;
    impl Drop for Rewriting {
        fn drop(&mut self) {
            REWRITING.set(false);
        }
    }
    REWRITING.set(true);
    let _rewriting = Rewriting;
    // A new block is looked for without the lock, which every fault takes: the search can
    // take thousands of tries. A block not needed after all is left unused.
    // (Its own statement: a guard in a statement lives to the statement's end.)
    let needs_block = in_place.is_none() && patched().full_for(at);
    let fresh = needs_block.then(|| near(at)).flatten();
    let mut p = patched();
    if p.has(at) {
        return true;
    }
    let new = match in_place {
        Some(new) => {
            if new.len() != len {
                return false;
            }
            new.to_vec()
        }
        None => {
            if p.full_for(at) {
                let Some(block) = fresh else {
                    return false;
                };
                (p.block, p.used) = (block, 0);
            }
            let to = p.block + p.used;
            let (Some(body), Some(entry)) = (body(to), jump(at, to)) else {
                return false;
            };
            if body.len() > MAX_STUB || len < entry.len() {
                return false;
            }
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
    // SAFETY: `at` holds `len` bytes of the title's instructions, just decoded there (from a
    // fault) or compared with a build's table (at load).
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
        static CPU: OnceLock<Cpu> = OnceLock::new();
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

/// Whether a place of `kind` is rewritten on `cpu`: only where the CPU lacks the instruction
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
    /// `pause` and a no-op in place, as the first fault's rewrite.
    Pause,
}

/// The [`WaitForm`] for `cpu` and `DARNER_WAIT_INSN` (`asked`: unset, `auto` or `umwait`:
/// `umwait` where the CPU has WAITPKG; `pause`: the form before), and why.
fn wait_form(cpu: Cpu, asked: Option<&str>) -> (WaitForm, &'static str) {
    match asked.map(str::trim) {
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

/// Whether the places of the build's table are rewritten once the image is mapped and before
/// any thread of the title runs ([`replace_known`]), each as its first fault would rewrite it.
/// Then no thread can be inside one while it changes, which is why `insertq` is rewritten here
/// although `DARNER_PATCH_SSE4A` stays off for the first-fault path: at standstill the
/// title's `insertq` faulted about 3,300 times a second. On by default;
/// `DARNER_PATCH_AT_LOAD=0` changes not one byte at load (the first-fault path is the same
/// either way).
fn patches_at_load() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_PATCH_AT_LOAD").is_none_or(|v| v.to_string_lossy().trim() != "0"))
}

/// The title's image (base, size), from [`replace_known`]: a fault inside it is logged by its
/// offset ([`note_place`]).
static TITLE: OnceLock<(usize, usize)> = OnceLock::new();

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

/// The table's kind of `what`, for the forms [`replace_known`] rewrites.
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
    let (what, n) = decode(insn)?;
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
    if !(base..base + size).contains(&at) || PLACES_LOGGED.load(Ordering::Relaxed) >= MOST_PLACES_LOGGED {
        return;
    }
    let mut i = (at ^ at >> 9) % PLACES_SEEN.len();
    let mut new = false;
    for _ in 0..PLACES_SEEN.len() {
        match PLACES_SEEN[i].compare_exchange(0, at, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => {
                new = true;
                break;
            }
            Err(there) if there == at => return,
            Err(_) => i = (i + 1) % PLACES_SEEN.len(),
        }
    }
    // (not new: the set is full, which the cap on lines keeps from happening)
    if new && PLACES_LOGGED.fetch_add(1, Ordering::Relaxed) < MOST_PLACES_LOGGED {
        let bytes: Vec<String> = code.iter().map(|b| format!("{b:02x}")).collect();
        tracing::info!("console instruction not in the table: {} at title+{:#x} bytes {}", kind_name(what), at - base, bytes.join(" "));
    }
}

/// One line: what this CPU has of the console's instructions ([`Cpu`]), which decides what is
/// rewritten ([`replaces`]), and of user-mode waits ([`wait_form`]).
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
    } else if !switches().waits {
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
    /// Places rewritten, by kind: `insertq`, `extrq`, `monitorx`, `mwaitx`, `clzero` loop (the
    /// 6-byte wait kinds with their 3-byte ones).
    pub replaced: [usize; 5],
    /// Of the wait places rewritten, those given `umonitor` / a timed `umwait` (the rest got
    /// `pause` and a no-op).
    pub umwait: usize,
    /// Places whose bytes in the image (or whose kind) were not the table's: nothing written.
    pub mismatched: usize,
    /// Places that matched but were left as they are: their kind's switch is off
    /// (`DARNER_PATCH_WAITS=0`, `DARNER_PATCH_CLZERO=0`), or the rewrite does not fit (a field
    /// past bit 63, first two bytes across a cache line, or no block in reach).
    pub kept: usize,
    /// Places that matched and were left as they are because this CPU runs them ([`replaces`]).
    pub native: usize,
}

/// Rewrites the console-only instructions at the `places` of the title's image (`base`, `size`
/// bytes), unless `DARNER_PATCH_AT_LOAD=0` ([`patches_at_load`]): each one whose bytes there
/// are the table's gets the code its first fault would get ([`rewrite`], listed in
/// [`Patches`] the same way), and nothing is written at one whose bytes differ, nor at one this
/// CPU runs ([`replaces`]). The 6-byte wait places get `umonitor` / a timed `umwait` where the
/// CPU has WAITPKG ([`wait_form`], `DARNER_WAIT_INSN`), else the first fault's `pause` form.
/// Also gives this module the image, so that places still faulting are logged
/// ([`note_place`]), and logs [`cpu_line`]. Info lines say what was done and what the wait
/// pair got.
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
        tracing::info!(
            "console instructions at known places: none rewritten at load (DARNER_PATCH_AT_LOAD=0), {} in the table",
            places.len()
        );
        wait_line(cpu, form, None);
        return Replaced::default();
    }
    // SAFETY: as this function's contract.
    let done = unsafe { replace_places(places, base, size, cpu, form.0) };
    let [insertq, extrq, monitorx, mwaitx, loops] = done.replaced;
    tracing::info!(
        "console instructions rewritten at load: insertq {insertq}, extrq {extrq}, monitorx {monitorx}, mwaitx {mwaitx}, clzero loop {loops}; \
         not matching {}, matching but kept {}, left as they are, this CPU runs them: {} (of {} in the table)",
        done.mismatched,
        done.kept,
        done.native,
        places.len()
    );
    wait_line(cpu, form, Some(&done));
    done
}

/// Whether `len` bytes at `at` are committed and readable.
fn readable(at: usize, len: usize) -> bool {
    len > 0 && committed(at) && committed(at + len - 1)
}

/// [`replace_known`]'s work, without its switch, image and lines, for `cpu` and the wait pair
/// in `waits`.
///
/// # Safety
/// As [`replace_known`]; `waits` is [`WaitForm::Pause`] unless the CPU has WAITPKG.
unsafe fn replace_places(places: &[ConsolePlace], base: usize, size: usize, cpu: Cpu, waits: WaitForm) -> Replaced {
    let mut done = Replaced::default();
    let on = switches();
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
        // rewrite is the first fault's (the `umwait` form: what the wait does).
        let mut umwait = false;
        let replaced = match place.kind {
            ConsoleKind::Insertq | ConsoleKind::Extrq => rewrite(at, what, len),
            ConsoleKind::Monitorx | ConsoleKind::Mwaitx => len == 3 && on.waits && rewrite(at, what, 3),
            ConsoleKind::MonitorxMov | ConsoleKind::MwaitxMov if on.waits => {
                // The `umwait` stub takes the timeout from EBX: only after the title's
                // `mov ecx, 2; xor eax, eax` (timer on).
                // SAFETY: the 7 bytes before the place, inside the image, found readable first.
                let timed = what == ConsoleOnly::Monitorx
                    || (place.rva >= 7
                        && readable(at - 7, 7)
                        && unsafe { std::slice::from_raw_parts((at - 7) as *const u8, 7) } == TIMED_MWAITX);
                if waits == WaitForm::Umwait && !timed {
                    tracing::warn!("mwaitx at image+{:#x}: not after `mov ecx, 2; xor eax, eax`, given pause and a no-op", place.rva);
                }
                umwait = waits == WaitForm::Umwait
                    && timed
                    && replace(at, 6, None, |to| match what {
                        ConsoleOnly::Monitorx => umonitor_stub(at, to),
                        _ => umwait_stub(at, to),
                    });
                umwait || rewrite(at, what, 3)
            }
            ConsoleKind::MonitorxMov | ConsoleKind::MwaitxMov => false,
            ConsoleKind::ClzeroLoop => len == 12 && on.clzero && rewrite(at, what, len),
        };
        done.umwait += usize::from(umwait);
        if replaced {
            done.replaced[slot(place.kind)] += 1;
        } else {
            done.kept += 1;
        }
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> CONTEXT {
        // SAFETY: a plain-data struct, all zeroes valid.
        unsafe { std::mem::zeroed() }
    }

    /// Whether the first fault rewrites `kind` on the CPU the tests run on ([`replaces`]).
    fn here(kind: ConsoleKind) -> bool {
        replaces(kind, Cpu::this())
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
        if !here(ConsoleKind::Mwaitx) {
            return; // this CPU runs it: never rewritten at a fault
        }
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
        if !here(ConsoleKind::Monitorx) {
            return; // this CPU runs it: never rewritten at a fault
        }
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

    /// Forgets what was rewritten at `offsets` from `page`.
    fn forget(page: usize, offsets: &[usize]) {
        patched().sites.retain(|s| !offsets.iter().any(|&o| s.0 == page + o));
    }

    /// The places of a table rewritten before anything runs them ([`replace_places`]): an
    /// `insertq` (without and with REX, as the title's) and `monitorx; mwaitx; ret` run without
    /// a fault, the `insertq` giving what the emulation of the same bytes gives, and each
    /// place is listed as the first fault would leave it. A place whose bytes or kind differ
    /// from the table's is left as it is.
    #[test]
    fn known_places_are_replaced_before_they_run() {
        use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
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
        let waits = switches().waits;
        let (a, b) = ([0x0123_4567_89ab_cdefu64, 0x1111_2222_3333_4444], [0xfedc_ba98_7654_3210u64, 0x5555_6666_7777_8888]);
        // (instruction, destination, source): the forms of two of the title's places.
        let cases: [(&'static [u8], u8, u8); 2] =
            [(&[0xf2, 0x0f, 0x78, 0xc1, 0x10, 0x10], 0, 1), (&[0xf2, 0x44, 0x0f, 0x78, 0xcf, 0x08, 0x00], 9, 7)];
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
                let mut ctx = context();
                ctx.Rip = elsewhere as u64;
                {
                    let x = xmm(&mut ctx);
                    (x[dst as usize].Low, x[dst as usize].High) = (a[0], a[1] as i64);
                    (x[src as usize].Low, x[src as usize].High) = (b[0], b[1] as i64);
                }
                assert_eq!(emulate(&mut ctx), CONTINUE);
                let x = xmm(&mut ctx);
                let want = [[x[dst as usize].Low, x[dst as usize].High as u64], [x[src as usize].Low, x[src as usize].High as u64]];
                // (the high half of the destination kept, as the emulation and the rewrite do)
                assert_eq!(want, [[insertq(a[0], b[0], insn[insn.len() - 2], insn[insn.len() - 1]), a[1]], b]);

                let table = [
                    ConsolePlace { rva: 32, kind: ConsoleKind::Insertq, bytes: insn },
                    ConsolePlace { rva: 64, kind: ConsoleKind::Monitorx, bytes: &[0x0f, 0x01, 0xfa] },
                    ConsolePlace { rva: 67, kind: ConsoleKind::Mwaitx, bytes: &[0x0f, 0x01, 0xfb] },
                ];
                // (a CPU that lacks them all: what an Intel CPU without WAITPKG gets)
                let done = replace_places(&table, page, 4096, Cpu::default(), WaitForm::Pause);
                let n = usize::from(waits);
                assert_eq!(done, Replaced { replaced: [1, 0, n, n, 0], kept: 2 - 2 * n, ..Replaced::default() });
                assert_eq!(*((page + 32) as *const u8), 0xe9, "a jump");
                if waits {
                    assert_eq!(std::slice::from_raw_parts((page + 64) as *const u8, 6), [0xf3, 0x90, 0x90, 0xf3, 0x90, 0x90]);
                }
                assert!(patched().has(page + 32), "the first fault's record");
                assert_eq!(patched().has(page + 64), waits);
                if waits {
                    // No fault: nothing here handles one, and the test would end.
                    let (mut x, mut y, mut saved) = (a, b, [[0u64; 2]; 2]);
                    let run: extern "system" fn(*mut [u64; 2], *mut [u64; 2], *mut [[u64; 2]; 2]) = std::mem::transmute(page);
                    run(&mut x, &mut y, &mut saved);
                    assert_eq!([x, y], want, "{insn:02x?}");
                }
                // (and the emulation's, under DARNER_PATCH_SSE4A=1)
                forget(page, &[32, 64, 67, 0x800]);
                VirtualFree(page as *mut _, 0, MEM_RELEASE);
            }
        }

        // Bytes that are not the table's, a kind that is not the bytes', a place past the
        // image: nothing written, nothing listed.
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
                let p = patched();
                [16, 22].map(|at| p.sites.iter().find(|s| s.0 == page + at).map(|s| s.1.clone()))
            };
            let before = records();
            let done = replace_places(&table, page, 4096, Cpu::default(), WaitForm::Pause);
            assert_eq!(done, Replaced { mismatched: 3, ..Replaced::default() });
            assert_eq!(std::slice::from_raw_parts((page + 16) as *const u8, code.len()), code);
            assert_eq!(records(), before);
            VirtualFree(page as *mut _, 0, MEM_RELEASE);
        }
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
    /// Its waits were rewritten to forms this CPU runs.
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
        forget(page, &WAIT_TABLE.map(|p| p.rva));
        // SAFETY: the test's own page.
        unsafe { VirtualFree(page as *mut _, 0, MEM_RELEASE) };
    }

    /// The gate over made-up CPUs: an AMD one with SSE4a, CLZERO and MONITORX gets nothing
    /// rewritten (and not one byte written), an Intel one everything, the wait pair as `umwait`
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

        let page = wait_page(2);
        let insertq: &'static [u8] = &[0xf2, 0x0f, 0x78, 0xc1, 0x10, 0x10];
        let lp: &'static [u8] = &[0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x72, 0xf4];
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
        if !Cpu::this().waitpkg || !switches().waits {
            eprintln!("this CPU lacks WAITPKG (or DARNER_PATCH_WAITS=0): the umwait form is not tested");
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
        // SAFETY: rewritten to forms this CPU runs.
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
    /// `pause` and a no-op in place of each wait, the `mov` after each untouched.
    #[test]
    fn the_wait_pair_keeps_its_pause_form_without_waitpkg() {
        if !switches().waits {
            return;
        }
        let page = wait_page(2);
        // SAFETY: the test's own page, which nothing runs yet.
        let done = unsafe { replace_places(&WAIT_TABLE, page, 4096, Cpu::default(), WaitForm::Pause) };
        assert_eq!(done, Replaced { replaced: [0, 0, 1, 1, 0], ..Replaced::default() });
        // SAFETY: inside the page.
        unsafe {
            assert_eq!(std::slice::from_raw_parts((page + 32) as *const u8, 6), [0xf3, 0x90, 0x90, 0x48, 0x8b, 0x17]);
            assert_eq!(std::slice::from_raw_parts((page + 64) as *const u8, 6), [0xf3, 0x90, 0x90, 0x48, 0x8b, 0x17]);
        }
        // SAFETY: rewritten to forms every CPU runs.
        let ([rax, rcx, rdx, rbx, flags], _) = unsafe { run_wait(page, 10_000) };
        assert_eq!([rax, rcx, rdx, rbx], [0, 2, 0x1234_5678_9abc_def0, 10_000]);
        assert_eq!(flags & 0x41, 0x40);
        forget_wait_page(page);
    }
}
