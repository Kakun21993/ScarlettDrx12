//! Detours: our code in place of a title function, which stays callable.
//!
//! Ported from CNF-Larp (recklessfish, GPL-3.0-or-later),
//! `crates/larp-loader/src/detour.rs`; adapted: it uses Darner's `tls::near`
//! for its pages and the tests are new.
//!
//! ```text
//! function:  jmp relay              ; E9 rel32, over its first instructions
//! relay:     jmp [rip+0]; <hook>    ; FF 25 00000000, imm64
//! original:  <the instructions the jump displaced>
//!            jmp [rip+0]; <function + their length>
//! ```
//!
//! The relay and the copy lie in a page of ours within reach of a 32-bit
//! jump of the function (as the TLS thunks do, `crate::tls`); the hook may
//! lie anywhere. Calling `original` runs the function as it was: no
//! register is touched on either way, and from the end of the displaced
//! instructions on the function's frame and unwind data are its own (a
//! stack walk from inside it passes through the hook's frame to the
//! title's caller). The copy itself has no unwind data: a walk of a thread
//! caught in those few instructions reads it as a leaf.
//!
//! shortcut: there is no instruction decoder here. The caller names the
//! displaced bytes (whole instructions, five bytes or more, from the
//! disassembly of the one build the hook is for), and they are compared
//! with the image before anything is written, so another build is refused
//! and not broken. A moved instruction needs one thing changed, a
//! RIP-relative displacement, and the caller says where those lie.
//! Relative branches and calls cannot be displaced, nor can instructions
//! another branch of the function jumps to.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, VirtualProtect};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// `jmp [rip+0]`, followed by the address.
const JUMP: [u8; 6] = [0xFF, 0x25, 0, 0, 0, 0];
const JUMP_LEN: usize = JUMP.len() + 8;
/// The most bytes a detour displaces: a five-byte jump can end inside an
/// instruction of up to fifteen.
const MAX_DISPLACED: usize = 19;
/// One detour's room in a page: the relay, the copy and the jump back.
const SLOT: usize = (JUMP_LEN + MAX_DISPLACED + JUMP_LEN).next_multiple_of(16);
const PAGE: usize = 0x1000;
/// How far from a function a page of an earlier detour may lie to serve it
/// too. A new page lies within 1 GiB (`crate::tls::near`), and a 32-bit
/// displacement reaches 2 GiB: the rest is for what the displaced
/// instructions address, elsewhere in the function's image.
const REACH: usize = 0x6000_0000;

/// Our pages and how much of each is used.
static PAGES: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

#[derive(Debug, thiserror::Error)]
pub enum DetourError {
    #[error("a detour displaces 5 to {MAX_DISPLACED} bytes and a patch as many as it replaces, not {0}")]
    Length(usize),
    #[error("a displacement at {0} is not inside the displaced bytes")]
    Displacement(usize),
    #[error("the code at {0:#x} is not the code the hook was written for")]
    OtherCode(usize),
    #[error("no free page near {0:#x}")]
    NoRoom(usize),
    #[error("{0:#x} is out of reach of a 32-bit displacement")]
    Reach(usize),
    #[error("the code at {0:#x} cannot be made writable")]
    Protect(usize),
}

