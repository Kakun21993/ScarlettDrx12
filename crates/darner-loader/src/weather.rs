//! The weather fix "Classic" of ZiZc3's VI-Patch for the PS5 build
//! (github.com/ZiZc3/VI-Patch), ported from CNF-Larp (`apps/larp/src/weather.rs`,
//! which found it again in the Xbox build): `DARNER_WEATHER=classic`, off
//! without it (F1: SCREEN EFFECTS > WEATHER).
//!
//! The game's weather gets stuck (the same sunny weather day after day): the
//! active weather cycle never changes. The fix does not repair the cycle; the
//! weather stops following it and walks every weather type on the game clock
//! instead, so rain, storms and fog come back. Seasons and story chapters are
//! no longer followed.
//!
//! What the title does (game_scarlett_master.exe 1.0.2.1, image offsets). The
//! weather manager's globals: +0xab46528 the weather types (80 bytes each),
//! +0xab46530 their count (u16), +0xab46538 the cycle sets (24 bytes each, the
//! cycles at +8), +0xab46548 the state {set, cycle, entry}. A cycle (40 bytes)
//! has its entries at +8 (u32 type indices) and their count at +0x10 (u16).
//! - +0x15812e0 turns the game clock `t` into the state's entry, `t %
//!   entries`, and goes on to +0x15813a0, which blends the current entry's
//!   type with the previous one's (+0x2370f00).
//! - +0x5eab520, +0x2371ed0 and +0x2371f30 read the type of the state's entry.
//!
//! The fix, as VI-Patch's: with `n` the type count (at most 181, VI-Patch's
//! count), the entry becomes `t * 67 % n` and is the type itself; the previous
//! type is `(entry - 67) mod n`, the entry of `t - 1`. As in CNF-Larp, `n` is
//! read from the title rather than fixed. All six sites are compared before any
//! is written; another build of the title is left alone.

use crate::vi_patch::Patched;

/// A same-length rewrite of whole instructions: where (image offset), what is
/// there, what goes there (hex).
pub struct Site {
    pub at: usize,
    pub old: &'static str,
    pub new: &'static str,
}

impl Site {
    /// The bytes it rewrites.
    pub const fn len(&self) -> usize {
        self.old.len() / 2
    }
}

pub const SITES: [Site; 6] = [
    // mov rdx,[sets] ; lea rcx,[rcx+rcx*2] ; mov r8d,[rdi+4] ; mov rcx,[rdx+rcx*8+8] ;
    // lea rdx,[r8+r8*4] ; movzx ecx,word [rcx+rdx*8+10h]   (then: xor edx,edx ; div ecx)
    // -> mov r8d,[rdi+4] ; imul eax,eax,67 ; movzx ecx,word [types count] ;
    //    cmp ecx,181 ; jbe +5 ; mov ecx,181 ; nop
    Site {
        at: 0x158_1320,
        old: "488b1511525c09488d0c49448b4704488b4cca084b8d14800fb74cd110",
        new: "448b47046bc0430fb70d02525c0981f9b50000007605b9b50000006690",
    },
    // mov rax,[rax+rdx*8+8] ; mov eax,[rax+r8*4]  ->  mov eax,r8d ; nop
    Site { at: 0x158_13dd, old: "488b44d008428b0480", new: "4489c0660f1f440000" },
    // The previous entry's type, whole: (entry - 1) % entries, looked up in the cycle ->
    // mov eax,[rcx+8] ; movzx ecx,word [types count] ; cmp ecx,181 ; jbe +5 ; mov ecx,181 ;
    // imul edx,ecx,67 ; add eax,edx ; sub eax,67 ; xor edx,edx ; div ecx ; mov eax,edx ;
    // lea rax,[rax+rax*4] ; shl rax,4 ; add rax,[types] ; ret
    Site {
        at: 0x237_0f00,
        old: "8b11488b052f567d08448b4104488d14524f8d0480488b54d0088b41084e8b4cc208420fb74cc210ffc831d2f7f1418b0491488d048048c1e004480305e7557d08c3",
        new: "8b41080fb70d26567d0881f9b50000007605b9b50000006bd14301d083e84331d2f7f189d0488d048048c1e004480305f4557d08c3cccccccccccccccccccccccccc",
    },
    // mov r8d,[entry] ; mov rax,[rax+rdx*8+8] ; mov eax,[rax+r8*4]  ->  mov eax,[entry] ; nop
    Site {
        at: 0x5ea_b53a,
        old: "448b050fb0c904488b44d008428b0480",
        new: "8b0510b0c904662e0f1f840000000000",
    },
    // mov rax,[rax+rdx*8+8] ; mov eax,[rax+rcx*4]  ->  mov eax,ecx ; nop
    Site { at: 0x237_1eec, old: "488b44d0088b0488", new: "89c8660f1f440000" },
    // mov rax,[rax+rdx*8+8] ; mov ecx,[rax+rcx*4]  ->  mov ecx,ecx ; nop
    Site { at: 0x237_1f50, old: "488b44d0088b0c88", new: "89c9660f1f440000" },
];

