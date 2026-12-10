//! Shared plumbing for every Darner crate and tool.
//!
//! * [`config`]: where the user's files live (never inside the repository).
//! * [`policy`]: the runtime half of rule #1, refusing to write
//!   game-derived data into the source tree.
//! * [`logging`]: one tracing setup for all binaries.
//! * [`pad`]: the keys of the keyboard's stand-in gamepad.

#![warn(clippy::undocumented_unsafe_blocks)]

pub mod config;
pub mod folders;
pub mod i18n;
pub mod logging;
pub mod pad;
pub mod policy;
pub mod renamed;
pub mod window_hook;

pub use config::Config;
pub use policy::{PolicyError, ensure_outside_repo};

/// Native ultrawide output selected and verified by the runner before GPU startup.
pub static NATIVE_OUTPUT: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();

/// Zero-dependency deterministic 64-bit FxHash-style hasher for internal lookup
/// tables keyed by GPU addresses, handles, hashes, and integer tuples.
pub struct FastHasher(u64);

impl Default for FastHasher {
    #[inline]
    fn default() -> Self {
        Self(0x517c_c1b7_2722_0a95)
    }
}

impl std::hash::Hasher for FastHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.write_u64(u64::from(i));
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.write_u64(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.write_u64(u64::from(i));
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }

    #[inline]
    fn write_i32(&mut self, i: i32) {
        self.write_u64(u64::from(i as u32));
    }

    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.write_u64(i as u64);
    }

    #[inline]
    fn write_isize(&mut self, i: isize) {
        self.write_u64(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

pub type FastHashMap<K, V> =
    std::collections::HashMap<K, V, std::hash::BuildHasherDefault<FastHasher>>;

pub type FastHashSet<T> =
    std::collections::HashSet<T, std::hash::BuildHasherDefault<FastHasher>>;

#[cfg(test)]
mod tests {
    use super::FastHashMap;

    #[test]
    fn fast_hash_map_inserts_and_looks_up_deterministically() {
        let mut map: FastHashMap<(u64, u32), usize> =
            FastHashMap::with_capacity_and_hasher(8, Default::default());
        map.insert((0x1_0000_0000, 7), 42);
        map.insert((0x2_0000_0000, 9), 99);
        assert_eq!(map.get(&(0x1_0000_0000, 7)), Some(&42));
        assert_eq!(map.get(&(0x2_0000_0000, 9)), Some(&99));
        assert_eq!(map.get(&(0x1_0000_0000, 8)), None);
    }
}