/// Puts `hook` in place of the function at `target`, whose first bytes are
/// `displaced`, and stores in `original` what to call for the function as
/// it was (same signature), before the first call can reach the hook.
/// `rip_relative` holds the offsets in `displaced` of the 32-bit
/// displacements of RIP-relative operands. On an error the function is as
/// it was.
///
/// # Safety
/// `target` is the start of a function in mapped code whose first
/// `displaced.len()` bytes are whole instructions that no branch targets and
/// that hold no relative branch; `hook` has the function's signature and
/// lives as long as the process; no thread is executing those bytes (the
/// write over them is not atomic: detours go in before the title runs).
pub unsafe fn detour(
    target: usize,
    displaced: &[u8],
    rip_relative: &[usize],
    hook: usize,
    original: &AtomicUsize,
) -> Result<(), DetourError> {
    let len = displaced.len();
    if !(5..=MAX_DISPLACED).contains(&len) {
        return Err(DetourError::Length(len));
    }
    if let Some(&at) = rip_relative.iter().find(|&&at| at + 4 > len) {
        return Err(DetourError::Displacement(at));
    }
    // SAFETY: mapped code, by contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, len) } != displaced {
        return Err(DetourError::OtherCode(target));
    }
    let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
    let serves = |&(page, used): &(usize, usize)| page.abs_diff(target) <= REACH && used + SLOT <= PAGE;
    let index = match pages.iter().position(serves) {
        Some(index) => index,
        None => {
            let page = crate::tls::near(target, 0).map_err(|_| DetourError::NoRoom(target))?;
            pages.push((page as usize, 0));
            pages.len() - 1
        }
    };
    let (page, used) = pages[index];
    let relay = page + used;
    let copy = relay + JUMP_LEN;

    let mut code = Vec::with_capacity(SLOT);
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&(hook as u64).to_le_bytes());
    code.extend_from_slice(displaced);
    for &at in rip_relative {
        // The operand is where it was; the instruction is not.
        let field = JUMP_LEN + at;
        let old = i32::from_le_bytes(code[field..field + 4].try_into().expect("four bytes"));
        let aimed = (target + at + 4).wrapping_add_signed(old as isize);
        let new = i32::try_from(aimed as i64 - (copy + at + 4) as i64)
            .map_err(|_| DetourError::Reach(aimed))?;
        code[field..field + 4].copy_from_slice(&new.to_le_bytes());
    }
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&((target + len) as u64).to_le_bytes());
    let jump = i32::try_from(relay as i64 - (target + 5) as i64)
        .map_err(|_| DetourError::Reach(relay))?;

    // SAFETY: our page, executable whenever a detour in it can run (other
    // slots of it may be running now); then the function's first bytes, by
    // contract, made writable for the jump and given their protection back.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(page));
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), relay as *mut u8, code.len());
        VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut old);
        FlushInstructionCache(GetCurrentProcess(), relay as *const _, code.len());
        pages[index].1 = used + SLOT;
        original.store(copy, Ordering::Release);

        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(target));
        }
        let entry = std::slice::from_raw_parts_mut(target as *mut u8, len);
        // The jump, and traps over what is left of the last instruction.
        entry[0] = 0xE9;
        entry[1..5].copy_from_slice(&jump.to_le_bytes());
        entry[5..].fill(0xCC);
        VirtualProtect(target as *const _, len, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    tracing::trace!(
        target = format_args!("{target:#x}"),
        relay = format_args!("{relay:#x}"),
        hook = format_args!("{hook:#x}"),
        "detour: placed"
    );
    Ok(())
}

/// The 32-bit displacement that takes a five-byte jump or call at `target`
/// to `hook`: to the hook itself where it is in reach, else to a relay
/// (`jmp [rip+0]; <hook>`) in a page of ours near `target`.
fn reach(target: usize, hook: usize) -> Result<i32, DetourError> {
    let aim = |to: usize| i32::try_from(to as i64 - (target + 5) as i64).ok();
    if let Some(jump) = aim(hook) {
        return Ok(jump);
    }
    let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
    let serves = |&(page, used): &(usize, usize)| page.abs_diff(target) <= REACH && used + SLOT <= PAGE;
    let index = match pages.iter().position(serves) {
        Some(index) => index,
        None => {
            let page = crate::tls::near(target, 0).map_err(|_| DetourError::NoRoom(target))?;
            pages.push((page as usize, 0));
            pages.len() - 1
        }
    };
    let (page, used) = pages[index];
    let relay = page + used;
    let jump = aim(relay).ok_or(DetourError::Reach(relay))?;
    let mut code = Vec::with_capacity(JUMP_LEN);
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&(hook as u64).to_le_bytes());
    // SAFETY: our page, executable whenever a detour in it can run.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(page));
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), relay as *mut u8, code.len());
        VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut old);
        FlushInstructionCache(GetCurrentProcess(), relay as *const _, code.len());
    }
    pages[index].1 = used + SLOT;
    Ok(jump)
}

