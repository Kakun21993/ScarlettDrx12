//! The classifiers' packed tile flags through their scalar `R32_UINT` view
//! (`DARNER_UINT_CLASSIFIERS`, on by default): `CS_ShadowTileClassify`
//! (`9991e29feaa26e3e`) and the two raster classifiers seen in use
//! (`67353810417f6c19`, `4e9b58cc637d9272`) load and store the flags through
//! a typed UAV the code loads from table user data 4, dword 480. Lowered as
//! every typed buffer access is, that view was taken as four float channels
//! (`bufferLoad.f32`/`bufferStore.f32`, `0x409`) over the host's view in the
//! title's own format, `R32_UINT`; with the rule its loads and stores are
//! unsigned (`bufferLoad.i32`/`bufferStore.i32`, `0x105`) and the bits pass
//! as they are. Only a descriptor loaded from that very dword: a neighbour in
//! the same used-resource range stays a float one.
//!
//! Ported from larp (larpcity), commits 1903165, b7a19c6 and eae4837 (their
//! `by_hash` lowering rule `uint_buffer`, here by the hash the log names a
//! program by: the first 16 hex digits of the container's BLAKE3); the test
//! from ca51378. On by default as there (the rule has no switch in larp);
//! `DARNER_UINT_CLASSIFIERS=0` translates the three programs as before.

use super::*;

/// The programs whose typed accesses through [`VIEW`] are unsigned.
const PROGRAMS: [&str; 3] = ["9991e29feaa26e3e", "67353810417f6c19", "4e9b58cc637d9272"];
/// Their scalar unsigned view: (table user data, table dword).
const VIEW: (u8, u32) = (4, 480);

/// `DARNER_UINT_CLASSIFIERS`: [`note_program`] gives the listed programs
/// their unsigned view. On unless set to `0`.
fn uint_classifiers_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_UINT_CLASSIFIERS").is_none_or(|v| v != "0"))
}

thread_local! {
    /// The unsigned view of the program being translated on this thread, if
    /// it has one ([`note_program`]).
    static UINT_BUFFER: std::cell::Cell<Option<(u8, u32)>> = const { std::cell::Cell::new(None) };
}

/// Notes the unsigned view of the program in `container` ([`UINT_BUFFER`]),
/// before it is translated: hashed only with the switch on.
pub(in crate::emit) fn note_program(container: &[u8]) {
    let view = uint_classifiers_on() && PROGRAMS.contains(&&blake3::hash(container).to_hex()[..16]);
    UINT_BUFFER.set(view.then_some(VIEW));
}

/// The unsigned view [`note_program`] noted last on this thread, for the tests.
#[cfg(test)]
pub(in crate::emit) fn noted() -> Option<(u8, u32)> {
    UINT_BUFFER.get()
}

/// Runs `f` with `view` as the unsigned view, for the tests.
#[cfg(test)]
pub(in crate::emit) fn with_uint_buffer<R>(view: Option<(u8, u32)>, f: impl FnOnce() -> R) -> R {
    let before = UINT_BUFFER.replace(view);
    let r = f();
    UINT_BUFFER.set(before);
    r
}

impl Lower<'_> {
    /// Whether a typed (not d16) access through `src`, whose used-resource
    /// entry is `used`, goes through the program's unsigned view: a UAV entry
    /// at [`UINT_BUFFER`]'s place, and the descriptor loaded from that place
    /// itself (larp b7a19c6: not a neighbour in the same declared range).
    pub(super) fn scalar_uint(&self, src: &Source, used: Option<&UsedResource>, typed: bool, d16: bool) -> bool {
        let Some(view) = UINT_BUFFER.get() else {
            return false;
        };
        typed
            && !d16
            && used.is_some_and(|u| {
                u.kind == ResourceType::Uav
                    && view == (u.user_data, u.table_offset_dwords)
                    && self.table_place(src).is_some_and(|(_, dword)| dword == u.table_offset_dwords)
            })
    }

    /// The table descriptor `src` is, as (root parameter slot, dword in the
    /// table), when the code loads it from a fixed place in a table: the
    /// load's own place (the traced offset plus the first dword read), not
    /// the start of the range its used-resource entry describes. `None` for
    /// a descriptor picked at run time, built in the code, or chosen by
    /// control flow.
    fn table_place(&self, src: &Source) -> Option<(u8, u32)> {
        let Source::Loaded { load, first } = src else {
            return None;
        };
        let a = self.scalar.get(load)?;
        let rp = self.x.native.layout.get(a.param)?;
        (rp.root == RootType::Table && a.dynamic.is_none()).then(|| (rp.slot, a.offset / 4 + u32::from(*first)))
    }
}
