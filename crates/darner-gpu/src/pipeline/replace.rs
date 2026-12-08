//! Our own compiled shaders in place of the translator's code, chosen by the
//! title program's hash (after the port source's `shader_replace.rs`, v1.1.0).
//!
//! `DARNER_SHADER_REPLACE=<folder>` names a folder of `<hash>.<stage>.dxil`
//! files: the 16 lower-case hex digits the log prints for a program (`hash=`
//! in "first bind" and "shader translated") and `vertex`, `pixel`, `compute`
//! or `mesh`. Unset, empty, `0`, `off` or `none` (any case, spaces around
//! it left out): off, nothing is read and nothing changes.
//!
//! Only the code is replaced. The translation still runs (or comes from the
//! shader cache, which therefore never holds a replacement) and its binding
//! interface is kept: the root signature, the user data and the views are
//! the translation's. So a replacement may bind only what the translation
//! binds; that is checked against the container's `PSV0` at the program's
//! first use, and one that binds more leaves the translation in place.
//!
//! The folder is read once, at the first translation. A file that is not a
//! usable container is refused with one line. So is one with a `.views` or
//! `.interface` file beside it: those say what a replacement binds beyond
//! the translation (the port source's structure views, and the interface of a program
//! that does not translate), which this loader does not read yet; without
//! them such a replacement would read what the host never bound.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use darner_shader::emit::{
    HostShader, ROOT_CBV_SPACE, SAMPLER_SPACE, SLOT_TLAS_BASE, SLOT_TLAS_MAX, USER_DATA_SPACE,
};
use darner_shader::{Container, DxilProgram, FourCC, ShaderKind};

/// The stages a replacement can be for, as the layer names them.
const STAGES: [(&str, ShaderKind); 4] = [
    ("vertex", ShaderKind::Vertex),
    ("pixel", ShaderKind::Pixel),
    ("compute", ShaderKind::Compute),
    ("mesh", ShaderKind::Mesh),
];

/// A resource bound by register, as `PSV0` lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Binding {
    /// PSV resource type: 1 sampler, 2 CBV, 3 to 5 SRV (typed, raw,
    /// structured), 6 to 9 UAV (the same, and structured with a counter).
    kind: u32,
    space: u32,
    lower: u32,
    upper: u32,
    /// Whether the resource is a `RaytracingAccelerationStructure` (DXIL
    /// resource kind 16, in the records of `PSV0` version 1 and later; a raw
    /// SRV by its type).
    structure: bool,
}

/// DXIL's resource kind of a `RaytracingAccelerationStructure`.
const KIND_STRUCTURE: u32 = 16;

impl std::fmt::Display for Binding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (class, what) = match self.kind {
            4 if self.structure => ('t', "ray-tracing structure"),
            1 => ('s', "sampler"),
            2 => ('b', "constant buffer"),
            3 => ('t', "typed SRV"),
            4 => ('t', "raw SRV"),
            5 => ('t', "structured SRV"),
            6 => ('u', "typed UAV"),
            7 => ('u', "raw UAV"),
            8 => ('u', "structured UAV"),
            9 => ('u', "structured UAV with a counter"),
            _ => ('?', "resource of unknown type"),
        };
        write!(f, "{what} {class}{}", self.lower)?;
        if self.upper != self.lower {
            write!(f, "..{}", self.upper)?;
        }
        write!(f, " space{}", self.space)
    }
}

/// A usable file of the folder.
struct File {
    path: PathBuf,
    /// The container, as the file holds it.
    bytes: Vec<u8>,
    bindings: Vec<Binding>,
}

