//! Xbox Series shaders to host shaders.
//!
//! An Xbox Series shader is a standard DXBC container ([`dxbc`]). Its `DXIL`
//! part ([`dxil`]) may carry Xbox additions around the LLVM bitcode: an
//! `XDAT` table before it indexing blobs after it, among them `xbop`
//! (compiler options) and the zlib-compressed GFX10 code. The bitcode may use
//! console-only intrinsics, so the GFX10 code is translated in general.

pub mod bvh;
pub mod dxbc;
pub mod dxil;
pub mod emit;
pub mod fold;
pub mod gfx10;
pub mod io;
pub mod ir;
pub mod native;
pub mod resource;
pub mod spill;
pub mod structure;
#[cfg(test)]
mod oracle64;

pub use dxbc::{Container, FourCC, Part};
pub use dxil::{DxilProgram, ShaderKind, XboxExtras};
pub use native::{
    HwStage, LooseMetadata, NativeProgram, ResourceType, RootParam, RootType, UsedResource,
    loose_compute, loose_metadata, native_programs,
};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ShaderError {
    #[error("not a DXBC container")]
    NotDxbc,
    #[error("malformed shader: {0}")]
    Malformed(&'static str),
    #[error("GFX10 code at {offset:#x}: {reason}")]
    Isa { offset: usize, reason: &'static str },
    /// Valid code the translator cannot handle yet: an opcode name or a construct.
    #[error("GFX10 code at {offset:#x}: {what} is not supported")]
    Unsupported { offset: usize, what: &'static str },
}

/// The translator's own sources, by which translations kept on disk tell
/// whether this translator made them (`darner-gpu` `shader_cache`): a
/// rebuild that changed no file here keeps them (the fork darner-amd,
/// 4436f8f1). Every source file of the crate but the data files of the
/// rules by hash (`emit/by_hash/*.rs` and `emit/sites/table.rs`, the
/// tables read by the code of `emit::by_hash` and `emit::sites`): each
/// translation is kept by what of them applies to its program instead
/// ([`emit::rules_for`]).
pub fn sources() -> &'static [&'static str] {
    &[
        include_str!("bvh.rs"),
        include_str!("dxbc.rs"),
        include_str!("dxil.rs"),
        include_str!("emit/alike.rs"),
        include_str!("emit/bitcode.rs"),
        include_str!("emit/bitcode/census.rs"),
        include_str!("emit/bitcode/opt.rs"),
        include_str!("emit/bitcode/pairs.rs"),
        include_str!("emit/buffer_tests.rs"),
        include_str!("emit/by_hash.rs"),
        include_str!("emit/card_cost_tests.rs"),
        include_str!("emit/census_tests.rs"),
        include_str!("emit/container.rs"),
        include_str!("emit/cost.rs"),
        include_str!("emit/counted.rs"),
        include_str!("emit/crosslane_tests.rs"),
        include_str!("emit/cube_lod_tests.rs"),
        include_str!("emit/descriptor_data.rs"),
        include_str!("emit/diff_tests.rs"),
        include_str!("emit/ds_permute_tests.rs"),
        include_str!("emit/filter3d_tests.rs"),
        include_str!("emit/folded_join_tests.rs"),
        include_str!("emit/folded_tests.rs"),
        include_str!("emit/halves.rs"),
        include_str!("emit/host.rs"),
        include_str!("emit/intersect.rs"),
        include_str!("emit/intersect_tests.rs"),
        include_str!("emit/keep_old_tests.rs"),
        include_str!("emit/lds.rs"),
        include_str!("emit/lds_loop_tests.rs"),
        include_str!("emit/lower.rs"),
        include_str!("emit/lower/amd.rs"),
        include_str!("emit/lower/analysis.rs"),
        include_str!("emit/lower/cube_array.rs"),
        include_str!("emit/lower/keep_old.rs"),
        include_str!("emit/lower/lds_batch.rs"),
        include_str!("emit/lower/memory.rs"),
        include_str!("emit/lower/minmax.rs"),
        include_str!("emit/lower/pair.rs"),
        include_str!("emit/lower/round16.rs"),
        include_str!("emit/lower/tests.rs"),
        include_str!("emit/lower/trips.rs"),
        include_str!("emit/lower/viewstart.rs"),
        include_str!("emit/made.rs"),
        include_str!("emit/mesh_link.rs"),
        include_str!("emit/mod.rs"),
        include_str!("emit/own_bits.rs"),
        include_str!("emit/permlane_tests.rs"),
        include_str!("emit/ported_misc.rs"),
        include_str!("emit/ported_misc2.rs"),
        include_str!("emit/ported_rt.rs"),
        include_str!("emit/ported_water.rs"),
        include_str!("emit/postfx.rs"),
        include_str!("emit/probe_tests.rs"),
        include_str!("emit/rayquery.rs"),
        include_str!("emit/rayquery_tests.rs"),
        include_str!("emit/rayquery_twin.rs"),
        include_str!("emit/rect.rs"),
        include_str!("emit/sample_offsets_tests.rs"),
        include_str!("emit/sampler.rs"),
        include_str!("emit/shader.rs"),
        include_str!("emit/sites.rs"),
        include_str!("emit/size_tests.rs"),
        include_str!("emit/threading.rs"),
        include_str!("emit/validator.rs"),
        include_str!("emit/valu_tests.rs"),
        include_str!("emit/valu_tests/cost_checks.rs"),
        include_str!("emit/water_tile_append.rs"),
        include_str!("emit/water_tiles_tests.rs"),
        include_str!("emit/waterfall_tests.rs"),
        include_str!("emit/wave.rs"),
        include_str!("emit/wave64_tests.rs"),
        include_str!("fold.rs"),
        include_str!("gfx10/fields.rs"),
        include_str!("gfx10/mod.rs"),
        include_str!("gfx10/opcodes.rs"),
        include_str!("gfx10/sp3.rs"),
        include_str!("io.rs"),
        include_str!("ir.rs"),
        include_str!("lib.rs"),
        include_str!("native.rs"),
        include_str!("oracle64.rs"),
        include_str!("resource.rs"),
        include_str!("spill.rs"),
        include_str!("structure.rs"),
    ]
}

/// The switches the translation of a shader reads (`DARNER_...`): part of
/// what a kept translation was made with.
pub const SWITCHES: &[&str] = &[
    // the ported ways behind switches of their own (off by default; the merge
    // of the port source into Darner): keyed when set.
    "DARNER_PORTED_ANISO_LINEAR_MIP",
    "DARNER_PORTED_BOUND_OFFSETS",
    "DARNER_PORTED_BY_HASH",
    "DARNER_PORTED_CORNER_BITS",
    "DARNER_PORTED_COUNTED_LOOPS",
    "DARNER_PORTED_FIXED",
    "DARNER_PORTED_FLAT_GROUP",
    "DARNER_PORTED_HALF_VIEWS",
    "DARNER_PORTED_LIVE_EDGES",
    "DARNER_PORTED_LIVE_QUADS",
    "DARNER_PORTED_LOCAL_AS_IS",
    "DARNER_PORTED_MASK_HIGH",
    "DARNER_PORTED_MEET_FREE",
    "DARNER_PORTED_PSV_INTERP",
    "DARNER_PORTED_REORDERED_BOOLS",
    "DARNER_PORTED_SHADERS",
    "DARNER_PORTED_SINGLE_LATCHES",
    "DARNER_PORTED_SITES",
    "DARNER_PORTED_SLOT_TABLES",
    "DARNER_PORTED_SPLIT",
    "DARNER_PORTED_STALL_GUARD",
    "DARNER_PORTED_UNREAD_DESCRIPTORS",
    "DARNER_PORTED_VIEW_SHIFTS",
    "DARNER_LOOP_REPORT",
    "DARNER_MESH_EDGE_FLAGS",
    "DARNER_SHADER_LOOP_LIMIT",
    "DARNER_SHADER_OPT",
];