/// Puts `hook` in place of the function at `target` for good: the
/// function's entry jumps to the hook (directly, or through a relay in a
/// page of ours when the hook is out of a 32-bit jump's reach) and nothing
/// that can run the function as it was is kept. `entry` names the
/// function's first bytes, compared with the image before anything is
/// written, so another build is refused and not broken. On an error the
/// function is as it was.
///
/// The bytes the jump covers are never run again, so unlike [`detour`]'s
/// they may hold a relative call or branch, or a RIP-relative operand. What
/// is still required: `entry` is whole instructions of five bytes or more
/// (the jump's five, with traps over the rest of the last), no thread is
/// inside them while they are written, and the function is at least as long
/// as the jump.
///
/// # Safety
/// `target` is the start of a function in mapped code, at least five bytes
/// long, whose first bytes are `entry`; `hook` has the function's signature
/// and does all the function did that its callers rely on, and lives as long
/// as the process; no thread is executing those bytes (replacements go in
/// before the title runs).
pub unsafe fn replace(target: usize, entry: &[u8], hook: usize) -> Result<(), DetourError> {
    let len = entry.len();
    if !(5..=MAX_DISPLACED).contains(&len) {
        return Err(DetourError::Length(len));
    }
    // SAFETY: mapped code, by contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, len) } != entry {
        return Err(DetourError::OtherCode(target));
    }
    let jump = reach(target, hook)?;
    // SAFETY: the function's first bytes, by contract, made writable for the
    // jump and given their protection back.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(target));
        }
        let bytes = std::slice::from_raw_parts_mut(target as *mut u8, len);
        bytes[0] = 0xE9;
        bytes[1..5].copy_from_slice(&jump.to_le_bytes());
        bytes[5..].fill(0xCC);
        VirtualProtect(target as *const _, len, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    tracing::trace!(
        target = format_args!("{target:#x}"),
        hook = format_args!("{hook:#x}"),
        "replacement: placed"
    );
    Ok(())
}

/// Makes the call at `target` (the five bytes `old`: `E8` and a 32-bit
/// displacement) call `hook` in place of the function it named; the
/// arguments and the return are the instruction's own, so `hook` has the
/// signature of the function it stands in for at this one site. On an error
/// the code is as it was.
///
/// # Safety
/// `target` is a direct call in mapped code whose bytes are `old`; `hook`
/// may be called there and lives as long as the process; no thread is
/// executing those bytes (they go in before the title runs).
pub unsafe fn call_site(target: usize, old: &[u8; 5], hook: usize) -> Result<(), DetourError> {
    if old[0] != 0xE8 {
        return Err(DetourError::OtherCode(target));
    }
    // SAFETY: mapped code, by contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, 5) } != old {
        return Err(DetourError::OtherCode(target));
    }
    let to = reach(target, hook)?;
    let mut new = [0xE8u8; 5];
    new[1..].copy_from_slice(&to.to_le_bytes());
    // SAFETY: as this function's contract.
    unsafe { patch(target, old, &new) }
}

/// `len` zeroed, writable bytes of ours that a 32-bit displacement in code
/// near `target` reaches, for a table of the title's moved out of its
/// image ([`patch`] then aims the instructions that address it). Never
/// freed.
pub fn near_data(target: usize, len: usize) -> Result<usize, DetourError> {
    crate::tls::near_block(target, 0, len).map(|p| p as usize).map_err(|_| DetourError::NoRoom(target))
}

/// Writes `new` over the bytes `old` of title code at `target` (whole
/// instructions of the same length). On an error the code is as it was.
///
/// # Safety
/// `target` is mapped code whose bytes `old` are whole instructions, and
/// `new` is code that may stand there; no thread is executing those bytes
/// (patches go in before the title runs).
pub unsafe fn patch(target: usize, old: &[u8], new: &[u8]) -> Result<(), DetourError> {
    let len = old.len();
    if len == 0 || new.len() != len {
        return Err(DetourError::Length(new.len()));
    }
    // SAFETY: mapped code, by contract; made writable for the write and
    // given its protection back.
    unsafe {
        if std::slice::from_raw_parts(target as *const u8, len) != old {
            return Err(DetourError::OtherCode(target));
        }
        let mut before = 0u32;
        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut before) == 0 {
            return Err(DetourError::Protect(target));
        }
        std::ptr::copy_nonoverlapping(new.as_ptr(), target as *mut u8, len);
        VirtualProtect(target as *const _, len, before, &mut before);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    Ok(())
}