/// The usable files of the folder by (hash, stage).
type Files = HashMap<(String, &'static str), File>;

/// Read at the first translation; empty when the switch is off or the
/// folder cannot be read.
static FILES: OnceLock<Files> = OnceLock::new();

/// The folder `DARNER_SHADER_REPLACE`'s value names, the spaces around it
/// left out (a cmd line's `set X=<folder> && ...` keeps the one before `&&`,
/// and no Windows name ends in a space); `None` when it is unset, empty,
/// spaces alone or an off value ([`off_value`]). Ported from larp
/// (larpcity), commit 6091bab.
fn folder(value: Option<&OsStr>) -> Option<PathBuf> {
    let value = value?;
    match value.to_str() {
        Some(text) => Some(text.trim()).filter(|t| !t.is_empty() && !off_value(t)).map(PathBuf::from),
        None => Some(PathBuf::from(value)),
    }
}

/// Whether a `DARNER_SHADER_REPLACE` value is an off value: `0`, `off` or
/// `none`, in any case, the spaces around it left out (`OFF` was taken for
/// a folder of that name).
fn off_value(value: &str) -> bool {
    let value = value.trim();
    ["0", "off", "none"].iter().any(|off| value.eq_ignore_ascii_case(off))
}

/// The usable files, read once.
fn files() -> &'static Files {
    FILES.get_or_init(|| {
        let value = std::env::var_os("DARNER_SHADER_REPLACE");
        let Some(dir) = folder(value.as_deref()) else {
            if value.as_deref().and_then(OsStr::to_str).is_some_and(off_value) {
                tracing::info!(
                    "shader replacements: off (DARNER_SHADER_REPLACE=0), every shader is the translation's"
                );
            }
            return Files::new();
        };
        read(&dir).unwrap_or_else(|why| {
            // Not a reason to stop the game: every shader is the translation's, as without the switch.
            tracing::warn!(folder = %dir.display(), "shader replacements: off: {why}");
            Files::new()
        })
    })
}

/// The usable `.dxil` files of `dir`; each one refused or skipped is said
/// with its reason, and the folder with the counts.
fn read(dir: &Path) -> Result<Files, String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("the folder cannot be read: {e}"))?;
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    paths.sort();
    // The names as this pass saw them, for the warning below (no second listing).
    let names = file_names(&paths);
    let mut files = Files::new();
    let (mut found, mut skipped, mut refused) = (0u32, 0u32, 0u32);
    for path in &paths {
        if path.extension().is_none_or(|e| e != "dxil") {
            continue;
        }
        found += 1;
        // `<hash>.<stage>.views` and `.interface` sit beside `<hash>.<stage>.dxil`.
        if path.with_extension("views").is_file() || path.with_extension("interface").is_file() {
            skipped += 1;
            tracing::warn!(
                file = %path.display(),
                "shader replacement skipped: a .views or .interface file beside it says it binds more than the \
                 translation, and those files are not read yet; the translation is used"
            );
            continue;
        }
        match load(path) {
            Ok((key, file)) => {
                files.insert(key, file);
            }
            Err(why) => {
                refused += 1;
                tracing::warn!(
                    file = %path.display(),
                    "shader replacement refused: {why}; the translation is used"
                );
            }
        }
    }
    tracing::info!(
        folder = %dir.display(),
        found,
        accepted = files.len(),
        skipped,
        refused,
        "shader replacements: folder read"
    );
    if let Some(why) = nothing_usable(files.len(), &names) {
        tracing::warn!(folder = %dir.display(), "shader replacements: {why}");
    }
    Ok(files)
}

/// The file names of `paths` (those that are not valid Unicode left out).
fn file_names(paths: &[PathBuf]) -> Vec<String> {
    paths.iter().filter_map(|p| p.file_name()?.to_str().map(str::to_owned)).collect()
}

/// Whether `name` is an HLSL source, by its extension in any case.
fn is_hlsl(name: &str) -> bool {
    Path::new(name).extension().is_some_and(|e| e.eq_ignore_ascii_case("hlsl"))
}

/// Why a folder that gave no usable replacement deserves a warning (larpcity
/// 2a2078f): the switch was set for something and every program runs as
/// translated. The usual cause is a folder of HLSL sources in place of the
/// compiled `.dxil` files. `None` when something is usable.
fn nothing_usable(usable: usize, names: &[String]) -> Option<String> {
    if usable > 0 {
        return None;
    }
    let sources = names.iter().filter(|n| is_hlsl(n)).count();
    Some(if sources > 0 {
        format!(
            "no usable replacement: the folder holds {sources} HLSL sources (.hlsl), not compiled .dxil files; \
             name a folder of compiled <hash>.<stage>.dxil files. Every program runs as translated"
        )
    } else {
        "no usable replacement in the folder: every program runs as translated (DARNER_SHADER_REPLACE=0 is the \
         way to run without replacements on purpose)"
            .to_owned()
    })
}

