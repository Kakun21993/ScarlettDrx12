//! Our own compiled shaders in place of the translator's code, chosen by the
//! title program's hash (after the port source's `shader_replace.rs`, v1.1.0).
//!
//! `DARNER_SHADER_REPLACE=<folder>` names a folder of `<hash>.<stage>.dxil`
//! files: the 16 lower-case hex digits the log prints for a program (`hash=`
//! in "first bind" and "shader translated") and `vertex`, `pixel`, `compute`
//! or `mesh`. Unset, empty, `0`, `off` or `none` (any case, spaces around
//! it left out): off, nothing is read and nothing changes.
//!
//! The shader cache still holds the translation. A replacement keeps the
//! translation's bindings and can add acceleration structures named in a
//! sibling `<hash>.<stage>.views` file. The loader checks the replacement's
//! `PSV0` against those bindings before it changes the shader. The `heap`
//! declaration describes acceleration structures the shader selects through
//! Darner's existing hardware RT descriptor heap.
//!
//! A sibling `<hash>.<stage>.interface` builds the bindings from the console
//! layout when the program does not translate. The folder is read once, at
//! the first translation; a file that is not a usable container, or has an
//! invalid companion, is refused then with one line. All five of the port
//! source's `.interface` files declare `group-base` and need dispatch
//! support before they can be used here. The fallback uses Darner's
//! descriptor-table layout, so the `PSV0` check rejects bindings to the port
//! source's table-list and shift SRVs.

use darner_core::FastHashMap as HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use darner_shader::emit::{
    HostShader, ROOT_CBV_SPACE, SAMPLER_SPACE, SLOT_STRIDES, SLOT_TLAS_BASE, SLOT_TLAS_MAX,
    StaticSampler, USER_DATA_SPACE, USER_VIEW_ADDRESS, UserData,
};
use darner_shader::{
    Container, DxilProgram, FourCC, HwStage, NativeProgram, ResourceType, RootType, ShaderKind,
};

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

/// A structure in a title descriptor table, bound to a root SRV in the replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct View {
    register: u8,
    table: u8,
    dword: u32,
}

#[derive(Default)]
struct Views {
    roots: Vec<View>,
    /// The replacement also reads structures through Darner's existing DXR heap descriptors.
    heap: bool,
}

/// A usable file of the folder.
struct File {
    path: PathBuf,
    /// The container, as the file holds it.
    bytes: Vec<u8>,
    bindings: Vec<Binding>,
    views: Views,
    interface: Option<Interface>,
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
            return Files::default();
        };
        read(&dir).unwrap_or_else(|why| {
            // Not a reason to stop the game: every shader is the translation's, as without the switch.
            tracing::warn!(folder = %dir.display(), "shader replacements: off: {why}");
            Files::default()
        })
    })
}