/// Puts `stub` (position-independent code that ends in `ret` and leaves
/// every register the title's code at `target` still needs) in a page of
/// ours near `target` and writes a call to it over the instructions `old`
/// there (whole instructions, five bytes or more; what is left of them
/// becomes no-ops). The stub does what `old` did, and more. On an error the
/// code is as it was.
///
/// # Safety
/// `target` is mapped code whose bytes `old` are whole instructions that no
/// branch enters but at their first; `stub` may run in their place; no
/// thread is executing those bytes (stubs go in before the title runs).
pub unsafe fn call_stub(target: usize, old: &[u8], stub: &[u8]) -> Result<(), DetourError> {
    if !(5..=MAX_DISPLACED).contains(&old.len()) {
        return Err(DetourError::Length(old.len()));
    }
    if stub.len() > SLOT {
        return Err(DetourError::Length(stub.len()));
    }
    let at = {
        let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
        let serves = |&(page, used): &(usize, usize)| page.abs_diff(target) <= REACH && used + SLOT <= PAGE;
        let index = match pages.iter().position(serves) {
            Some(index) => index,
            None => {
                let page = crate::tls::near(target, 0).map_err(|_| DetourError::NoRoom(target))?;
                pages.push((page as usize, 0));
                pages.len() - 1
            }
        };
        let (page, used) = pages[index];
        // SAFETY: our page, executable whenever code in it can run.
        unsafe {
            let mut was = 0u32;
            if VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READWRITE, &mut was) == 0 {
                return Err(DetourError::Protect(page));
            }
            std::ptr::copy_nonoverlapping(stub.as_ptr(), (page + used) as *mut u8, stub.len());
            VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut was);
            FlushInstructionCache(GetCurrentProcess(), (page + used) as *const _, stub.len());
        }
        pages[index].1 = used + SLOT;
        page + used
    };
    let to = i32::try_from(at as i64 - (target + 5) as i64).map_err(|_| DetourError::Reach(at))?;
    let mut new = vec![0x90u8; old.len()];
    new[0] = 0xE8;
    new[1..5].copy_from_slice(&to.to_le_bytes());
    // SAFETY: as this function's contract.
    unsafe { patch(target, old, &new) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Machine code of ours near `near_to`, executable: `bytes` at its start
    /// (more of the page to be filled in with `at`, before it is made
    /// executable).
    fn code_page(near_to: usize, parts: &[(usize, &[u8])]) -> usize {
        let page = crate::tls::near(near_to, 0).unwrap();
        for &(at, bytes) in parts {
            // SAFETY: our fresh page of 4096 bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), page.add(at), bytes.len()) };
        }
        let mut old = 0;
        // SAFETY: our page.
        unsafe { VirtualProtect(page as _, 4096, PAGE_EXECUTE_READ, &mut old) };
        page as usize
    }

    fn bytes_at(at: usize, len: usize) -> Vec<u8> {
        // SAFETY: only used on code pages of ours.
        unsafe { std::slice::from_raw_parts(at as *const u8, len) }.to_vec()
    }

    // mov eax, ecx; add eax, edx; nop; ret: `a + b` in five whole
    // instructions' bytes and a return.
    const ADD: [u8; 6] = [0x89, 0xC8, 0x01, 0xD0, 0x90, 0xC3];

    static ADD_ORIGINAL: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn times_ten(a: u32, b: u32) -> u32 {
        // SAFETY: `detour` stored the relay's copy of the function in it.
        let original: extern "system" fn(u32, u32) -> u32 =
            unsafe { std::mem::transmute(ADD_ORIGINAL.load(Ordering::Acquire)) };
        original(a, b) * 10
    }

    #[test]
    fn a_detoured_function_reaches_the_hook_and_the_original_stays_callable() {
        let entry = code_page(times_ten as *const () as usize, &[(0, &ADD)]);
        let f: extern "system" fn(u32, u32) -> u32 = unsafe { std::mem::transmute(entry) };
        assert_eq!(f(3, 4), 7);
        // SAFETY: our page, no thread runs it, the hook has the signature.
        unsafe { detour(entry, &ADD[..5], &[], times_ten as *const () as usize, &ADD_ORIGINAL) }.unwrap();
        assert_ne!(ADD_ORIGINAL.load(Ordering::Acquire), 0);
        assert_eq!(f(3, 4), 70);
        assert_eq!(f(100, 5), 1050);
        // The jump, and the traps where the fifth byte's instruction was.
        assert_eq!(bytes_at(entry, 1), [0xE9]);
        assert_eq!(bytes_at(entry + 5, 1), [0xC3]);
    }

    static OTHER_ORIGINAL: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn another_entry_signature_is_refused_and_the_function_is_left_alone() {
        let entry = code_page(times_ten as *const () as usize, &[(0, &ADD)]);
        let hook = times_ten as *const () as usize;
        let mut wrong = ADD[..5].to_vec();
        wrong[0] = 0x8B;
        // SAFETY: as above; every call is refused before it writes.
        unsafe {
            assert!(matches!(detour(entry, &wrong, &[], hook, &OTHER_ORIGINAL), Err(DetourError::OtherCode(_))));
            assert!(matches!(replace(entry, &wrong, hook), Err(DetourError::OtherCode(_))));
            assert!(matches!(patch(entry, &wrong, &[0x90; 5]), Err(DetourError::OtherCode(_))));
            // Too short for a jump, too long to displace, a displacement
            // that is not inside the bytes.
            assert!(matches!(detour(entry, &ADD[..4], &[], hook, &OTHER_ORIGINAL), Err(DetourError::Length(4))));
            assert!(matches!(detour(entry, &[0x90; 20], &[], hook, &OTHER_ORIGINAL), Err(DetourError::Length(20))));
            assert!(matches!(detour(entry, &ADD[..5], &[3], hook, &OTHER_ORIGINAL), Err(DetourError::Displacement(3))));
        }
        assert_eq!(OTHER_ORIGINAL.load(Ordering::Acquire), 0);
        assert_eq!(bytes_at(entry, 6), ADD);
        let f: extern "system" fn(u32, u32) -> u32 = unsafe { std::mem::transmute(entry) };
        assert_eq!(f(1, 2), 3);
    }

    static RIP_ORIGINAL: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn plus_one() -> u32 {
        // SAFETY: `detour` stored the relay's copy of the function in it.
        let original: extern "system" fn() -> u32 =
            unsafe { std::mem::transmute(RIP_ORIGINAL.load(Ordering::Acquire)) };
        original() + 1
    }

    #[test]
    fn a_rip_relative_operand_still_finds_its_data_in_the_copy() {
        // mov eax, [rip + disp32] (the operand 0x100 on); ret.
        let data_at = 0x100usize;
        let at = crate::tls::near(plus_one as *const () as usize, 0).unwrap() as usize;
        let disp = (at + data_at - (at + 6)) as i32;
        let mut code = vec![0x8B, 0x05];
        code.extend(disp.to_le_bytes());
        code.push(0xC3);
        // The page is made by `code_page`; the data goes into the same one.
        // SAFETY: `at` is a page of ours, not yet executable.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, code.len());
            std::ptr::copy_nonoverlapping(0x1234_5678u32.to_le_bytes().as_ptr(), (at + data_at) as *mut u8, 4);
        }
        let mut old = 0;
        // SAFETY: our page.
        unsafe { VirtualProtect(at as _, 4096, PAGE_EXECUTE_READ, &mut old) };
        let f: extern "system" fn() -> u32 = unsafe { std::mem::transmute(at) };
        assert_eq!(f(), 0x1234_5678);
        // The displacement is the third and fourth byte on: offset 2.
        // SAFETY: our page, not running, the hook has the signature.
        unsafe { detour(at, &code[..6], &[2], plus_one as *const () as usize, &RIP_ORIGINAL) }.unwrap();
        assert_eq!(f(), 0x1234_5679);
        // The copy lies elsewhere, and its displacement says where the data is.
        let copy = RIP_ORIGINAL.load(Ordering::Acquire);
        assert_ne!(copy, at);
        let field = i32::from_le_bytes(bytes_at(copy + 2, 4).try_into().unwrap());
        assert_eq!((copy + 6).wrapping_add_signed(field as isize), at + data_at);
    }

    #[test]
    fn a_call_site_is_aimed_at_the_hook_and_a_far_hook_goes_through_a_relay() {
        // sub rsp, 28h; call one; add rsp, 28h; ret | one: mov eax, 1; ret |
        // two: mov eax, 2; ret.
        let one = 0x40usize;
        let two = 0x50usize;
        let at = crate::tls::near(call_site as *const () as usize, 0).unwrap() as usize;
        let rel = |to: usize| ((at + to) as i64 - (at + 9) as i64) as i32;
        let mut code = vec![0x48, 0x83, 0xEC, 0x28, 0xE8];
        code.extend(rel(one).to_le_bytes());
        code.extend([0x48, 0x83, 0xC4, 0x28, 0xC3]);
        let ret = |n: u8| [0xB8, n, 0, 0, 0, 0xC3];
        // SAFETY: `at` is a page of ours, not yet executable.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, code.len());
            std::ptr::copy_nonoverlapping(ret(1).as_ptr(), (at + one) as *mut u8, 6);
            std::ptr::copy_nonoverlapping(ret(2).as_ptr(), (at + two) as *mut u8, 6);
        }
        let mut old = 0;
        // SAFETY: our page.
        unsafe { VirtualProtect(at as _, 4096, PAGE_EXECUTE_READ, &mut old) };
        let f: extern "system" fn() -> u32 = unsafe { std::mem::transmute(at) };
        assert_eq!(f(), 1);
        let site = at + 4;
        let was: [u8; 5] = bytes_at(site, 5).try_into().unwrap();
        // Not a call: refused. A call elsewhere: refused.
        // SAFETY: our page, not running.
        unsafe {
            assert!(matches!(call_site(site, &[0xE9, was[1], was[2], was[3], was[4]], at + two), Err(DetourError::OtherCode(_))));
            let mut elsewhere = was;
            elsewhere[1] ^= 1;
            assert!(matches!(call_site(site, &elsewhere, at + two), Err(DetourError::OtherCode(_))));
            call_site(site, &was, at + two).unwrap();
        }
        assert_eq!(f(), 2);
        // A hook out of reach: the call goes to a relay that jumps there.
        let far = 0x7FF0_0000_0000usize;
        // SAFETY: as above; the new call is not run.
        unsafe { call_site(site, &bytes_at(site, 5).try_into().unwrap(), far) }.unwrap();
        let new = bytes_at(site, 5);
        let relay = (site + 5).wrapping_add_signed(i32::from_le_bytes(new[1..].try_into().unwrap()) as isize);
        assert_eq!(bytes_at(relay, 6), JUMP);
        assert_eq!(bytes_at(relay + 6, 8), (far as u64).to_le_bytes());
    }

    #[test]
    fn a_replaced_function_jumps_to_the_hook() {
        let entry = code_page(times_ten as *const () as usize, &[(0, &ADD)]);
        let f: extern "system" fn(u32, u32) -> u32 = unsafe { std::mem::transmute(entry) };
        extern "system" fn minus(a: u32, b: u32) -> u32 {
            a - b
        }
        // SAFETY: our page, not running; the hook has the signature.
        unsafe { replace(entry, &ADD[..5], minus as *const () as usize) }.unwrap();
        assert_eq!(f(9, 4), 5);
    }

    #[test]
    fn a_call_stub_runs_in_place_of_the_bytes_it_covers() {
        // mov eax, 7; nop; nop; nop; ret: five bytes to cover.
        let body = [0xB8, 7, 0, 0, 0, 0x90, 0xC3];
        let entry = code_page(times_ten as *const () as usize, &[(0, &body)]);
        let f: extern "system" fn() -> u32 = unsafe { std::mem::transmute(entry) };
        assert_eq!(f(), 7);
        // `ret` after setting eax to 8: the call returns to the nop.
        // SAFETY: our page, not running; the stub keeps what the code needs.
        unsafe { call_stub(entry, &body[..5], &[0xB8, 8, 0, 0, 0, 0xC3]) }.unwrap();
        assert_eq!(f(), 8);
    }
}