/// The (hash, stage name, stage) a file of the folder is for, by its name:
/// `<16 lower-case hex digits>.<stage><suffix>`.
fn key(name: &str, suffix: &str) -> Option<(String, &'static str, ShaderKind)> {
    name.strip_suffix(suffix)
        .and_then(|stem| stem.split_once('.'))
        .filter(|(hash, _)| hash.len() == 16 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .and_then(|(hash, stage)| STAGES.iter().find(|s| s.0 == stage).map(|s| (hash.to_owned(), s.0, s.1)))
}

/// A file of the folder: its key (hash, stage) and contents, or why it is
/// refused.
fn load(path: &Path) -> Result<((String, &'static str), File), String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let Some((hash, stage, kind)) = key(name, ".dxil") else {
        return Err("not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.dxil".to_owned());
    };
    let bytes = std::fs::read(path).map_err(|e| format!("unreadable: {e}"))?;
    let bindings = check(&bytes, stage, kind)?;
    Ok(((hash, stage), File { path: path.to_owned(), bytes, bindings }))
}

/// Whether `bytes` is a container the host can take for a program of
/// `stage`: its bindings, or why not.
fn check(bytes: &[u8], stage: &str, kind: ShaderKind) -> Result<Vec<Binding>, String> {
    let c = Container::parse(bytes).map_err(|e| format!("its container does not parse ({e})"))?;
    // (`parse` took the first 0x20 bytes: the size is there.)
    let size = u32::from_le_bytes(bytes[0x18..0x1c].try_into().expect("4 bytes")) as usize;
    if size != bytes.len() {
        return Err(format!("{} bytes, its container {size}", bytes.len()));
    }
    // D3D12 refuses a container without its hash (outside developer mode). The port source writes a
    // missing one itself; here the function that computes it (`darner_shader`'s
    // `emit::container::hash`) is private to that crate, so such a file is refused instead.
    if c.digest == [0; 16] {
        return Err(
            "its container hash is zero (compiled without validation): compile it with validation on"
                .to_owned(),
        );
    }
    let part = c.part(FourCC::DXIL).ok_or("a container without a DXIL part")?;
    let program = DxilProgram::parse(part.data).map_err(|e| format!("its DXIL part does not parse: {e}"))?;
    if program.kind != kind {
        return Err(format!("a {:?} program, named {stage}", program.kind));
    }
    if c.part(FourCC::RTS0).is_some() {
        return Err(
            "it has a root signature of its own (RTS0); the host's is made from the translation"
                .to_owned(),
        );
    }
    bindings(&c)
}

/// The resources a container binds by register (`PSV0`: the runtime
/// info's size and the info, the resource count, the record size, the
/// records, each starting type, space, lower and upper register, from
/// version 1 (24-byte records) then the resource kind and flags).
fn bindings(c: &Container) -> Result<Vec<Binding>, String> {
    let psv = c.part(FourCC::PSV0).ok_or("no PSV0 part: its bindings cannot be checked")?.data;
    let word = |at: usize| {
        psv.get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
            .ok_or_else(|| "a PSV0 part cut short".to_owned())
    };
    let info = word(0)? as usize;
    let count = word(4 + info)? as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    let stride = word(8 + info)? as usize;
    if stride < 16 {
        return Err(format!("PSV0 resource records of {stride} bytes"));
    }
    (0..count)
        .map(|i| {
            let at = 12 + info + i * stride;
            Ok(Binding {
                kind: word(at)?,
                space: word(at + 4)?,
                lower: word(at + 8)?,
                upper: word(at + 12)?,
                structure: stride >= 24 && word(at + 16)? == KIND_STRUCTURE,
            })
        })
        .collect()
}

/// Whether the host's root signature for a stage translated as `host`
/// declares register `register` of binding `b`'s kind
/// (`host::HostPipeline::build`): user data as root constants at `b0 space0`,
/// root views at `b/t/u<root parameter> space1` (raw views, or one-view
/// tables at the same register), immediate samplers at `s<n> space0`. A
/// structure binds only at a structure's slot (`SLOT_TLAS_BASE..=SLOT_TLAS_MAX`,
/// `DARNER_HW_RT`), and nothing else does.
fn declared(host: &HostShader, b: &Binding, register: u32) -> bool {
    let slot = u8::try_from(register).ok();
    let root = |slots: &[u8]| b.space == ROOT_CBV_SPACE && slot.is_some_and(|r| slots.contains(&r));
    let structure_slot = slot.is_some_and(|r| (SLOT_TLAS_BASE..=SLOT_TLAS_MAX).contains(&r));
    match b.kind {
        2 => {
            (b.space == USER_DATA_SPACE && register == 0 && host.user_data_dwords() > 0)
                || root(&host.root_cbvs)
        }
        4 => root(&host.root_srvs) && structure_slot == b.structure,
        7 => root(&host.root_uavs),
        1 => b.space == SAMPLER_SPACE && (register as usize) < host.static_samplers.len(),
        _ => false,
    }
}

/// What the host declares for a stage translated as `host`, for the log.
fn interface(host: &HostShader) -> String {
    let slots = |s: &[u8]| s.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
    format!(
        "user data b0 space0 {} dwords; root CBVs b space1 [{}]; raw SRVs t space1 [{}]; raw UAVs u space1 [{}]; \
         immediate samplers s space0: {}",
        host.user_data_dwords(),
        slots(&host.root_cbvs),
        slots(&host.root_srvs),
        slots(&host.root_uavs),
        host.static_samplers.len(),
    )
}

/// Puts the replacement for program `hash` of `stage`, if the folder has a
/// usable one, in place of `host`'s code; the rest of `host` stays the
/// translation's. Whether it did.
pub(super) fn apply(hash: &str, stage: &str, host: &mut HostShader) -> bool {
    apply_from(files(), hash, stage, host)
}

/// [`apply`] with the files `files`.
fn apply_from(files: &Files, hash: &str, stage: &str, host: &mut HostShader) -> bool {
    if files.is_empty() {
        return false;
    }
    let Some(stage) = STAGES.iter().find(|s| s.0 == stage).map(|s| s.0) else {
        return false;
    };
    let Some(file) = files.get(&(hash.to_owned(), stage)) else {
        return false;
    };
    let undeclared = file.bindings.iter().find(|b| {
        let unbounded = b.upper < b.lower || b.upper - b.lower >= 256;
        unbounded || (b.lower..=b.upper).any(|r| !declared(host, b, r))
    });
    if let Some(b) = undeclared {
        tracing::warn!(
            hash,
            stage,
            file = %file.path.display(),
            "shader replacement refused: it binds {b}, which the translation does not (it binds: {}); the \
             translation is used",
            interface(host)
        );
        return false;
    }
    // A mesh program whose outputs pass D3D12's 32 KiB is linked to its pixel
    // program when the pipeline is made, from the title's container
    // (`host::HostPipeline::build`): a replacement there would be dropped
    // without a word, and one whose own outputs pass the limit would reach
    // the driver unlinked. Neither is used.
    // shortcut: a pixel replacement drawn with such a mesh program is
    // re-linked from the title's container too, and is not seen from here.
    if stage == "mesh" {
        let oversized = |dxil: &[u8]| darner_shader::emit::mesh_requires_link(dxil).unwrap_or(true);
        if oversized(host.dxil.as_slice()) || oversized(file.bytes.as_slice()) {
            tracing::warn!(
                hash,
                stage,
                file = %file.path.display(),
                "shader replacement refused: the mesh program's outputs pass 32 KiB, and such a program is linked \
                 from the title's container; the translation is used"
            );
            return false;
        }
    }
    host.dxil.clone_from(&file.bytes);
    tracing::info!(
        hash,
        stage,
        file = %file.path.display(),
        size = file.bytes.len(),
        interface = %interface(host),
        "shader replaced"
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use darner_shader::emit::UserData;
    use darner_shader::{HwStage, RootType};

    /// A standard DXIL program part of `kind` (PSV/DXIL numbering: 0 pixel,
    /// 1 vertex, 5 compute, 13 mesh), shader model 6.6, its bitcode only the
    /// LLVM magic.
    fn program(kind: u16) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend(((u32::from(kind) << 16) | 0x66).to_le_bytes());
        // 28 bytes, in dwords.
        out.extend(7u32.to_le_bytes());
        out.extend(*b"DXIL");
        out.extend(0x106u32.to_le_bytes());
        // The bitcode's offset from the `DXIL` magic, and its size.
        out.extend(16u32.to_le_bytes());
        out.extend(4u32.to_le_bytes());
        out.extend([0x42u8, 0x43, 0xC0, 0xDE]);
        out
    }

    /// A `PSV0` part with a 4-byte runtime info and `records` of `stride`
    /// bytes (type, space, lower, upper, resource kind).
    fn psv(records: &[[u32; 5]], stride: usize) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend(4u32.to_le_bytes());
        out.extend(0u32.to_le_bytes());
        out.extend((records.len() as u32).to_le_bytes());
        if !records.is_empty() {
            out.extend((stride as u32).to_le_bytes());
        }
        for r in records {
            let mut record: Vec<u8> = r.iter().flat_map(|w| w.to_le_bytes()).collect();
            record.resize(stride, 0);
            out.extend(record);
        }
        out
    }

    /// A container of `parts`, its hash not zero (D3D12 would not take it,
    /// but nothing here checks it).
    fn container(parts: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
        let table_end = 0x20 + 4 * parts.len();
        let mut body = Vec::new();
        let mut offsets = Vec::new();
        for (fourcc, data) in parts {
            offsets.push((table_end + body.len()) as u32);
            body.extend(fourcc);
            body.extend((data.len() as u32).to_le_bytes());
            body.extend(data);
        }
        let total = table_end + body.len();
        let mut out = Vec::new();
        out.extend(b"DXBC");
        out.extend([1u8; 16]);
        out.extend(1u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend((total as u32).to_le_bytes());
        out.extend((parts.len() as u32).to_le_bytes());
        for o in offsets {
            out.extend(o.to_le_bytes());
        }
        out.extend(body);
        out
    }

    /// A compute container binding `records`.
    fn compute(records: &[[u32; 5]]) -> Vec<u8> {
        container(&[(*b"DXIL", program(5)), (*b"PSV0", psv(records, 24))])
    }

    /// A compute translation with 4 dwords of user data and root UAV `u4`.
    fn host() -> HostShader {
        HostShader {
            ray_queries: Default::default(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [0; 2],
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
            stage: HwStage::Cs,
            dxil: b"translation".to_vec(),
            user_data: vec![UserData { index: 0, slot: 0, root: RootType::Constants, dword: 0 }],
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            table_cbvs: Vec::new(),
            table_reads: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: vec![4],
            root_indexed_views: Vec::new(),
        }
    }

    const HASH: &str = "002e93a6cc2aa355";

    fn files_of(records: &[[u32; 5]]) -> Files {
        let bytes = compute(records);
        let bindings = check(&bytes, "compute", ShaderKind::Compute).expect("a usable container");
        let mut files = Files::new();
        let path = PathBuf::from("x.compute.dxil");
        files.insert((HASH.to_owned(), "compute"), File { path, bytes, bindings });
        files
    }

    #[test]
    fn the_switch_names_a_folder_or_is_off() {
        assert_eq!(folder(None), None);
        assert_eq!(folder(Some(OsStr::new(""))), None);
        assert_eq!(folder(Some(OsStr::new("0"))), None);
        assert_eq!(folder(Some(OsStr::new(r"C:\replace"))), Some(PathBuf::from(r"C:\replace")));
    }

    /// Ported from larp (larpcity), commit 6091bab.
    #[test]
    fn the_off_values_are_read_whatever_their_case_and_spaces() {
        for v in ["0", "off", "none", "OFF", "Off", " None ", "0 "] {
            assert!(off_value(v), "{v:?} turns the replacements off");
            assert_eq!(folder(Some(OsStr::new(v))), None, "{v:?} names no folder");
        }
        for v in ["1", r"D:\shaders", "offline"] {
            assert!(!off_value(v), "{v:?} is not an off value");
        }
    }

    /// Ported from larp (larpcity), commit 6091bab.
    #[test]
    fn a_named_folder_is_taken_without_the_spaces_around_it() {
        // `set DARNER_SHADER_REPLACE=D:\x && darner ...` in cmd keeps the space
        // before `&&`; Windows names never end in a space.
        assert_eq!(folder(Some(OsStr::new(r"D:\darner\shader-replace "))), Some(PathBuf::from(r"D:\darner\shader-replace")));
        assert_eq!(folder(Some(OsStr::new(r"D:\darner\shader-replace"))), Some(PathBuf::from(r"D:\darner\shader-replace")));
        // Only spaces: as if unset.
        assert_eq!(folder(Some(OsStr::new("  "))), None);
    }

    #[test]
    fn file_names_give_hash_and_stage() {
        assert_eq!(
            key("002e93a6cc2aa355.compute.dxil", ".dxil"),
            Some((HASH.to_owned(), "compute", ShaderKind::Compute))
        );
        assert_eq!(
            key("0123456789abcdef.pixel.dxil", ".dxil"),
            Some(("0123456789abcdef".to_owned(), "pixel", ShaderKind::Pixel))
        );
        for name in [
            "002E93A6CC2AA355.compute.dxil",
            "002e93a6cc2aa35.compute.dxil",
            "002e93a6cc2aa3550.compute.dxil",
            "002e93a6cc2aa355.geometry.dxil",
            "002e93a6cc2aa355.compute.hlsl",
            "002e93a6cc2aa355.dxil",
            "README.md",
        ] {
            assert_eq!(key(name, ".dxil"), None, "{name}");
        }
    }

    #[test]
    fn psv_records_give_the_bindings() {
        let c = |records: &[[u32; 5]], stride| container(&[(*b"PSV0", psv(records, stride))]);
        let bytes = c(&[[2, 0, 0, 0, 13], [4, 1, 230, 230, 16], [7, 1, 4, 5, 11]], 24);
        let got = bindings(&Container::parse(&bytes).unwrap()).unwrap();
        assert_eq!(
            got,
            [
                Binding { kind: 2, space: 0, lower: 0, upper: 0, structure: false },
                Binding { kind: 4, space: 1, lower: 230, upper: 230, structure: true },
                Binding { kind: 7, space: 1, lower: 4, upper: 5, structure: false },
            ]
        );
        // Version 0 records (16 bytes) have no resource kind.
        let bytes = c(&[[4, 1, 230, 230, 16]], 16);
        let got = bindings(&Container::parse(&bytes).unwrap()).unwrap();
        assert!(!got[0].structure);
        let bytes = c(&[], 24);
        assert!(bindings(&Container::parse(&bytes).unwrap()).unwrap().is_empty());
    }

    #[test]
    fn a_cut_short_or_missing_psv_is_refused() {
        // One record of 24 bytes announced, none there.
        let mut part = psv(&[], 24);
        part[8..12].copy_from_slice(&1u32.to_le_bytes());
        part.extend(24u32.to_le_bytes());
        let bytes = container(&[(*b"PSV0", part)]);
        assert!(bindings(&Container::parse(&bytes).unwrap()).is_err());
        let bytes = container(&[(*b"DXIL", program(5))]);
        assert!(bindings(&Container::parse(&bytes).unwrap()).is_err());
    }

    #[test]
    fn only_usable_containers_pass() {
        let good = compute(&[[7, 1, 4, 4, 11]]);
        assert_eq!(check(&good, "compute", ShaderKind::Compute).unwrap().len(), 1);
        // Another stage than its name says.
        assert!(check(&good, "pixel", ShaderKind::Pixel).is_err());
        // A root signature of its own.
        let rooted =
            container(&[(*b"DXIL", program(5)), (*b"PSV0", psv(&[], 24)), (*b"RTS0", vec![0; 4])]);
        assert!(check(&rooted, "compute", ShaderKind::Compute).is_err());
        // No hash.
        let mut unhashed = good.clone();
        unhashed[4..20].fill(0);
        assert!(check(&unhashed, "compute", ShaderKind::Compute).is_err());
        // Bytes past the container.
        let mut longer = good.clone();
        longer.push(0);
        assert!(check(&longer, "compute", ShaderKind::Compute).is_err());
        // Not a container.
        assert!(check(b"not a container", "compute", ShaderKind::Compute).is_err());
        // No program.
        let empty = container(&[(*b"PSV0", psv(&[], 24))]);
        assert!(check(&empty, "compute", ShaderKind::Compute).is_err());
    }

    #[test]
    fn the_folder_keeps_only_usable_files() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, bytes: &[u8]| std::fs::write(dir.path().join(name), bytes).unwrap();
        let good = compute(&[[7, 1, 4, 4, 11]]);
        write("002e93a6cc2aa355.compute.dxil", &good);
        // Misnamed.
        write("002E93A6CC2AA355.compute.dxil", &good);
        // Named a pixel program.
        write("1111111111111111.pixel.dxil", &good);
        // With a binding file beside it: not read yet.
        write("2222222222222222.compute.dxil", &good);
        write("2222222222222222.compute.views", b"0 3 0\n");
        write("3333333333333333.compute.dxil", &good);
        write("3333333333333333.compute.interface", b"strides\n");
        // Not a container file at all.
        write("README.md", b"notes");
        write("002e93a6cc2aa355.compute.hlsl", b"[numthreads(1, 1, 1)] void main() {}");
        let files = read(dir.path()).unwrap();
        let keys: Vec<_> = files.keys().cloned().collect();
        assert_eq!(keys, [(HASH.to_owned(), "compute")]);
        assert!(read(&dir.path().join("missing")).is_err());
    }

    /// From larpcity 2a2078f.
    #[test]
    fn a_folder_of_sources_or_of_nothing_is_warned_about_and_a_usable_one_is_not() {
        let names = |list: &[&str]| list.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let sources = names(&["002e93a6cc2aa355.compute.hlsl", "002e93a6cc2aa355.compute.views"]);
        assert!(nothing_usable(0, &sources).is_some_and(|w| w.contains("1 HLSL sources") && w.contains(".dxil")));
        assert!(nothing_usable(0, &names(&[])).is_some_and(|w| w.contains("no usable replacement in the folder")));
        assert_eq!(nothing_usable(85, &sources), None);
        // Any case of the extension.
        assert!(nothing_usable(0, &names(&["002E93A6CC2AA355.COMPUTE.HLSL"])).is_some_and(|w| w.contains("1 HLSL sources")));
    }

    /// From larpcity 2a2078f.
    #[test]
    fn a_folder_of_hlsl_sources_reads_as_nothing_usable_and_its_names_give_the_hint() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["002e93a6cc2aa355.compute.hlsl", "02737aba304c298a.compute.HLSL", "002e93a6cc2aa355.compute.views"] {
            std::fs::write(dir.path().join(name), b"// source, not a container").unwrap();
        }
        let files = read(dir.path()).expect("a readable folder");
        let mut paths: Vec<PathBuf> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.path()).collect();
        paths.sort();
        let warning = nothing_usable(files.len(), &file_names(&paths));
        assert!(files.is_empty());
        assert!(warning.is_some_and(|w| w.contains("2 HLSL sources")));
    }

    #[test]
    fn a_replacement_binding_part_of_the_translation_is_used() {
        // u4 space1 and the user data b0 space0.
        let files = files_of(&[[7, 1, 4, 4, 11], [2, 0, 0, 0, 13]]);
        let mut h = host();
        assert!(apply_from(&files, HASH, "compute", &mut h));
        assert_eq!(h.dxil, files[&(HASH.to_owned(), "compute")].bytes);
        let mut expected = host();
        expected.dxil.clone_from(&h.dxil);
        assert_eq!(h, expected);
    }

    #[test]
    fn a_replacement_binding_more_than_the_translation_is_not() {
        for records in [
            // u5 space1: not the translation's.
            [[7, 1, 5, 5, 11]],
            // u4 in another space.
            [[7, 0, 4, 4, 11]],
            // A raw SRV at u4's register.
            [[4, 1, 4, 4, 11]],
            // A sampler: the translation has none.
            [[1, 0, 0, 0, 14]],
            // An unbounded range.
            [[7, 1, 4, u32::MAX, 11]],
        ] {
            let files = files_of(&records);
            let mut h = host();
            assert!(!apply_from(&files, HASH, "compute", &mut h), "{records:?}");
            assert_eq!(h, host());
        }
    }

    #[test]
    fn other_programs_keep_their_translation() {
        let files = files_of(&[[7, 1, 4, 4, 11]]);
        let mut h = host();
        assert!(!apply_from(&files, "0123456789abcdef", "compute", &mut h));
        assert!(!apply_from(&files, HASH, "pixel", &mut h));
        assert!(!apply_from(&Files::new(), HASH, "compute", &mut h));
        assert_eq!(h, host());
    }

    #[test]
    fn a_structure_binds_only_at_a_structure_slot() {
        let mut h = host();
        h.root_srvs = vec![SLOT_TLAS_BASE, 3];
        let srv = |lower, structure| Binding { kind: 4, space: ROOT_CBV_SPACE, lower, upper: lower, structure };
        let structure = |lower| srv(lower, true);
        let raw = |lower| srv(lower, false);
        let tlas = u32::from(SLOT_TLAS_BASE);
        assert!(declared(&h, &structure(tlas), tlas));
        assert!(!declared(&h, &raw(tlas), tlas));
        assert!(declared(&h, &raw(3), 3));
        assert!(!declared(&h, &structure(3), 3));
    }
}