fn bytes(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex")).collect()
}

/// Whether every site of `image` holds the bytes expected.
fn all_match(image: &[u8]) -> bool {
    SITES.iter().all(|s| s.at.checked_add(s.len()).and_then(|end| image.get(s.at..end)) == Some(&bytes(s.old)[..]))
}

/// `DARNER_WEATHER=classic`: whether the switch asks for the fix, and the
/// value when it names nothing known.
pub fn asked() -> Result<bool, String> {
    match std::env::var("DARNER_WEATHER").unwrap_or_default().trim().to_ascii_lowercase().as_str() {
        "" | "off" | "0" | "game" => Ok(false),
        "classic" => Ok(true),
        other => Err(other.to_owned()),
    }
}

/// The weather walks every weather type, on the image of `size` bytes at
/// `base`. All six sites or none: one that cannot be written puts back the
/// ones written before it.
///
/// # Safety
/// The image stays mapped and readable, and no thread runs its code or
/// changes its mappings until this returns.
#[cfg(windows)]
pub unsafe fn apply_classic(base: usize, size: usize) -> Patched {
    // SAFETY: the caller's mapped, readable image.
    let image = unsafe { std::slice::from_raw_parts(base as *const u8, size) };
    if !all_match(image) {
        return Patched::Differs;
    }
    for (i, site) in SITES.iter().enumerate() {
        // SAFETY: whole instructions of this image, compared above, replaced
        // by code of the same length that may stand there (the module's
        // notes); nothing runs them yet (the caller).
        if unsafe { crate::detour::patch(base + site.at, &bytes(site.old), &bytes(site.new)) }.is_err() {
            for done in &SITES[..i] {
                // SAFETY: as above, the title's own bytes back.
                let _ = unsafe { crate::detour::patch(base + done.at, &bytes(done.new), &bytes(done.old)) };
            }
            return Patched::Failed("Windows would not make it writable");
        }
    }
    Patched::Done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_rewrite_is_as_long_as_what_it_replaces() {
        for s in &SITES {
            assert_eq!(s.old.len(), s.new.len(), "title+{:#x}", s.at);
            assert_eq!(bytes(s.old).len(), s.len());
        }
    }

    #[test]
    fn the_rip_relative_operands_reach_the_weather_globals() {
        let rel = |site: usize, from: usize, next: usize| {
            let b = bytes(SITES[site].new);
            let d = i32::from_le_bytes(b[from..from + 4].try_into().unwrap());
            (SITES[site].at + next) as i64 + i64::from(d)
        };
        assert_eq!(rel(0, 10, 14), 0xab4_6530); // movzx ecx, word [count]
        assert_eq!(rel(2, 6, 10), 0xab4_6530);
        assert_eq!(rel(2, 0x30, 0x34), 0xab4_6528); // add rax, [types]
        assert_eq!(rel(3, 2, 6), 0xab4_6550); // mov eax, [entry]
    }

    #[test]
    fn the_previous_entry_is_the_last_tick_s() {
        for n in [5u32, 100, 181] {
            for t in 1..2000u32 {
                let entry = t * 67 % n;
                assert_eq!((entry + 67 * n - 67) % n, (t - 1) * 67 % n);
            }
        }
    }

    #[test]
    fn every_site_must_match() {
        let end = SITES.iter().map(|s| s.at + s.len()).max().unwrap();
        let mut image = vec![0xccu8; end];
        for s in &SITES {
            image[s.at..s.at + s.len()].copy_from_slice(&bytes(s.old));
        }
        assert!(all_match(&image));
        for s in &SITES {
            let mut other = image.clone();
            other[s.at] ^= 1;
            assert!(!all_match(&other), "title+{:#x}", s.at);
        }
        assert!(!all_match(&image[..end - 1]));
    }
}