/// The usable `.dxil` files of `dir`; each refusal is logged with its reason.
fn read(dir: &Path) -> Result<Files, String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("the folder cannot be read: {e}"))?;
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    paths.sort();
    // The names as this pass saw them, for the warning below (no second listing).
    let names = file_names(&paths);
    let mut files = Files::default();
    let (mut found, mut refused) = (0u32, 0u32);
    for path in &paths {
        if path.extension().is_none_or(|e| e != "dxil") {
            continue;
        }
        found += 1;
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
        with_interface = files.values().filter(|file| file.interface.is_some()).count(),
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
    let views = match std::fs::read_to_string(path.with_extension("views")) {
        Ok(text) => parse_views(&text).map_err(|why| format!("invalid .views file: {why}"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Views::default(),
        Err(e) => return Err(format!("cannot read the .views file: {e}")),
    };
    let interface = match std::fs::read_to_string(path.with_extension("interface")) {
        Ok(text) => {
            Some(read_interface(&text).map_err(|why| format!("invalid .interface file: {why}"))?)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot read the .interface file: {e}")),
    };
    Ok((
        (hash, stage),
        File {
            path: path.to_owned(),
            bytes,
            bindings,
            views,
            interface,
        },
    ))
}

/// A `.views` line gives a TLAS index, title root table slot, and descriptor dword offset.
/// A line `heap` means the replacement also indexes the view heap directly.
fn parse_views(text: &str) -> Result<Views, String> {
    let mut views = Views::default();
    for (line_number, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let bad = |why: &str| format!("line {}: {why}", line_number + 1);
        if line == "heap" {
            if std::mem::replace(&mut views.heap, true) {
                return Err(bad("heap declared twice"));
            }
            continue;
        }
        let words: Vec<_> = line.split_whitespace().collect();
        if matches!(words.as_slice(), [_, _, _, "positions"]) {
            return Err(bad(
                "positions needs runtime bindings that Darner does not provide",
            ));
        }
        let [index, table, dword] = words.as_slice() else {
            return Err(bad(
                "expected <TLAS index> <root table slot> <descriptor dword offset>",
            ));
        };
        let register = index
            .parse::<u8>()
            .ok()
            .and_then(|index| SLOT_TLAS_BASE.checked_add(index))
            .filter(|&register| register <= SLOT_TLAS_MAX)
            .ok_or_else(|| bad("TLAS index does not name a Darner TLAS slot"))?;
        let table = table
            .parse::<u8>()
            .map_err(|_| bad("invalid decimal root table slot"))?;
        let dword = dword
            .parse::<u32>()
            .map_err(|_| bad("invalid decimal descriptor dword offset"))?;
        if !dword.is_multiple_of(8) {
            return Err(bad(
                "the descriptor dword offset must be a multiple of eight",
            ));
        }
        if views.roots.iter().any(|view| view.register == register) {
            return Err(bad("TLAS index declared twice"));
        }
        views.roots.push(View {
            register,
            table,
            dword,
        });
    }
    if views.roots.is_empty() {
        return Err("no root structure view declared".to_owned());
    }
    Ok(views)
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
fn declared(host: &HostShader, views: &[View], b: &Binding, register: u32) -> bool {
    let slot = u8::try_from(register).ok();
    let root = |slots: &[u8]| b.space == ROOT_CBV_SPACE && slot.is_some_and(|r| slots.contains(&r));
    let structure_slot = slot.is_some_and(|r| (SLOT_TLAS_BASE..=SLOT_TLAS_MAX).contains(&r));
    match b.kind {
        2 => {
            (b.space == USER_DATA_SPACE && register == 0 && host.user_data_dwords() > 0)
                || root(&host.root_cbvs)
        }
        4 => {
            structure_slot == b.structure
                && (root(&host.root_srvs)
                    || b.structure
                        && b.space == ROOT_CBV_SPACE
                        && views.iter().any(|view| Some(view.register) == slot))
        }
        7 => root(&host.root_uavs),
        1 => b.space == SAMPLER_SPACE && (register as usize) < host.static_samplers.len(),
        _ => false,
    }
}

/// Check the declared root tables and preserve the translator's mapping for an existing TLAS slot.
fn validate_views(host: &HostShader, views: &[View]) -> Result<(), String> {
    for &View {
        register,
        table,
        dword,
    } in views
    {
        if let Some(&(_, translated_table, translated_dword)) = host
            .ray_queries
            .tlas_srvs
            .iter()
            .find(|&&(slot, _, _)| slot == register)
        {
            if (translated_table, translated_dword) != (table, dword) {
                return Err(format!(
                    "t{register} uses table {table} dword {dword}, but the translation uses table {translated_table} \
                     dword {translated_dword}"
                ));
            }
            continue;
        }
        // Translation metadata identifies table roots, but does not contain table bounds.
        // The draw resolves the descriptor at this offset from the bound title table.
        let table_known = host.user_data.iter().any(|u| {
            u.slot == table
                && (u.root == RootType::Table
                    || (u.root == RootType::Other(USER_VIEW_ADDRESS) && u.dword == dword))
        }) || host
            .root_indexed_views
            .iter()
            .any(|view| view.table_slot == table);
        if !table_known {
            return Err(format!(
                "t{register} names root slot {table}, which is not a known view table"
            ));
        }
    }
    Ok(())
}

/// Bindings supplied for a program the translator cannot handle.
#[derive(Default)]
struct Interface {
    strides: bool,
    samplers: Vec<([u32; 4], bool)>,
}

fn read_interface(text: &str) -> Result<Interface, String> {
    let mut interface = Interface::default();
    for (line_number, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default();
        let words = line.split_whitespace().collect::<Vec<_>>();
        let invalid = |why: &str| format!("line {}: {why}", line_number + 1);
        match words.as_slice() {
            [] => {}
            ["strides"] => interface.strides = true,
            ["user", _, "group-base"] => {
                return Err(invalid("group-base requires dispatch support"));
            }
            ["sampler", number, w0, w1, w2, w3, rest @ ..] => {
                if number.parse::<usize>().ok() != Some(interface.samplers.len()) {
                    return Err(invalid(
                        "sampler numbers must start at zero and be consecutive",
                    ));
                }
                let compare = match rest {
                    [] => false,
                    ["compare"] => true,
                    _ => {
                        return Err(invalid(
                            "expected only 'compare' after the four sampler words",
                        ));
                    }
                };
                let mut words = [0; 4];
                for (word, text) in words.iter_mut().zip([w0, w1, w2, w3]) {
                    *word = u32::from_str_radix(text.trim_start_matches("0x"), 16)
                        .map_err(|_| invalid("expected four hexadecimal sampler words"))?;
                }
                interface.samplers.push((words, compare));
            }
            _ => {
                return Err(invalid(
                    "expected 'strides' or 'sampler <n> <four hex words> [compare]'",
                ));
            }
        }
    }
    Ok(interface)
}

/// Puts the console user-data layout into the host root signature used by a replacement.
fn interface_host(program: &NativeProgram, interface: &Interface) -> Result<HostShader, String> {
    if darner_shader::spill::is_spilled(program) {
        return Err("its user data is spilled".to_owned());
    }
    let mut host = HostShader {
        stage: program.stage,
        dxil: Vec::new(),
        user_data: Vec::new(),
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: Vec::new(),
        root_srvs: Vec::new(),
        root_uavs: Vec::new(),
        root_indexed_views: Vec::new(),
        ray_queries: Default::default(),
        // None of the translator's findings: there is no translation (as
        // `crate::shader_replace`'s interface does).
        half_views: Vec::new(),
        half_accesses: 0,
        lds_meetings: [0; 2],
        constant_reads: Vec::new(),
        slot_views: Vec::new(),
        table_cbvs: Vec::new(),
        table_reads: Vec::new(),
    };
    for param in &program.layout {
        match param.root {
            RootType::Constants | RootType::Table => {
                let first = u32::from(param.user_data);
                let end = first.saturating_add(param.sgprs.max(1));
                if end > 64 {
                    return Err(format!(
                        "root parameter {} exceeds the host root constant limit",
                        param.slot
                    ));
                }
                for index in first..end {
                    let word = UserData {
                        index,
                        slot: param.slot,
                        root: param.root,
                        dword: index - first,
                    };
                    if let Some(other) = host.user_data.iter().find(|other| other.index == index) {
                        if *other != word {
                            return Err(format!(
                                "conflicting parameters use user-data dword {index}"
                            ));
                        }
                    } else {
                        host.user_data.push(word);
                    }
                }
            }
            RootType::Descriptor => {
                let mut kinds = program
                    .used
                    .iter()
                    .filter(|used| used.slot == param.slot && used.root == param.root)
                    .map(|used| used.kind);
                let kind = kinds
                    .next()
                    .filter(|kind| kinds.all(|other| other == *kind));
                let slots = match kind {
                    Some(ResourceType::Cbv) => &mut host.root_cbvs,
                    Some(ResourceType::Srv) => &mut host.root_srvs,
                    // Darner aligns root UAVs down and needs a USER_VIEW_BIAS word.
                    // A .interface has no ABI for that word, so PSV must not bind this UAV.
                    Some(ResourceType::Uav) => continue,
                    _ => {
                        return Err(format!(
                            "root descriptor {} has no single known kind",
                            param.slot
                        ));
                    }
                };
                // These slots belong to the replacement ABI within space 1.
                if param.slot >= 64 {
                    return Err(format!(
                        "root descriptor {} is outside the root signature",
                        param.slot
                    ));
                }
                if !slots.contains(&param.slot) {
                    slots.push(param.slot);
                }
            }
            RootType::ImmediateSampler | RootType::ResourceHeap | RootType::SamplerHeap => {}
            RootType::Other(kind) => return Err(format!("unsupported root parameter kind {kind}")),
        }
    }
    if interface.strides {
        host.root_srvs.push(SLOT_STRIDES);
    }
    for &(words, compare) in &interface.samplers {
        let mut sampler = StaticSampler::from_words(words);
        if compare {
            sampler.filter |= 0x80;
        }
        host.samplers.push(words);
        host.static_samplers.push(sampler);
    }
    host.user_data.sort_unstable_by_key(|word| word.index);
    Ok(host)
}

/// Uses a replacement's binding file when the console program failed to translate.
pub(super) fn without_translation(shader: &super::Shader) -> Option<super::Translated> {
    let files = files();
    if files.is_empty() {
        return None;
    }
    let file = files.get(&(shader.hash.clone(), shader.stage))?;
    let interface = file.interface.as_ref()?;
    let Some(programs) = shader.programs() else {
        tracing::warn!(hash = %shader.hash, stage = shader.stage, "shader replacement refused: its native layout could not be read");
        return None;
    };
    let mut translated = match untranslated_host(programs, shader.stage, interface) {
        Ok(translated) => translated,
        Err(why) => {
            tracing::warn!(hash = %shader.hash, stage = shader.stage, file = %file.path.display(), "shader replacement refused: {why}");
            return None;
        }
    };
    if !apply_from(
        files,
        &shader.hash,
        shader.stage,
        &mut translated.host,
        crate::hwrt::active,
    ) {
        return None;
    }
    super::samplers::know(&translated.host.static_samplers);
    tracing::info!(hash = %shader.hash, stage = shader.stage, "shader replacement: bindings made from the native layout and .interface");
    Some(translated)
}

fn untranslated_host(
    mut programs: Vec<NativeProgram>,
    stage: &str,
    interface: &Interface,
) -> Result<super::Translated, String> {
    use super::{ShaderWrites, Translated};
    use darner_shader::native::StageIo;

    let [program] = programs.as_slice() else {
        return Err("its container does not hold a single native program".to_owned());
    };
    let native_stage = match program.stage {
        HwStage::Vs => "vertex",
        HwStage::Ps => "pixel",
        HwStage::Cs => "compute",
        HwStage::Ms => "mesh",
        _ => return Err("its native program has an unsupported stage".to_owned()),
    };
    if native_stage != stage {
        return Err(format!(
            "its native program has stage {native_stage}, expected {stage}"
        ));
    }

    let host = interface_host(program, interface)?;
    let threads = match &program.io {
        StageIo::Cs(cs) if cs.threads.iter().all(|&n| n > 0) => Some(cs.threads),
        _ => None,
    };
    let write_kind = super::shader_writes(&programs);
    let used = programs.pop().expect("checked for one program").used;
    let tables = crate::draw::TablePlan::new(&used, &host.root_indexed_views, &host.table_cbvs);
    Ok(Translated {
        // apply_from refuses replacements above the limit for an unlinked mesh shader.
        mesh_requires_link: false,
        host,
        threads,
        used,
        tables,
        stores: write_kind >= ShaderWrites::Buffer,
        stores_by_address: write_kind == ShaderWrites::RawAddress,
        writes: write_kind != ShaderWrites::None,
        picks: Default::default(),
        // No translation to retry conservatively after a refusal.
        replaced: true,
    })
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
/// usable one, in place of `host`'s code and installs its declared structure views.
pub(super) fn apply(hash: &str, stage: &str, host: &mut HostShader) -> bool {
    apply_from(files(), hash, stage, host, crate::hwrt::active)
}

/// [`apply`] with explicit files and access to the host's hardware RT state.
fn apply_from(
    files: &Files,
    hash: &str,
    stage: &str,
    host: &mut HostShader,
    hwrt_active: impl FnOnce() -> bool,
) -> bool {
    if files.is_empty() {
        return false;
    }
    let Some(stage) = STAGES.iter().find(|s| s.0 == stage).map(|s| s.0) else {
        return false;
    };
    let Some(file) = files.get(&(hash.to_owned(), stage)) else {
        return false;
    };
    let views = &file.views.roots;
    let undeclared = file.bindings.iter().find(|b| {
        let unbounded = b.upper < b.lower || b.upper - b.lower >= 256;
        unbounded || (b.lower..=b.upper).any(|r| !declared(host, views, b, r))
    });
    if let Some(b) = undeclared {
        tracing::warn!(
            hash,
            stage,
            file = %file.path.display(),
            "shader replacement refused: it binds {b}, which the translation and .views do not declare (the \
             translation binds: {}); the translation is used",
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
        if (!host.dxil.is_empty() && oversized(host.dxil.as_slice()))
            || oversized(file.bytes.as_slice())
        {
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
    if let Err(why) = validate_views(host, views) {
        tracing::warn!(hash, stage, file = %file.path.display(), "shader replacement refused: {why}; the translation is used");
        return false;
    }
    if !views.is_empty() && !hwrt_active() {
        tracing::warn!(
            hash, stage, file = %file.path.display(),
            "shader replacement refused: .views requires active hardware ray tracing; the translation is used"
        );
        return false;
    }
    for &View {
        register,
        table,
        dword,
    } in views
    {
        if !host.root_srvs.contains(&register) {
            host.root_srvs.push(register);
        }
        let binding = (register, table, dword);
        if !host.ray_queries.tlas_srvs.contains(&binding) {
            host.ray_queries.tlas_srvs.push(binding);
        }
    }
    host.dxil.clone_from(&file.bytes);
    tracing::info!(
        hash,
        stage,
        file = %file.path.display(),
        size = file.bytes.len(),
        ?views,
        heap_structures = file.views.heap,
        interface = %interface(host),
        "shader replaced"
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use darner_shader::HwStage;
    use darner_shader::emit::UserData;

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
        let mut files = Files::default();
        let path = PathBuf::from("x.compute.dxil");
        files.insert((HASH.to_owned(), "compute"), File { path, bytes, bindings, views: Views::default(), interface: None });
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
        // An invalid companion refuses the whole replacement.
        write("2222222222222222.compute.dxil", &good);
        write("2222222222222222.compute.views", b"0 3 1\n");
        write("3333333333333333.compute.dxil", &good);
        write("3333333333333333.compute.interface", b"user 7 group-base\n");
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
    fn reads_interface_bindings_in_darner_layout() {
        use darner_shader::native::{RootParam, UsedResource};

        let interface =
            read_interface("# bindings\nstrides\nsampler 0 0x0 00c00000 18500000 0 compare\n")
                .unwrap();
        let mut program = NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 0,
            layout: vec![RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 3,
                slot: 2,
            }],
            used: Vec::new(),
            io: Default::default(),
            code: Vec::new(),
        };
        let host = interface_host(&program, &interface).unwrap();
        assert_eq!(host.root_srvs, [SLOT_STRIDES]);
        assert_eq!(
            host.user_data,
            [UserData {
                index: 3,
                slot: 2,
                root: RootType::Table,
                dword: 0
            }]
        );
        assert_eq!(host.samplers, [[0, 0x00c0_0000, 0x1850_0000, 0]]);
        assert_ne!(host.static_samplers[0].filter & 0x80, 0);

        program.layout.push(RootParam {
            root: RootType::Descriptor, table_offset_dwords: 0, sgprs: 2,
            base_register: 4, user_data: 4, slot: 4,
        });
        program.used.push(UsedResource {
            kind: ResourceType::Uav, root: RootType::Descriptor, table_offset_dwords: 0,
            lower_bound: 4, stride: 1, dwords: 4, user_data: 4, slot: 4,
        });
        let host = interface_host(&program, &interface).unwrap();
        let raw_uav = Binding { kind: 7, space: ROOT_CBV_SPACE, lower: 4, upper: 4, structure: false };
        assert!(!declared(&host, &[], &raw_uav, 4));

        for text in [
            "user 7 group-base",
            "sampler 1 0 0 0 0",
            "sampler 0 0 0 abcdefghi 0",
            "sampler 0 0 0 0 0 unknown",
        ] {
            assert!(read_interface(text).is_err(), "{text}");
        }
    }

    #[test]
    fn replacement_reaches_the_translation_error_path() {
        // A compute program with a branch outside the code and a readable layout.
        let mut packet = vec![0u8; 0x1c];
        for axis in 0..3 {
            packet[0x0c + 2 * axis] = 1;
        }
        let hash = [0u8; 0x14];
        let code = 0xBF82_0064u32.to_le_bytes();
        let mut meta = vec![0u8; 0x18 + 32];
        meta[0..4].copy_from_slice(&0x403u32.to_le_bytes());
        let meta_size = meta.len() as u32 - 0x14;
        meta[4..8].copy_from_slice(&meta_size.to_le_bytes());
        meta[8..12].copy_from_slice(&1u32.to_le_bytes());
        meta[20] = 0x40;
        meta[0x18] = 0x43;

        let input =
            super::super::fspx_container(&[(0, &packet), (1, &hash), (6, &code), (7, &meta)]);
        let shader = super::super::shader("compute", &input);
        let replacement = compute(&[]);
        const CHILD: &str = "DARNER_TEST_REPLACEMENT_FALLBACK";
        if std::env::var_os(CHILD).is_some() {
            assert!(super::super::translate(&input, false).is_err());
            let translated = shader
                .translated()
                .expect("a replacement for the failed translation");
            assert_eq!(translated.host.dxil, replacement);
            assert_eq!(translated.threads, Some([1, 1, 1]));
            return;
        }

        // The global replacement folder is per-process, as it is in a title run.
        let dir = tempfile::tempdir().unwrap();
        let stem = format!("{}.compute", shader.hash);
        std::fs::write(dir.path().join(format!("{stem}.dxil")), &replacement).unwrap();
        std::fs::write(
            dir.path().join(format!("{stem}.interface")),
            b"# the native layout is enough\n",
        )
        .unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "pipeline::replace::tests::replacement_reaches_the_translation_error_path",
            ])
            .env(CHILD, "1")
            .env("DARNER_SHADER_REPLACE", dir.path())
            .env_remove("DARNER_SHADER_SAVE")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    }

    #[test]
    fn reads_structure_views_with_a_heap_declaration() {
        let dir = tempfile::tempdir().unwrap();
        let dxil = dir.path().join(format!("{HASH}.compute.dxil"));
        let register = SLOT_TLAS_BASE;
        let slot = u32::from(register);
        std::fs::write(
            &dxil,
            compute(&[[4, ROOT_CBV_SPACE, slot, slot, KIND_STRUCTURE]]),
        )
        .unwrap();
        std::fs::write(
            dxil.with_extension("views"),
            "# structures\n0 3 8 # first\nheap\n",
        )
        .unwrap();
        let files = read(dir.path()).unwrap();
        let views = &files[&(HASH.to_owned(), "compute")].views;
        assert!(views.heap);
        assert_eq!(
            views.roots,
            [View {
                register,
                table: 3,
                dword: 8
            }]
        );

        std::fs::write(dxil.with_extension("views"), [0xff]).unwrap();
        assert!(read(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn rejects_invalid_and_unsupported_view_declarations() {
        for text in [
            "",
            "0 1",
            "0 1 4",
            "0 256 8",
            "0 3 4294967296",
            "12 3 0",
            "0 3 8\n0 4 16",
            "0 3 8\nheap\nheap",
            "0 3 8 positions",
            "heap",
        ] {
            assert!(parse_views(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn installs_views_only_when_the_whole_replacement_is_valid() {
        let register = SLOT_TLAS_BASE;
        let slot = u32::from(register);
        let mut files = files_of(&[[4, ROOT_CBV_SPACE, slot, slot, KIND_STRUCTURE]]);
        let key = (HASH.to_owned(), "compute");
        files.get_mut(&key).unwrap().views = parse_views("0 3 8").unwrap();

        let mut h = host();
        assert!(!apply_from(&files, HASH, "compute", &mut h, || true));
        assert_eq!(h, host());

        h.user_data.push(UserData {
            index: 1,
            slot: 3,
            root: RootType::Table,
            dword: 0,
        });
        let before = h.clone();
        assert!(!apply_from(&files, HASH, "compute", &mut h, || false));
        assert_eq!(h, before);
        assert!(apply_from(&files, HASH, "compute", &mut h, || true));
        assert!(apply_from(&files, HASH, "compute", &mut h, || true));
        assert_eq!(h.root_srvs, [register]);
        assert_eq!(h.ray_queries.tlas_srvs, [(register, 3, 8)]);
        assert_eq!(h.dxil, files[&key].bytes);

        files.get_mut(&key).unwrap().views = parse_views("0 3 16").unwrap();
        let after = h.clone();
        assert!(!apply_from(&files, HASH, "compute", &mut h, || true));
        assert_eq!(h, after);

        let file = files.get_mut(&key).unwrap();
        file.bindings.push(Binding {
            kind: 7,
            space: ROOT_CBV_SPACE,
            lower: 5,
            upper: 5,
            structure: false,
        });
        h = before.clone();
        assert!(!apply_from(&files, HASH, "compute", &mut h, || true));
        assert_eq!(h, before);
    }

    #[test]
    fn a_replacement_binding_part_of_the_translation_is_used() {
        // u4 space1 and the user data b0 space0.
        let files = files_of(&[[7, 1, 4, 4, 11], [2, 0, 0, 0, 13]]);
        let mut h = host();
        assert!(apply_from(&files, HASH, "compute", &mut h, || false));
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
            assert!(
                !apply_from(&files, HASH, "compute", &mut h, || false),
                "{records:?}"
            );
            assert_eq!(h, host());
        }
    }

    #[test]
    fn other_programs_keep_their_translation() {
        let files = files_of(&[[7, 1, 4, 4, 11]]);
        let mut h = host();
        assert!(!apply_from(
            &files,
            "0123456789abcdef",
            "compute",
            &mut h,
            || false
        ));
        assert!(!apply_from(&files, HASH, "pixel", &mut h, || false));
        assert!(!apply_from(&Files::default(), HASH, "compute", &mut h, || {
            false
        }));
        assert_eq!(h, host());
    }

    #[test]
    fn a_structure_binds_only_at_a_structure_slot() {
        let mut h = host();
        h.root_srvs = vec![SLOT_TLAS_BASE, 3];
        let srv = |lower, structure| Binding {
            kind: 4,
            space: ROOT_CBV_SPACE,
            lower,
            upper: lower,
            structure,
        };
        let structure = |lower| srv(lower, true);
        let raw = |lower| srv(lower, false);
        let tlas = u32::from(SLOT_TLAS_BASE);
        assert!(declared(&h, &[], &structure(tlas), tlas));
        assert!(!declared(&h, &[], &raw(tlas), tlas));
        assert!(declared(&h, &[], &raw(3), 3));
        assert!(!declared(&h, &[], &structure(3), 3));
    }
}
