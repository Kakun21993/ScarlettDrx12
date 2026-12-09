//! (ported) Does our live translation match the port source's replacement shader, program by program?
//!
//! For each program hash: the console program is translated (with `DARNER_PORTED_SHADERS=1`, which
//! the test sets when it is not set), the port source's hand-made replacement is taken as compiled DXIL, and
//! both run on the host GPU (WARP with `DARNER_WARP=1`) against one binding interface and the
//! same seeded inputs; every UAV they can write is read back and compared, integers exactly and
//! floats within `PORTED_MATCH_ULP` units in the last place. The translation runs twice: elements
//! that differ between its own two runs (atomics, order) are left out of the comparison.
//!
//! Ignored by default; it returns at once without its folders:
//! - `PORTED_MATCH_CONSOLE`: folders (a path list) of console programs, `<hash>.<stage>.cdxil`;
//! - `PORTED_MATCH_DXIL`: the folder of the port source's replacements compiled with Darner's register layout
//!   (`<hash>.<stage>.dxil`, 1,000,000-slot heap variant, with their `.views` beside them);
//! - `PORTED_MATCH_HASHES`: `<hash>[.<stage>]` separated by commas or spaces; empty or `all`: every
//!   replacement in `PORTED_MATCH_DXIL` whose console program is found;
//! - optional: `PORTED_MATCH_RESULTS` (a markdown report written there), `PORTED_MATCH_GROUPS`
//!   (`x,y,z`, default `8,8,1`), `PORTED_MATCH_SEED` (default 1), `PORTED_MATCH_ULP` (default 4),
//!   `PORTED_MATCH_BUFFER_KIB` (each synthetic buffer, default 2048), `PORTED_MATCH_TEXTURE` (side of
//!   the synthetic textures, default 64), `PORTED_MATCH_DUMP` (a folder for both disassemblies).
//!
//! Run: `cargo test -p darner-shader --lib ported_match -- --ignored --nocapture` with the
//! variables set. Nothing of the title's is kept in the repository: the programs and the
//! replacements stay in the folders named.
//!
//! The interface. The translation's: its user data (root constants `b0 space0`), immediate
//! samplers, root views; plus what the port source's container binds that the translation does not (its
//! table lists `t251`, its structure views `t242+k` from its `.views`, the stride and shift
//! tables): the union is declared so both containers make a pipeline, and the report names each
//! binding only one side has. How the two interfaces are made to agree:
//! - a view table's dword is `32 * first slot` and the port source's table list `t251` is the identity
//!   (dword i holds i), so the port source's `list[(ud + b) >> 5]` and Darner's `(ud + b) >> 5` (Darner
//!   reads tables as heap ranges) name the same slot;
//! - every user-data dword the host computes (`Other`) is 0: group base 0, view addresses 0, root
//!   view bias 0. So the two numberings of those dwords (the port source's translator numbers them otherwise)
//!   read the same; user data the port source declares past the translation's reads 0;
//! - shifts (`t253`) and view start remainders are 0; strides (`t252`, `t255`) are those of the
//!   views made;
//! - the heap has 1,000,000 slots, null slot 999,999 and title limit 606,782 (the port source's layout), set
//!   for the translator too;
//! - the structure view at (root parameter, dword) is one synthetic top level for both sides
//!   (Darner's lifted queries at `t230+`, the port source's at `t242+k`): two instances of boxes around the
//!   unit cube, the outer opaque, the inner not; positions (`u242+k`, `u254`) describe them.
//!
//! The heap. Each container's DXIL is disassembled (`dxc -dumpbin`) and its handles from the heap
//! are evaluated with the inputs above (user data, table lists, root data): each slot found gets
//! a view of the kind and format its annotation says (a UAV where either side writes it), seeded;
//! every other slot is a null raw buffer view. Slots whose index comes from data the evaluation
//! does not follow (heap memory, phis) are counted as unresolved: they read the null view.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use super::host::Host;
use super::{HostShader, RootType};

/// The port source's heap layout (`view_heap_layout.hlsli` at 1,000,000 slots).
const HEAP_SLOTS: u32 = 1_000_000;
const NULL_SLOT: u32 = HEAP_SLOTS - 1;
const TITLE_LIMIT: u32 = NULL_SLOT - 1 - (1 << 17) - (1 << 18);
/// Dwords of the per-slot tables (`t251`, `t252`, `t253`, `t255`).
const SLOT_TABLE_DWORDS: usize = 1 << 21;
/// Darner's root views of its own (space1).
const T_TABLES: u32 = 251;
const T_TABLE_STRIDES: u32 = 252;
const T_SHIFTS: u32 = 253;
const T_MEMORY: u32 = 254;
const T_STRIDES: u32 = 255;
const T_VIEW_ADDRESSES: u32 = 250;
const RTAS_FIRST: u32 = 230;
const RTAS_LAST: u32 = 245;
const U_POOL: u32 = 254;
/// The first heap slot of the first view table; table k begins `TABLE_SPAN * k` later.
const TABLE_BASE: u32 = 1024;
const TABLE_SPAN: u32 = 4096;

struct Config {
    consoles: Vec<PathBuf>,
    dxil: PathBuf,
    hashes: Vec<String>,
    results: Option<PathBuf>,
    dump: Option<PathBuf>,
    groups: [u32; 3],
    seed: u64,
    ulp: u32,
    buffer_bytes: u32,
    texture: u32,
    dxc: PathBuf,
}

fn config() -> Result<Config, String> {
    let dirs = |name: &str| -> Vec<PathBuf> {
        std::env::var_os(name).map(|v| std::env::split_paths(&v).filter(|p| p.is_dir()).collect()).unwrap_or_default()
    };
    let consoles = dirs("PORTED_MATCH_CONSOLE");
    let dxil = dirs("PORTED_MATCH_DXIL").into_iter().next();
    let (false, Some(dxil)) = (consoles.is_empty(), dxil) else {
        return Err("PORTED_MATCH_CONSOLE or PORTED_MATCH_DXIL not set or not a folder".into());
    };
    let num = |name: &str, default: u64| -> u64 {
        std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
    };
    let groups = std::env::var("PORTED_MATCH_GROUPS").ok().map_or([8, 8, 1], |v| {
        let mut g = [1u32; 3];
        for (i, n) in v.split(',').take(3).enumerate() {
            g[i] = n.trim().parse().unwrap_or(1).max(1);
        }
        g
    });
    let listed = std::env::var("PORTED_MATCH_HASHES").unwrap_or_default();
    let mut hashes: Vec<String> = listed
        .split([',', ' ', ';', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all")
        .map(str::to_owned)
        .collect();
    if hashes.is_empty() {
        let mut all: Vec<String> = std::fs::read_dir(&dxil)
            .map_err(|e| e.to_string())?
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.strip_suffix(".dxil").map(str::to_owned))
            .filter(|name| consoles.iter().any(|d| d.join(format!("{name}.cdxil")).exists()))
            .collect();
        all.sort();
        hashes = all;
    }
    let dxc = match std::env::var_os("DARNER_PC_DXC") {
        Some(p) => PathBuf::from(p),
        None => {
            // the newest Windows SDK's (as apps/darner/build.rs finds it)
            let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
            let mut found: Vec<PathBuf> = std::fs::read_dir(kits)
                .into_iter()
                .flatten()
                .flatten()
                .map(|v| v.path().join("x64").join("dxc.exe"))
                .filter(|p| p.is_file())
                .collect();
            found.sort();
            found.pop().ok_or("no dxc: set DARNER_PC_DXC")?
        }
    };
    if !dxc.exists() {
        return Err(format!("no dxc at {}", dxc.display()));
    }
    Ok(Config {
        consoles,
        dxil,
        hashes,
        results: std::env::var_os("PORTED_MATCH_RESULTS").map(PathBuf::from),
        dump: std::env::var_os("PORTED_MATCH_DUMP").map(PathBuf::from),
        groups,
        seed: num("PORTED_MATCH_SEED", 1),
        ulp: num("PORTED_MATCH_ULP", 4) as u32,
        buffer_bytes: (num("PORTED_MATCH_BUFFER_KIB", 2048) as u32).clamp(4, 1 << 20) * 1024,
        texture: (num("PORTED_MATCH_TEXTURE", 64) as u32).clamp(4, 4096),
        dxc,
    })
}

// ---------------------------------------------------------------------------------------------
// Seeded data

fn mix(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

thread_local! {
    /// Buffer and constant data all small integers 0 to 15 (the default). `PORTED_MATCH_DATA=mixed`
    /// makes half of them floats in [0, 1) instead; but a float's bits read as a count (about
    /// 2^30) hang a loop that has no cap (the port source's have none; the translation's do), and the
    /// timeout detection that follows resets the card for every process on it.
    static SMALL: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Dword `i` of the data named `what`: a small integer, or (mixed data) half the time a float in [0, 1).
fn word(seed: u64, what: u64, i: u64) -> u32 {
    let h = mix(seed ^ mix(what ^ mix(i)));
    if h & 1 == 0 || SMALL.get() { ((h >> 8) & 15) as u32 } else { float01(h) }
}

fn float01(h: u64) -> u32 {
    ((h >> 40) as f32 / (1u64 << 24) as f32).to_bits()
}

fn words(seed: u64, what: u64, n: usize) -> Vec<u32> {
    (0..n as u64).map(|i| word(seed, what, i)).collect()
}

// ---------------------------------------------------------------------------------------------
// The DXIL as text, and what its heap handles name

/// A binding `ResBind { lo, hi, space, class }`: class 0 SRV, 1 UAV, 2 CBV, 3 sampler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Bind {
    class: u8,
    space: u32,
    lo: u32,
}

#[derive(Debug, Clone)]
enum Val {
    I(u32),
    Agg(Vec<Option<u32>>),
    Bound(Bind, Option<(u32, u32)>),
    Heap(Option<u32>, bool),
    Unknown,
}

/// What a container's code binds and takes from the heap.
#[derive(Debug, Default)]
struct Uses {
    binds: BTreeSet<Bind>,
    /// Bytes of `b0 space0`.
    user_bytes: u32,
    /// Heap slot: the resource properties of each handle made of it.
    heap: BTreeMap<u32, BTreeSet<(u32, u32)>>,
    /// Heap handles (views) whose index the evaluation did not find.
    unresolved: u32,
    /// Handles in all.
    handles: u32,
    /// `[numthreads]`.
    threads: Option<[u32; 3]>,
}

/// The inputs the evaluation knows: user data, and root views' contents by register.
struct Known<'a> {
    user: &'a [u32],
    root: &'a HashMap<Bind, Vec<u32>>,
}

impl Known<'_> {
    fn dword(&self, b: Bind, i: u32) -> Option<u32> {
        if b == (Bind { class: 2, space: 0, lo: 0 }) {
            return Some(self.user.get(i as usize).copied().unwrap_or(0));
        }
        if b.space == 1 && b.class == 0 {
            match b.lo {
                T_TABLES => return Some(i),
                T_SHIFTS => return Some(0),
                _ => {}
            }
        }
        self.root.get(&b).map(|d| d.get(i as usize).copied().unwrap_or(0))
    }
}

fn disassemble(dxc: &Path, dxil: &[u8], tag: &str) -> Result<String, String> {
    let dir = std::env::temp_dir().join(format!("ported-match-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(format!("{tag}.dxil"));
    std::fs::write(&file, dxil).map_err(|e| e.to_string())?;
    let out = std::process::Command::new(dxc).arg("-dumpbin").arg(&file).output().map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&file);
    if !out.status.success() {
        return Err(format!("dxc -dumpbin: {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Splits call arguments at top-level commas.
fn split_args(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut start) = (0i32, 0);
    for (i, c) in s.char_indices() {
        match c {
            '{' | '(' | '[' | '<' => depth += 1,
            '}' | ')' | ']' | '>' => depth -= 1,
            ',' if depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    if !s[start..].trim().is_empty() {
        out.push(s[start..].trim());
    }
    out
}

/// The integers in `{ i32 a, i32 b, ... }`.
fn brace_ints(s: &str) -> Vec<i64> {
    let (Some(a), Some(b)) = (s.find('{'), s.rfind('}')) else { return Vec::new() };
    split_args(&s[a + 1..b]).iter().filter_map(|t| t.split_whitespace().last()?.parse().ok()).collect()
}

fn constant(t: &str) -> Option<u32> {
    if t == "true" {
        return Some(1);
    }
    if t == "false" || t == "zeroinitializer" {
        return Some(0);
    }
    if let Some(hex) = t.strip_prefix("0x") {
        // a float constant as LLVM prints it: the double's bits
        return u64::from_str_radix(hex, 16).ok().map(|b| (f64::from_bits(b) as f32).to_bits());
    }
    if let Ok(v) = t.parse::<i64>() {
        return Some(v as u32);
    }
    if t.contains(['.', 'e']) {
        return t.parse::<f64>().ok().map(|f| (f as f32).to_bits());
    }
    None
}

fn eval_text(text: &str, known: &Known) -> Uses {
    let mut uses = Uses::default();
    let mut env: HashMap<&str, Val> = HashMap::new();
    let mut in_main = false;
    for raw in text.lines() {
        if raw.starts_with("define void @main") {
            in_main = true;
            continue;
        }
        if !in_main {
            continue;
        }
        if raw.starts_with('}') {
            break;
        }
        let line = match raw.find("  ;") {
            Some(i) => &raw[..i],
            None => raw,
        }
        .trim();
        let Some((name, rhs)) = line.split_once(" = ") else { continue };
        if !name.starts_with('%') {
            continue;
        }
        let get = |env: &HashMap<&str, Val>, tok: &str| -> Option<u32> {
            let tok = tok.split_whitespace().last()?;
            if tok.starts_with('%') {
                match env.get(tok) {
                    Some(Val::I(v)) => Some(*v),
                    _ => None,
                }
            } else {
                constant(tok)
            }
        };
        let val = if let Some(call) = rhs.strip_prefix("call ").or_else(|| rhs.strip_prefix("tail call ")) {
            let Some(at) = call.find(" @") else { continue };
            let after = &call[at + 2..];
            let Some(paren) = after.find('(') else { continue };
            let func = &after[..paren];
            let args = split_args(&after[paren + 1..after.rfind(')').unwrap_or(after.len())]);
            let handle = |env: &HashMap<&str, Val>, i: usize| -> Option<Val> {
                env.get(args.get(i)?.split_whitespace().last()?).cloned()
            };
            if func.starts_with("dx.op.createHandleFromBinding") {
                let b = brace_ints(args.get(1).copied().unwrap_or(""));
                if b.len() == 4 {
                    let bind = Bind { class: b[3] as u8, space: b[2] as u32, lo: b[0] as u32 };
                    uses.binds.insert(bind);
                    Val::Bound(bind, None)
                } else {
                    Val::Unknown
                }
            } else if func.starts_with("dx.op.createHandleFromHeap") {
                let index = args.get(1).and_then(|a| get(&env, a));
                let sampler = args.get(2).is_some_and(|a| a.ends_with("true"));
                Val::Heap(index, sampler)
            } else if func.starts_with("dx.op.annotateHandle") {
                let props = brace_ints(args.get(2).copied().unwrap_or(""));
                let props = (props.first().copied().unwrap_or(0) as u32, props.get(1).copied().unwrap_or(0) as u32);
                match handle(&env, 1) {
                    Some(Val::Bound(b, _)) => {
                        if b == (Bind { class: 2, space: 0, lo: 0 }) {
                            uses.user_bytes = uses.user_bytes.max(props.1);
                        }
                        Val::Bound(b, Some(props))
                    }
                    Some(Val::Heap(index, sampler)) => {
                        if !sampler {
                            uses.handles += 1;
                            match index {
                                Some(i) => {
                                    uses.heap.entry(i).or_default().insert(props);
                                }
                                None => uses.unresolved += 1,
                            }
                        }
                        Val::Heap(index, sampler)
                    }
                    _ => Val::Unknown,
                }
            } else if func.starts_with("dx.op.cbufferLoadLegacy") {
                match (handle(&env, 1), args.get(2).and_then(|a| get(&env, a))) {
                    (Some(Val::Bound(b, _)), Some(row)) => {
                        Val::Agg((0..4).map(|k| known.dword(b, row * 4 + k)).collect())
                    }
                    _ => Val::Unknown,
                }
            } else if func.starts_with("dx.op.rawBufferLoad") || func.starts_with("dx.op.bufferLoad") {
                let raw = func.starts_with("dx.op.rawBufferLoad");
                match (handle(&env, 1), args.get(2).and_then(|a| get(&env, a))) {
                    (Some(Val::Bound(b, props)), Some(at)) if raw || props.is_some_and(|p| p.0 & 0xff == 11) => {
                        // a raw buffer: `at` is the byte offset
                        let extra = args.get(3).and_then(|a| get(&env, a)).unwrap_or(0);
                        let first = at.wrapping_add(extra) / 4;
                        Val::Agg((0..4).map(|k| known.dword(b, first.wrapping_add(k))).collect())
                    }
                    _ => Val::Unknown,
                }
            } else if func.starts_with("dx.op.binary.i32") {
                let op = args.first().and_then(|a| get(&env, a));
                match (op, args.get(1).and_then(|a| get(&env, a)), args.get(2).and_then(|a| get(&env, a))) {
                    (Some(39), Some(a), Some(b)) => Val::I(a.max(b)),
                    (Some(40), Some(a), Some(b)) => Val::I(a.min(b)),
                    (Some(37), Some(a), Some(b)) => Val::I((a as i32).max(b as i32) as u32),
                    (Some(38), Some(a), Some(b)) => Val::I((a as i32).min(b as i32) as u32),
                    _ => Val::Unknown,
                }
            } else {
                Val::Unknown
            }
        } else {
            let mut toks = rhs.split_whitespace();
            let op = toks.next().unwrap_or("");
            let rest = rhs[op.len()..].trim();
            match op {
                "add" | "sub" | "mul" | "shl" | "lshr" | "ashr" | "and" | "or" | "xor" | "udiv" | "urem" => {
                    let rest = rest.trim_start_matches("nuw ").trim_start_matches("nsw ").trim_start_matches("exact ");
                    let rest = rest.trim_start_matches("nsw ");
                    let parts = split_args(rest);
                    let (a, b) = (parts.first().and_then(|a| get(&env, a)), parts.get(1).and_then(|b| get(&env, b)));
                    match (a, b) {
                        (Some(a), Some(b)) => Val::I(match op {
                            "add" => a.wrapping_add(b),
                            "sub" => a.wrapping_sub(b),
                            "mul" => a.wrapping_mul(b),
                            "shl" => a.wrapping_shl(b),
                            "lshr" => a.wrapping_shr(b),
                            "ashr" => (a as i32).wrapping_shr(b) as u32,
                            "and" => a & b,
                            "or" => a | b,
                            "xor" => a ^ b,
                            "udiv" => a.checked_div(b).unwrap_or(0),
                            _ => a.checked_rem(b).unwrap_or(0),
                        }),
                        _ => Val::Unknown,
                    }
                }
                "icmp" => {
                    let pred = toks.next().unwrap_or("");
                    let parts = split_args(rest[pred.len()..].trim());
                    match (parts.first().and_then(|a| get(&env, a)), parts.get(1).and_then(|b| get(&env, b))) {
                        (Some(a), Some(b)) => {
                            let (sa, sb) = (a as i32, b as i32);
                            Val::I(u32::from(match pred {
                                "eq" => a == b,
                                "ne" => a != b,
                                "ult" => a < b,
                                "ule" => a <= b,
                                "ugt" => a > b,
                                "uge" => a >= b,
                                "slt" => sa < sb,
                                "sle" => sa <= sb,
                                "sgt" => sa > sb,
                                _ => sa >= sb,
                            }))
                        }
                        _ => Val::Unknown,
                    }
                }
                "select" => {
                    let parts = split_args(rest);
                    match parts.first().and_then(|c| get(&env, c)) {
                        Some(c) => {
                            let pick = if c & 1 != 0 { parts.get(1) } else { parts.get(2) };
                            match pick {
                                Some(p) => {
                                    let tok = p.split_whitespace().last().unwrap_or("");
                                    match env.get(tok) {
                                        Some(v) => v.clone(),
                                        None => constant(tok).map_or(Val::Unknown, Val::I),
                                    }
                                }
                                None => Val::Unknown,
                            }
                        }
                        None => Val::Unknown,
                    }
                }
                "bitcast" | "zext" | "sext" | "trunc" => {
                    let src = rest.split(" to ").next().unwrap_or("");
                    let to = rest.split(" to ").nth(1).unwrap_or("").trim();
                    match get(&env, src) {
                        Some(v) => Val::I(match (op, to) {
                            ("trunc", "i1") => v & 1,
                            ("trunc", "i8") => v & 0xff,
                            ("trunc", "i16") => v & 0xffff,
                            ("sext", _) if src.starts_with("i1 ") => if v & 1 != 0 { u32::MAX } else { 0 },
                            ("sext", _) if src.starts_with("i16 ") => v as u16 as i16 as i32 as u32,
                            ("sext", _) if src.starts_with("i8 ") => v as u8 as i8 as i32 as u32,
                            _ => v,
                        }),
                        None => Val::Unknown,
                    }
                }
                "extractvalue" => {
                    let parts = split_args(rest);
                    let src = parts.first().and_then(|s| s.split_whitespace().last()).unwrap_or("");
                    let k: usize = parts.get(1).and_then(|k| k.trim().parse().ok()).unwrap_or(usize::MAX);
                    match env.get(src) {
                        Some(Val::Agg(v)) => v.get(k).copied().flatten().map_or(Val::Unknown, Val::I),
                        _ => Val::Unknown,
                    }
                }
                _ => Val::Unknown,
            }
        };
        env.insert(name, val);
    }
    // [numthreads] from the entry properties: `!{i32 4, !N}` names `!N = !{i32 x, i32 y, i32 z}`
    for line in text.lines() {
        if let Some(i) = line.find("i32 4, !") {
            let id = line[i + 8..].split(|c: char| !c.is_ascii_digit()).next().unwrap_or("");
            let key = format!("!{id} = !{{");
            if let Some(def) = text.lines().find(|l| l.starts_with(&key)) {
                let n: Vec<u32> = def[key.len()..]
                    .trim_end_matches('}')
                    .split(',')
                    .filter_map(|t| t.split_whitespace().last()?.parse().ok())
                    .collect();
                if n.len() == 3 {
                    uses.threads = Some([n[0], n[1], n[2]]);
                }
            }
            break;
        }
    }
    uses
}

// ---------------------------------------------------------------------------------------------
// The interface both run against

/// A structure view (`.views` line, or a lifted query of the translation): the root SRV it is
/// bound at and the (root parameter, dword) of the title's view it stands for.
#[derive(Debug, Clone, Copy)]
struct StructureView {
    register: u32,
    slot: u8,
    dword: u32,
    positions: bool,
}

#[derive(Debug, Default)]
struct PortedViews {
    views: Vec<StructureView>,
    heap: bool,
}

fn read_views(path: &Path) -> PortedViews {
    let mut out = PortedViews::default();
    let Ok(text) = std::fs::read_to_string(path) else { return out };
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line == "heap" {
            out.heap = true;
            continue;
        }
        let w: Vec<&str> = line.split_whitespace().collect();
        if w.len() >= 3
            && let (Ok(k), Ok(slot), Ok(dword)) = (w[0].parse::<u32>(), w[1].parse::<u8>(), w[2].parse::<u32>())
        {
            out.views.push(StructureView {
                register: u32::from(super::sites::SLOT_RTAS) + k,
                slot,
                dword,
                positions: w.get(3) == Some(&"positions"),
            });
        }
    }
    out
}

/// A view made in a heap slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotView {
    /// A buffer: kind (10 typed, 11 raw, 12 structured, 13 constants), UAV, props word 1.
    Buffer { kind: u32, uav: bool, props1: u32 },
    /// A texture: DXIL resource kind 1 to 9, UAV, props word 1 (component type and count).
    Texture { kind: u32, uav: bool, props1: u32 },
    Structure,
}

impl SlotView {
    fn of(uses: &BTreeSet<(u32, u32)>) -> (Self, bool) {
        let uav = uses.iter().any(|p| p.0 & 0x1000 != 0);
        let kinds: BTreeSet<u32> = uses.iter().map(|p| p.0 & 0xff).collect();
        let conflict = kinds.len() > 1 || uses.iter().map(|p| p.1).collect::<BTreeSet<_>>().len() > 1;
        // the written view's properties first, else the first read's
        let (p0, p1) = uses.iter().copied().find(|p| p.0 & 0x1000 != 0).unwrap_or(*uses.iter().next().unwrap());
        let kind = p0 & 0xff;
        let view = match kind {
            16 => SlotView::Structure,
            1..=9 => SlotView::Texture { kind, uav, props1: p1 },
            _ => SlotView::Buffer { kind, uav: uav && kind != 13, props1: p1 },
        };
        (view, conflict)
    }

    /// The stride table's dword for it.
    fn stride(&self) -> u32 {
        match *self {
            SlotView::Buffer { kind: 10, props1, .. } => {
                let (format, bytes) = typed_format(props1);
                let integer = matches!(format, DXGI_FORMAT_R32_UINT | DXGI_FORMAT_R32G32_UINT | DXGI_FORMAT_R32G32B32A32_UINT);
                let signed = matches!(format, DXGI_FORMAT_R32_SINT | DXGI_FORMAT_R32G32_SINT | DXGI_FORMAT_R32G32B32A32_SINT);
                bytes | if integer || signed { super::VIEW_INTEGER } else { 0 } | if signed { super::VIEW_SIGNED } else { 0 }
            }
            SlotView::Buffer { kind: 12, props1, .. } => props1.max(4),
            SlotView::Buffer { kind: 13, .. } => 16,
            SlotView::Buffer { .. } => 4,
            _ => 0,
        }
    }
}

/// The format of a typed view from its properties' component type and count; bytes per element.
fn typed_format(props1: u32) -> (DXGI_FORMAT, u32) {
    let ty = props1 & 0xff;
    let count = ((props1 >> 8) & 0xff).clamp(1, 4);
    let pick = |f: [DXGI_FORMAT; 3]| match count {
        1 => (f[0], 4),
        2 => (f[1], 8),
        _ => (f[2], 16),
    };
    match ty {
        2 | 4 | 6 => pick([DXGI_FORMAT_R32_SINT, DXGI_FORMAT_R32G32_SINT, DXGI_FORMAT_R32G32B32A32_SINT]),
        1 | 3 | 5 | 7 => pick([DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32G32_UINT, DXGI_FORMAT_R32G32B32A32_UINT]),
        _ => pick([DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32G32_FLOAT, DXGI_FORMAT_R32G32B32A32_FLOAT]),
    }
}

fn is_float_format(f: DXGI_FORMAT) -> bool {
    matches!(f, DXGI_FORMAT_R32_FLOAT | DXGI_FORMAT_R32G32_FLOAT | DXGI_FORMAT_R32G32B32A32_FLOAT)
}

/// Everything both programs run against.
struct Setup {
    /// The union interface: the translation's, with the bindings the port source adds.
    iface: HostShader,
    user: Vec<u32>,
    /// Root views' data by register (title root views and our tables).
    root: HashMap<Bind, Vec<u32>>,
    /// The heap's views as the translation's run and the port source's run make them.
    heaps: [BTreeMap<u32, SlotView>; 2],
    /// Slots either side writes: read back after both runs.
    written: BTreeSet<u32>,
    /// Structure views by root SRV register.
    structures: Vec<StructureView>,
    notes: Vec<String>,
}

fn setup(cfg: &Config, t: &HostShader, ported_views: &PortedViews, darner: &Uses, ported: &Uses) -> Setup {
    let mut notes = Vec::new();
    let mut iface = t.clone();
    // user data: the translation's dwords; the port source's cbuffer may be larger (zeros there)
    let ported_dwords = ported.user_bytes.div_ceil(4);
    let darner_dwords = darner.user_bytes.div_ceil(4).max(t.user_data_dwords());
    if ported_dwords > darner_dwords {
        notes.push(format!("the port source's user data is {ported_dwords} dwords, the translation's {darner_dwords}: the rest reads 0"));
    }
    let dwords = ported_dwords.max(darner_dwords).max(1).next_multiple_of(4);
    let mut user = vec![0u32; dwords as usize];
    let mut tables: Vec<(u8, u32)> = Vec::new();
    for u in &t.user_data {
        let v = match u.root {
            RootType::Table => {
                let k = match tables.iter().position(|&(s, _)| s == u.slot) {
                    Some(k) => k,
                    None => {
                        tables.push((u.slot, 0));
                        tables.len() - 1
                    }
                };
                32 * (TABLE_BASE + TABLE_SPAN * k as u32)
            }
            RootType::Constants => word(cfg.seed, 0x5553_4552 ^ u64::from(u.slot) << 16, u64::from(u.dword)),
            _ => 0,
        };
        if let Some(d) = user.get_mut(u.index as usize) {
            *d = v;
        }
    }
    if iface.user_data_dwords() < dwords {
        iface.user_data.push(super::UserData { index: dwords - 1, slot: 0, root: RootType::Other(0xffff), dword: 0 });
    }
    // structure views: the translation's lifted queries and the port source's declared ones
    let mut structures: Vec<StructureView> = t
        .ray_queries
        .tlas_srvs
        .iter()
        .map(|&(register, slot, dword)| StructureView { register: u32::from(register), slot, dword, positions: false })
        .collect();
    structures.extend(ported_views.views.iter().copied());
    // bindings in space1 either side makes
    let add = |list: &mut Vec<u8>, r: u32| {
        if r < 256 && !list.contains(&(r as u8)) {
            list.push(r as u8);
        }
    };
    for b in darner.binds.iter().chain(ported.binds.iter()).filter(|b| b.space == 1) {
        match b.class {
            0 => add(&mut iface.root_srvs, b.lo),
            1 => add(&mut iface.root_uavs, b.lo),
            2 => add(&mut iface.root_cbvs, b.lo),
            _ => {}
        }
    }
    for side in [("translation", darner, ported), ("port source", ported, darner)] {
        let only: Vec<String> = side
            .1
            .binds
            .iter()
            .filter(|b| b.space == 1 && !side.2.binds.contains(b))
            .map(|b| format!("{}{}", ['t', 'u', 'b', 's'][usize::from(b.class.min(3))], b.lo))
            .collect();
        if !only.is_empty() {
            notes.push(format!("only the {} binds {}", side.0, only.join(" ")));
        }
    }
    // the heap: the views both sides take from it
    let mut uses: BTreeMap<u32, BTreeSet<(u32, u32)>> = darner.heap.clone();
    for (slot, p) in &ported.heap {
        uses.entry(*slot).or_default().extend(p.iter().copied());
    }
    // each side's view of a slot is its own handle's (else the other side's); the data are the same
    let mut heaps = [BTreeMap::new(), BTreeMap::new()];
    let mut differ = Vec::new();
    let mut shared = Vec::new();
    let mut written = BTreeSet::new();
    for (slot, p) in &uses {
        if *slot >= NULL_SLOT {
            continue;
        }
        if p.iter().any(|q| q.0 & 0x1000 != 0) {
            written.insert(*slot);
        }
        let mut made = [None, None];
        for (k, (own, other)) in [(darner, ported), (ported, darner)].into_iter().enumerate() {
            let props = own.heap.get(slot).or_else(|| other.heap.get(slot)).unwrap();
            let (view, conflict) = SlotView::of(props);
            if conflict {
                notes.push(format!("slot {slot} taken by the {} as views of more than one kind: {props:?}", ["translation", "port source"][k]));
            }
            made[k] = Some(view);
            heaps[k].insert(*slot, view);
        }
        if made[0] != made[1] {
            // a texture or typed buffer the sides view in different formats: one format for both
            // (the console's resource has one), from both sides' uses (the written view's first),
            // so both runs lay the data out alike and a dword compared is the same texel or
            // element on either side
            let typed = |v: Option<SlotView>| matches!(v, Some(SlotView::Texture { .. } | SlotView::Buffer { kind: 10, .. }));
            let (view, _) = SlotView::of(p);
            if typed(made[0]) && typed(made[1]) && typed(Some(view)) {
                shared.push(format!("{slot}: {} / {} -> {}", kind_name(made[0].unwrap()), kind_name(made[1].unwrap()), kind_name(view)));
                heaps[0].insert(*slot, view);
                heaps[1].insert(*slot, view);
                continue;
            }
            differ.push(format!("{slot}: {} / {}", kind_name(made[0].unwrap()), kind_name(made[1].unwrap())));
        }
    }
    if !shared.is_empty() {
        notes.push(format!("slots viewed in one format for both sides (translation's own / the port source's own -> the one made): {}", shared.join(", ")));
    }
    if !differ.is_empty() {
        notes.push(format!("slots each side views otherwise (translation / the port source; each run gets its own view of the same data): {}", differ.join(", ")));
    }
    let heap = heaps[0].clone();
    // root views' data
    let mut root = HashMap::new();
    let n = cfg.buffer_bytes as usize / 4;
    for &r in &iface.root_cbvs {
        root.insert(Bind { class: 2, space: 1, lo: u32::from(r) }, words(cfg.seed, 0x4342_0000 | u64::from(r), 16384));
    }
    for &r in &iface.root_srvs {
        let r = u32::from(r);
        let data = match r {
            T_TABLES => (0..SLOT_TABLE_DWORDS as u32).collect(),
            T_TABLE_STRIDES | T_STRIDES => {
                let mut d = vec![0u32; SLOT_TABLE_DWORDS];
                for (slot, view) in &heap {
                    d[*slot as usize] = view.stride();
                }
                d
            }
            T_SHIFTS | T_VIEW_ADDRESSES => vec![0; SLOT_TABLE_DWORDS],
            T_MEMORY => vec![0; super::MEMORY_PAGES as usize * 2],
            RTAS_FIRST..=RTAS_LAST => continue,
            _ => words(cfg.seed, 0x5352_0000 | u64::from(r), n),
        };
        root.insert(Bind { class: 0, space: 1, lo: r }, data);
    }
    Setup { iface, user, root, heaps, written, structures, notes }
}

// ---------------------------------------------------------------------------------------------
// The GPU side

fn err(e: windows::core::Error) -> String {
    e.message().to_string()
}

/// A root signature for the union interface: user data at parameter 0, the root views after it
/// (their parameter numbers returned), the translation's immediate samplers, heaps directly indexed.
/// `min_samplers`: immediate samplers to declare at least (the port source may name more than the translation
/// keeps; those past the translation's get a plain point, wrap sampler).
fn root_signature(
    dev: &ID3D12Device,
    s: &HostShader,
    min_samplers: u32,
) -> Result<(ID3D12RootSignature, Vec<(u8, u8, u32)>), String> {
    let mut params = vec![D3D12_ROOT_PARAMETER1 {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            Constants: D3D12_ROOT_CONSTANTS {
                ShaderRegister: 0,
                RegisterSpace: super::USER_DATA_SPACE,
                Num32BitValues: s.user_data_dwords().max(1),
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    }];
    // (class, register, parameter)
    let mut views: Vec<(u8, u8)> = s
        .root_cbvs
        .iter()
        .map(|&r| (2, r))
        .chain(s.root_srvs.iter().map(|&r| (0, r)))
        .chain(s.root_uavs.iter().map(|&r| (1, r)))
        .collect();
    views.sort_unstable();
    views.dedup();
    let mut at = Vec::new();
    for (class, r) in views {
        at.push((class, r, params.len() as u32));
        params.push(D3D12_ROOT_PARAMETER1 {
            ParameterType: match class {
                0 => D3D12_ROOT_PARAMETER_TYPE_SRV,
                1 => D3D12_ROOT_PARAMETER_TYPE_UAV,
                _ => D3D12_ROOT_PARAMETER_TYPE_CBV,
            },
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                    ShaderRegister: u32::from(r),
                    RegisterSpace: super::ROOT_CBV_SPACE,
                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        });
    }
    let samplers: Vec<D3D12_STATIC_SAMPLER_DESC> = s
        .static_samplers
        .iter()
        .enumerate()
        .map(|(n, d)| {
            let [u, v, w] = d.address.map(|a| D3D12_TEXTURE_ADDRESS_MODE(a as i32));
            D3D12_STATIC_SAMPLER_DESC {
                Filter: D3D12_FILTER(d.filter_for_host(false) as i32),
                AddressU: u,
                AddressV: v,
                AddressW: w,
                MipLODBias: d.mip_lod_bias_for_host(),
                MaxAnisotropy: d.max_anisotropy,
                ComparisonFunc: D3D12_COMPARISON_FUNC(d.comparison as i32),
                BorderColor: D3D12_STATIC_BORDER_COLOR(d.border as i32),
                MinLOD: d.min_lod,
                MaxLOD: d.max_lod,
                ShaderRegister: n as u32,
                RegisterSpace: super::SAMPLER_SPACE,
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            }
        })
        .collect();
    let mut samplers = samplers;
    while (samplers.len() as u32) < min_samplers {
        samplers.push(D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            BorderColor: D3D12_STATIC_BORDER_COLOR_TRANSPARENT_BLACK,
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
            ShaderRegister: samplers.len() as u32,
            RegisterSpace: super::SAMPLER_SPACE,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        });
    }
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: samplers.len() as u32,
                pStaticSamplers: samplers.as_ptr(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                    | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
            },
        },
    };
    // SAFETY: the description points at live arrays.
    unsafe {
        let mut blob = None;
        let mut error = None;
        if let Err(e) = D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut error)) {
            let text = error
                .map(|b: windows::Win32::Graphics::Direct3D::ID3DBlob| {
                    String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()))
                        .into_owned()
                })
                .unwrap_or_default();
            return Err(format!("root signature: {} {text}", err(e)));
        }
        let blob: windows::Win32::Graphics::Direct3D::ID3DBlob = blob.ok_or("no root signature blob")?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        let root: ID3D12RootSignature = dev.CreateRootSignature(0, bytes).map_err(err)?;
        Ok((root, at.into_iter().map(|(c, r, p)| (c, r, p)).collect()))
    }
}

fn buffer_desc(bytes: u64, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes.max(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    }
}

fn barrier(r: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer; the barrier never releases it.
                pResource: unsafe { std::mem::transmute_copy(r) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

fn uav_barrier() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }),
        },
    }
}

/// One output read back: its name, its dwords, which of them are floats.
struct Output {
    name: String,
    words: Vec<u32>,
    /// `Some(true)`: floats (a float format); `Some(false)`: integers; `None`: raw bytes (guessed per element).
    float: Option<bool>,
    /// What it held before the dispatch (buffers; None for textures).
    initial: Option<Vec<u32>>,
}

/// A recording context: the device, a list and what must outlive it.
struct Rec<'a> {
    dev: &'a ID3D12Device,
    list: ID3D12GraphicsCommandList,
    keep: Vec<ID3D12Resource>,
}

impl Rec<'_> {
    fn make(&self, heap: D3D12_HEAP_TYPE, desc: &D3D12_RESOURCE_DESC, state: D3D12_RESOURCE_STATES) -> Result<ID3D12Resource, String> {
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: a live device and description.
        unsafe {
            self.dev
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    desc,
                    state,
                    None,
                    &mut r,
                )
                .map_err(err)?;
        }
        r.ok_or_else(|| "no resource".to_owned())
    }

    /// A default-heap buffer holding `data`, left in `state`.
    fn buffer(&mut self, data: &[u32], flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES) -> Result<ID3D12Resource, String> {
        let bytes = (data.len() as u64 * 4).max(256);
        let b = self.make(D3D12_HEAP_TYPE_DEFAULT, &buffer_desc(bytes, flags), D3D12_RESOURCE_STATE_COPY_DEST)?;
        let up = self.upload_bytes(bytemuck(data))?;
        // SAFETY: an open list and live resources, kept until the list has run.
        unsafe {
            self.list.CopyBufferRegion(&b, 0, &up, 0, data.len() as u64 * 4);
            self.list.ResourceBarrier(&[barrier(&b, D3D12_RESOURCE_STATE_COPY_DEST, state)]);
        }
        self.keep.push(up);
        Ok(b)
    }

    fn upload_bytes(&self, data: &[u8]) -> Result<ID3D12Resource, String> {
        let b = self.make(D3D12_HEAP_TYPE_UPLOAD, &buffer_desc(data.len() as u64, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_GENERIC_READ)?;
        // SAFETY: the mapped range is at least `data.len()` bytes.
        unsafe {
            let mut p = std::ptr::null_mut();
            b.Map(0, None, Some(&mut p)).map_err(err)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), p.cast::<u8>(), data.len());
            b.Unmap(0, None);
        }
        Ok(b)
    }
}

fn bytemuck(w: &[u32]) -> &[u8] {
    // SAFETY: u32s viewed as their bytes.
    unsafe { std::slice::from_raw_parts(w.as_ptr().cast::<u8>(), w.len() * 4) }
}

/// The synthetic structures: their top level's address per structure view register, and the
/// positions pool and instance array (for views declared with positions).
struct Structures {
    tlas: u64,
    pool: Vec<u32>,
}

/// Unit-cube boxes, as triangle lists of float3: the outer box from -2 to 3, the inner from 0.25
/// to 0.75 (both windings, so rays from inside hit them either way).
fn box_triangles(lo: f32, hi: f32) -> Vec<[f32; 9]> {
    let c = |i: u32| -> [f32; 3] { [if i & 1 != 0 { hi } else { lo }, if i & 2 != 0 { hi } else { lo }, if i & 4 != 0 { hi } else { lo }] };
    let quads = [[0, 1, 3, 2], [4, 6, 7, 5], [0, 4, 5, 1], [2, 3, 7, 6], [0, 2, 6, 4], [1, 5, 7, 3]];
    let mut out = Vec::new();
    for q in quads {
        for tri in [[q[0], q[1], q[2]], [q[0], q[2], q[3]]] {
            for order in [[0, 1, 2], [0, 2, 1]] {
                let v: Vec<f32> = order.iter().flat_map(|&i| c(tri[i])).collect();
                out.push(v.try_into().unwrap());
            }
        }
    }
    out
}

fn build_structures(rec: &mut Rec) -> Result<Structures, String> {
    let dev5: ID3D12Device5 = rec.dev.cast().map_err(|e| format!("no ID3D12Device5: {}", err(e)))?;
    let list4: ID3D12GraphicsCommandList4 = rec.list.cast().map_err(err)?;
    let boxes = [(box_triangles(-2.0, 3.0), true), (box_triangles(0.25, 0.75), false)];
    let mut blas = Vec::new();
    let as_desc = |bytes: u64| buffer_desc(bytes, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    for (tris, opaque) in &boxes {
        let verts: Vec<f32> = tris.iter().flatten().copied().collect();
        let vb = rec.upload_bytes(bytemuck(&verts.iter().map(|f| f.to_bits()).collect::<Vec<_>>()))?;
        let geom = D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
            Flags: if *opaque { D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE } else { D3D12_RAYTRACING_GEOMETRY_FLAG_NONE },
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                    Transform3x4: 0,
                    IndexFormat: DXGI_FORMAT_UNKNOWN,
                    VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                    IndexCount: 0,
                    VertexCount: (verts.len() / 3) as u32,
                    IndexBuffer: 0,
                    // SAFETY: a live buffer.
                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE { StartAddress: unsafe { vb.GetGPUVirtualAddress() }, StrideInBytes: 12 },
                },
            },
        };
        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
            NumDescs: 1,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { pGeometryDescs: &geom },
        };
        let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: valid inputs and out pointer.
        unsafe { dev5.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
        let dest = rec.make(D3D12_HEAP_TYPE_DEFAULT, &as_desc(info.ResultDataMaxSizeInBytes), D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE)?;
        let scratch = rec.make(D3D12_HEAP_TYPE_DEFAULT, &as_desc(info.ScratchDataSizeInBytes), D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
        // SAFETY: an open list, live resources kept until it has run.
        unsafe {
            list4.BuildRaytracingAccelerationStructure(
                &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                    DestAccelerationStructureData: dest.GetGPUVirtualAddress(),
                    Inputs: inputs,
                    SourceAccelerationStructureData: 0,
                    ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress(),
                },
                None,
            );
            blas.push(dest.GetGPUVirtualAddress());
        }
        rec.keep.extend([vb, dest, scratch]);
    }
    // SAFETY: an open list.
    unsafe { rec.list.ResourceBarrier(&[uav_barrier()]) };
    // two instances, identity transforms, mask 0xff, instance ids 0 and 1
    let mut inst = Vec::new();
    for (i, va) in blas.iter().enumerate() {
        let mut d = [0u32; 16];
        d[0] = 1f32.to_bits();
        d[5] = 1f32.to_bits();
        d[10] = 1f32.to_bits();
        d[12] = i as u32 | 0xff << 24;
        d[13] = 0;
        d[14] = *va as u32;
        d[15] = (*va >> 32) as u32;
        inst.extend_from_slice(&d);
    }
    let ib = rec.upload_bytes(bytemuck(&inst))?;
    let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
        NumDescs: blas.len() as u32,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        // SAFETY: a live buffer.
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { InstanceDescs: unsafe { ib.GetGPUVirtualAddress() } },
    };
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: valid inputs and out pointer.
    unsafe { dev5.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
    let dest = rec.make(D3D12_HEAP_TYPE_DEFAULT, &as_desc(info.ResultDataMaxSizeInBytes), D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE)?;
    let scratch = rec.make(D3D12_HEAP_TYPE_DEFAULT, &as_desc(info.ScratchDataSizeInBytes), D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
    // SAFETY: as above.
    let tlas = unsafe {
        list4.BuildRaytracingAccelerationStructure(
            &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                DestAccelerationStructureData: dest.GetGPUVirtualAddress(),
                Inputs: inputs,
                SourceAccelerationStructureData: 0,
                ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress(),
            },
            None,
        );
        rec.list.ResourceBarrier(&[uav_barrier()]);
        dest.GetGPUVirtualAddress()
    };
    rec.keep.extend([ib, dest, scratch]);
    // the positions pool: one copy per bottom level (the outer box at 0, the inner after it),
    // each dword 0 the geometries (1), dword 1 the first triangle (0), dword 2 the triangles
    let mut pool = Vec::new();
    for (tris, _) in &boxes {
        pool.push(1);
        pool.push(0);
        pool.push(tris.len() as u32);
        pool.extend(tris.iter().flatten().map(|f| f.to_bits()));
    }
    Ok(Structures { tlas, pool })
}

/// The null raw buffer view every slot starts with, made once per device (CPU-only heap).
fn null_heap(dev: &ID3D12Device) -> Result<ID3D12DescriptorHeap, String> {
    // SAFETY: plain descriptor heap creation and view writes inside it.
    unsafe {
        let heap: ID3D12DescriptorHeap = dev
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: HEAP_SLOTS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })
            .map_err(err)?;
        let size = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let start = heap.GetCPUDescriptorHandleForHeapStart();
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV { FirstElement: 0, NumElements: 1, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW },
            },
        };
        dev.CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), start);
        // double the filled run each time
        let mut filled = 1usize;
        while filled < HEAP_SLOTS as usize {
            let n = filled.min(HEAP_SLOTS as usize - filled);
            let to = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + filled * size };
            dev.CopyDescriptorsSimple(n as u32, to, start, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            filled += n;
        }
        Ok(heap)
    }
}

/// A texture in a heap slot: its description and SRV/UAV description.
fn texture_for(view: SlotView, side: u32, written: bool) -> (D3D12_RESOURCE_DESC, DXGI_FORMAT, bool) {
    let SlotView::Texture { kind, uav, props1 } = view else { unreachable!() };
    let uav = uav || written;
    let (format, _) = typed_format(props1);
    let (dim, depth, mips, samples) = match kind {
        1 | 6 => (D3D12_RESOURCE_DIMENSION_TEXTURE1D, if kind == 6 { 4 } else { 1 }, 1, 1),
        3 => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1, 1, 4),
        8 => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, 4, 1, 4),
        4 => (D3D12_RESOURCE_DIMENSION_TEXTURE3D, (side / 4).max(1), 1, 1),
        5 => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, 6, 1, 1),
        9 => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, 12, 1, 1),
        7 => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, 4, 1, 1),
        _ => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1, 1, 1),
    };
    let mips = if uav || samples > 1 { 1 } else { mips.max(side.ilog2() as u16 + 1) };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: dim,
        Width: u64::from(side),
        Height: if dim == D3D12_RESOURCE_DIMENSION_TEXTURE1D { 1 } else { side },
        DepthOrArraySize: depth as u16,
        MipLevels: mips,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: samples, Quality: 0 },
        Flags: if uav {
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
        } else if samples > 1 {
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET
        } else {
            D3D12_RESOURCE_FLAG_NONE
        },
        ..Default::default()
    };
    (desc, format, samples > 1)
}

/// Runs `pso` against `setup` with fresh resources and returns every output it could write.
/// `side`: 0 the translation's run, 1 the port source's (each makes the heap's views as its own handles take them).
fn run(host: &Host, root: &ID3D12RootSignature, params: &[(u8, u8, u32)], pso: &ID3D12PipelineState, s: &Setup, cfg: &Config, nulls: &ID3D12DescriptorHeap, side: usize) -> Result<Vec<Output>, String> {
    let heap = &s.heaps[side];
    let dev = &host.device;
    // SAFETY: D3D12 calls with descriptions that outlive them; every resource is kept until the
    // fence says the GPU is done.
    unsafe {
        let queue: ID3D12CommandQueue = dev
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .map_err(err)?;
        let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).map_err(err)?;
        let list: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, pso).map_err(err)?;
        let mut rec = Rec { dev, list, keep: Vec::new() };
        let views: ID3D12DescriptorHeap = dev
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: HEAP_SLOTS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .map_err(err)?;
        let samplers: ID3D12DescriptorHeap = dev
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                NumDescriptors: 2048,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .map_err(err)?;
        dev.CopyDescriptorsSimple(
            HEAP_SLOTS,
            views.GetCPUDescriptorHandleForHeapStart(),
            nulls.GetCPUDescriptorHandleForHeapStart(),
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        );
        let view_size = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let at = |slot: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: views.GetCPUDescriptorHandleForHeapStart().ptr + slot as usize * view_size };
        // samplers: every index, linear or point by index, wrap or clamp
        let sampler_size = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER) as usize;
        for i in 0..2048usize {
            let address = if i & 2 == 0 { D3D12_TEXTURE_ADDRESS_MODE_WRAP } else { D3D12_TEXTURE_ADDRESS_MODE_CLAMP };
            dev.CreateSampler(
                &D3D12_SAMPLER_DESC {
                    Filter: if i & 1 == 0 { D3D12_FILTER_MIN_MAG_MIP_LINEAR } else { D3D12_FILTER_MIN_MAG_MIP_POINT },
                    AddressU: address,
                    AddressV: address,
                    AddressW: address,
                    MaxAnisotropy: 1,
                    ComparisonFunc: D3D12_COMPARISON_FUNC_LESS_EQUAL,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: samplers.GetCPUDescriptorHandleForHeapStart().ptr + i * sampler_size },
            );
        }
        let structures = if s.structures.is_empty() && !heap.values().any(|v| *v == SlotView::Structure) {
            None
        } else {
            Some(build_structures(&mut rec)?)
        };
        // outputs: (name, resource, float, footprints or byte size)
        enum Back {
            Buffer(u64),
            Texture(Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>, Vec<u32>, Vec<u64>, u64),
        }
        let mut outs: Vec<(String, ID3D12Resource, Option<bool>, Back, Option<Vec<u32>>, D3D12_RESOURCE_STATES)> = Vec::new();
        let bytes = cfg.buffer_bytes;
        for (&slot, &view) in heap {
            let written = s.written.contains(&slot);
            let what = 0x4845_4150_0000_0000 | u64::from(slot);
            match view {
                SlotView::Structure => {
                    let Some(st) = &structures else { continue };
                    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_UNKNOWN,
                        ViewDimension: D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            RaytracingAccelerationStructure: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_SRV { Location: st.tlas },
                        },
                    };
                    dev.CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at(slot));
                }
                SlotView::Buffer { kind, uav, props1 } => {
                    let data = words(cfg.seed, what, bytes as usize / 4);
                    let flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
                    let state = if uav { D3D12_RESOURCE_STATE_UNORDERED_ACCESS } else { D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE | D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER };
                    let b = rec.buffer(&data, flags, state)?;
                    let (format, elements, stride, raw, float) = match kind {
                        10 => {
                            let (f, e) = typed_format(props1);
                            (f, bytes / e, 0, false, Some(is_float_format(f)))
                        }
                        12 => (DXGI_FORMAT_UNKNOWN, bytes / props1.max(4), props1.max(4), false, None),
                        _ => (DXGI_FORMAT_R32_TYPELESS, bytes / 4, 0, true, None),
                    };
                    if kind == 13 {
                        dev.CreateConstantBufferView(
                            Some(&D3D12_CONSTANT_BUFFER_VIEW_DESC { BufferLocation: b.GetGPUVirtualAddress(), SizeInBytes: 65536 }),
                            at(slot),
                        );
                    } else if uav {
                        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                            Format: format,
                            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_UAV {
                                    NumElements: elements,
                                    StructureByteStride: stride,
                                    Flags: if raw { D3D12_BUFFER_UAV_FLAG_RAW } else { D3D12_BUFFER_UAV_FLAG_NONE },
                                    ..Default::default()
                                },
                            },
                        };
                        dev.CreateUnorderedAccessView(&b, None::<&ID3D12Resource>, Some(&desc), at(slot));
                    } else {
                        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: format,
                            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_SRV {
                                    NumElements: elements,
                                    StructureByteStride: stride,
                                    Flags: if raw { D3D12_BUFFER_SRV_FLAG_RAW } else { D3D12_BUFFER_SRV_FLAG_NONE },
                                    ..Default::default()
                                },
                            },
                        };
                        dev.CreateShaderResourceView(&b, Some(&desc), at(slot));
                    }
                    if written {
                        outs.push((format!("heap slot {slot}"), b.clone(), float, Back::Buffer(u64::from(bytes)), Some(data.clone()), state));
                    }
                    rec.keep.push(b);
                }
                SlotView::Texture { kind, uav, .. } => {
                    let (desc, format, multisampled) = texture_for(view, cfg.texture, written);
                    let float = is_float_format(format);
                    let initial = if multisampled { D3D12_RESOURCE_STATE_RENDER_TARGET } else { D3D12_RESOURCE_STATE_COPY_DEST };
                    let tex = rec.make(D3D12_HEAP_TYPE_DEFAULT, &desc, initial)?;
                    let subresources = if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
                        u32::from(desc.MipLevels)
                    } else {
                        u32::from(desc.MipLevels) * u32::from(desc.DepthOrArraySize)
                    };
                    let mut layouts = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); subresources as usize];
                    let mut rows = vec![0u32; subresources as usize];
                    let mut row_bytes = vec![0u64; subresources as usize];
                    let mut total = 0u64;
                    dev.GetCopyableFootprints(&desc, 0, subresources, 0, Some(layouts.as_mut_ptr()), Some(rows.as_mut_ptr()), Some(row_bytes.as_mut_ptr()), Some(&mut total));
                    let state = if uav { D3D12_RESOURCE_STATE_UNORDERED_ACCESS } else { D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE };
                    // the texels as read back (tight rows, in upload order), for the count of those written
                    let mut tex_initial = None;
                    if multisampled {
                        let rtv_heap: ID3D12DescriptorHeap = dev
                            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() })
                            .map_err(err)?;
                        let rtv = rtv_heap.GetCPUDescriptorHandleForHeapStart();
                        dev.CreateRenderTargetView(&tex, None, rtv);
                        rec.list.ClearRenderTargetView(rtv, &[0.25, 0.5, 0.75, 1.0], None);
                        rec.list.ResourceBarrier(&[barrier(&tex, initial, state)]);
                    } else {
                        // texel data: floats in [0, 1) or small integers
                        let mut data = vec![0u8; total as usize];
                        let mut n = 0u64;
                        for (i, l) in layouts.iter().enumerate() {
                            for z in 0..l.Footprint.Depth as u64 {
                                for y in 0..rows[i] as u64 {
                                    let row = l.Offset + (z * u64::from(rows[i]) + y) * u64::from(l.Footprint.RowPitch);
                                    for x in (0..row_bytes[i]).step_by(4) {
                                        let h = mix(cfg.seed ^ mix(what ^ mix(n)));
                                        n += 1;
                                        // the same bits whatever the format (two sides may take one texture as float and as integers): small integers
                                        let v = ((h >> 8) & 15) as u32;
                                        data[(row + x) as usize..(row + x) as usize + 4].copy_from_slice(&v.to_le_bytes());
                                    }
                                }
                            }
                        }
                        tex_initial = Some((0..n).map(|k| ((mix(cfg.seed ^ mix(what ^ mix(k))) >> 8) & 15) as u32).collect::<Vec<u32>>());
                        let up = rec.upload_bytes(&data)?;
                        for (i, l) in layouts.iter().enumerate() {
                            let dst = D3D12_TEXTURE_COPY_LOCATION {
                                pResource: std::mem::transmute_copy(&tex),
                                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i as u32 },
                            };
                            let src = D3D12_TEXTURE_COPY_LOCATION {
                                pResource: std::mem::transmute_copy(&up),
                                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *l },
                            };
                            rec.list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                        }
                        rec.keep.push(up);
                        rec.list.ResourceBarrier(&[barrier(&tex, initial, state)]);
                    }
                    let arrays = u32::from(desc.DepthOrArraySize);
                    if uav {
                        let mut u = D3D12_UNORDERED_ACCESS_VIEW_DESC { Format: format, ..Default::default() };
                        match kind {
                            1 => u.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1D,
                            6 => {
                                u.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1DARRAY;
                                u.Anonymous.Texture1DArray = D3D12_TEX1D_ARRAY_UAV { ArraySize: arrays, ..Default::default() };
                            }
                            4 => {
                                u.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D;
                                u.Anonymous.Texture3D = D3D12_TEX3D_UAV { WSize: arrays, ..Default::default() };
                            }
                            5 | 7 | 9 => {
                                u.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
                                u.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_UAV { ArraySize: arrays, ..Default::default() };
                            }
                            _ => u.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D,
                        }
                        dev.CreateUnorderedAccessView(&tex, None::<&ID3D12Resource>, Some(&u), at(slot));
                    } else {
                        let mips = u32::from(desc.MipLevels);
                        let mut v = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: format,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            ..Default::default()
                        };
                        match kind {
                            1 => {
                                v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE1D;
                                v.Anonymous.Texture1D = D3D12_TEX1D_SRV { MipLevels: mips, ..Default::default() };
                            }
                            6 => {
                                v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE1DARRAY;
                                v.Anonymous.Texture1DArray = D3D12_TEX1D_ARRAY_SRV { MipLevels: mips, ArraySize: arrays, ..Default::default() };
                            }
                            3 => v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2DMS,
                            8 => {
                                v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2DMSARRAY;
                                v.Anonymous.Texture2DMSArray = D3D12_TEX2DMS_ARRAY_SRV { ArraySize: arrays, ..Default::default() };
                            }
                            4 => {
                                v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE3D;
                                v.Anonymous.Texture3D = D3D12_TEX3D_SRV { MipLevels: mips, ..Default::default() };
                            }
                            5 => {
                                v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURECUBE;
                                v.Anonymous.TextureCube = D3D12_TEXCUBE_SRV { MipLevels: mips, ..Default::default() };
                            }
                            9 => {
                                v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURECUBEARRAY;
                                v.Anonymous.TextureCubeArray = D3D12_TEXCUBE_ARRAY_SRV { MipLevels: mips, NumCubes: arrays / 6, ..Default::default() };
                            }
                            7 => {
                                v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2DARRAY;
                                v.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_SRV { MipLevels: mips, ArraySize: arrays, ..Default::default() };
                            }
                            _ => {
                                v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
                                v.Anonymous.Texture2D = D3D12_TEX2D_SRV { MipLevels: mips, ..Default::default() };
                            }
                        }
                        dev.CreateShaderResourceView(&tex, Some(&v), at(slot));
                    }
                    if written {
                        outs.push((format!("heap slot {slot}"), tex.clone(), Some(float), Back::Texture(layouts, rows, row_bytes, total), tex_initial, state));
                    }
                    rec.keep.push(tex);
                }
            }
        }
        // root arguments
        rec.list.SetDescriptorHeaps(&[Some(views.clone()), Some(samplers.clone())]);
        rec.list.SetComputeRootSignature(root);
        rec.list.SetComputeRoot32BitConstants(0, s.user.len() as u32, s.user.as_ptr().cast(), 0);
        let counts = rec.buffer(&[0; 16384], D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
        rec.keep.push(counts.clone());
        for &(class, r, param) in params {
            let r32 = u32::from(r);
            let key = Bind { class, space: 1, lo: r32 };
            match class {
                0 if (RTAS_FIRST..=RTAS_LAST).contains(&r32) => {
                    let Some(st) = &structures else { return Err(format!("t{r} has no structure")) };
                    rec.list.SetComputeRootShaderResourceView(param, st.tlas);
                }
                0 | 2 => {
                    let data = s.root.get(&key).cloned().unwrap_or_else(|| vec![0; 64]);
                    let b = rec.buffer(&data, D3D12_RESOURCE_FLAG_NONE, if class == 2 { D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER } else { D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE })?;
                    if class == 2 {
                        rec.list.SetComputeRootConstantBufferView(param, b.GetGPUVirtualAddress());
                    } else {
                        rec.list.SetComputeRootShaderResourceView(param, b.GetGPUVirtualAddress());
                    }
                    rec.keep.push(b);
                }
                _ => {
                    // root UAVs: ours (counts, faults, positions) or the title's (compared)
                    let ours = r32 >= 240;
                    let data = if r32 == U_POOL {
                        structures.as_ref().map(|s| s.pool.clone()).unwrap_or_default()
                    } else if (242..=245).contains(&r32) && structures.is_some() {
                        // instance arrays: instance 0 the outer box's copy at 0, 1 the inner's after it
                        // (byte offsets of the copies in the pool)
                        vec![0, 4 * (3 + 9 * box_triangles(0.0, 1.0).len() as u32)]
                    } else if ours {
                        vec![0; 16384]
                    } else {
                        words(cfg.seed, 0x5541_0000 | u64::from(r32), bytes as usize / 4)
                    };
                    let mut data = data;
                    data.resize(data.len().max(64), 0);
                    let b = rec.buffer(&data, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
                    rec.list.SetComputeRootUnorderedAccessView(param, b.GetGPUVirtualAddress());
                    if !ours {
                        outs.push((format!("root u{r}"), b.clone(), None, Back::Buffer(data.len() as u64 * 4), Some(data.clone()), D3D12_RESOURCE_STATE_UNORDERED_ACCESS));
                    }
                    rec.keep.push(b);
                }
            }
        }
        rec.list.Dispatch(cfg.groups[0], cfg.groups[1], cfg.groups[2]);
        rec.list.ResourceBarrier(&[uav_barrier()]);
        // read back
        let mut backs = Vec::new();
        for (_, r, _, back, _, state) in &outs {
            let size = match back {
                Back::Buffer(n) => *n,
                Back::Texture(.., total) => *total,
            };
            let rb = rec.make(D3D12_HEAP_TYPE_READBACK, &buffer_desc(size, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_COPY_DEST)?;
            rec.list.ResourceBarrier(&[barrier(r, *state, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            match back {
                Back::Buffer(n) => rec.list.CopyBufferRegion(&rb, 0, r, 0, *n),
                Back::Texture(layouts, ..) => {
                    for (i, l) in layouts.iter().enumerate() {
                        let src = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::transmute_copy(r),
                            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i as u32 },
                        };
                        let dst = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::transmute_copy(&rb),
                            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *l },
                        };
                        rec.list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                    }
                }
            }
            backs.push(rb);
        }
        rec.list.Close().map_err(err)?;
        queue.ExecuteCommandLists(&[Some(rec.list.cast().map_err(err)?)]);
        let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(err)?;
        queue.Signal(&fence, 1).map_err(err)?;
        let start = std::time::Instant::now();
        while fence.GetCompletedValue() < 1 {
            if let Err(e) = dev.GetDeviceRemovedReason() {
                return Err(format!("device removed: {}", err(e)));
            }
            if start.elapsed().as_secs() > 30 {
                return Err("no completion after 30 s".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // (a removed device signals every fence: the loop above ends without a word)
        if let Err(e) = dev.GetDeviceRemovedReason() {
            return Err(format!("device removed: {}", err(e)));
        }
        let mut out = Vec::new();
        for ((name, _, float, back, initial, _), rb) in outs.into_iter().zip(&backs) {
            let mut p = std::ptr::null_mut();
            rb.Map(0, None, Some(&mut p)).map_err(err)?;
            let base = p.cast::<u8>();
            let words: Vec<u32> = match &back {
                Back::Buffer(n) => std::slice::from_raw_parts(base.cast::<u32>(), *n as usize / 4).to_vec(),
                Back::Texture(layouts, rows, row_bytes, _) => {
                    let mut w = Vec::new();
                    for (i, l) in layouts.iter().enumerate() {
                        for z in 0..l.Footprint.Depth as usize {
                            for y in 0..rows[i] as usize {
                                let at = l.Offset as usize + (z * rows[i] as usize + y) * l.Footprint.RowPitch as usize;
                                w.extend_from_slice(std::slice::from_raw_parts(base.add(at).cast::<u32>(), row_bytes[i] as usize / 4));
                            }
                        }
                    }
                    w
                }
            };
            rb.Unmap(0, None);
            out.push(Output { name, words, float, initial });
        }
        drop(rec);
        Ok(out)
    }
}

fn kind_name(v: SlotView) -> String {
    match v {
        SlotView::Buffer { kind: 10, uav, props1 } => format!("{}typed buffer {:?}", if uav { "RW " } else { "" }, typed_format(props1).0),
        SlotView::Buffer { kind: 12, uav, props1 } => format!("{}structured {props1}", if uav { "RW " } else { "" }),
        SlotView::Buffer { kind: 13, .. } => "constants".into(),
        SlotView::Buffer { uav, .. } => format!("{}raw buffer", if uav { "RW " } else { "" }),
        SlotView::Texture { kind, uav, props1 } => format!("{}texture kind {kind} {:?}", if uav { "RW " } else { "" }, typed_format(props1).0),
        SlotView::Structure => "structure".into(),
    }
}

// ---------------------------------------------------------------------------------------------
// Comparison

fn ulps(a: u32, b: u32) -> Option<u32> {
    let (fa, fb) = (f32::from_bits(a), f32::from_bits(b));
    if !fa.is_finite() || !fb.is_finite() {
        return None;
    }
    let key = |x: u32| -> i64 { if x & 0x8000_0000 != 0 { -i64::from(x & 0x7fff_ffff) } else { i64::from(x) } };
    Some((key(a) - key(b)).unsigned_abs().min(u64::from(u32::MAX)) as u32)
}

/// Whether a dword of raw bytes looks like a float (a normal one), for the ULP bound.
fn looks_float(x: u32) -> bool {
    let e = (x >> 23) & 0xff;
    (1..255).contains(&e)
}

#[derive(Default)]
struct Verdict {
    compared: u64,
    unstable: u64,
    differ: u64,
    within_ulp: u64,
    max_ulp: u32,
    first: Option<String>,
    per_output: Vec<String>,
    /// Dwords changed by the dispatch (buffers, and textures but multisampled ones): translation, the port source.
    written: [u64; 2],
}

fn compare(a1: &[Output], a2: &[Output], b: &[Output], ulp: u32) -> Verdict {
    let mut v = Verdict::default();
    for ((x, y), z) in a1.iter().zip(a2).zip(b) {
        let (mut differ, mut unstable) = (0u64, 0u64);
        for (i, ((&p, &q), &r)) in x.words.iter().zip(&y.words).zip(&z.words).enumerate() {
            if p != q {
                unstable += 1;
                continue;
            }
            v.compared += 1;
            if p == r {
                continue;
            }
            let float = x.float.unwrap_or_else(|| looks_float(p) && looks_float(r));
            if float && let Some(u) = ulps(p, r) {
                v.max_ulp = v.max_ulp.max(u);
                if u <= ulp {
                    v.within_ulp += 1;
                    continue;
                }
            }
            differ += 1;
            if v.first.is_none() {
                v.first = Some(format!(
                    "{} dword {i}: translation {p:#010x} ({}), the port source {r:#010x} ({})",
                    x.name,
                    f32::from_bits(p),
                    f32::from_bits(r)
                ));
            }
        }
        // what each wrote at all (against the seeded start)
        if let Some(init) = &x.initial {
            v.written[0] += x.words.iter().zip(init).filter(|(a, b)| a != b).count() as u64;
            v.written[1] += z.words.iter().zip(init).filter(|(a, b)| a != b).count() as u64;
        }
        if differ > 0 || unstable > 0 {
            v.per_output.push(format!("{}: {differ} differ, {unstable} unstable of {}", x.name, x.words.len()));
        }
        v.differ += differ;
        v.unstable += unstable;
    }
    v
}

/// One program: (result, detail).
fn ported_match_one(cfg: &Config, host: &Host, nulls: &ID3D12DescriptorHeap, name: &str) -> (String, String) {
    let stage = name.split('.').nth(1).unwrap_or("compute").to_owned();
    let Some(console) = cfg.consoles.iter().map(|d| d.join(format!("{name}.cdxil"))).find(|p| p.exists()) else {
        return ("could not run".into(), "no console program".into());
    };
    let ported_path = cfg.dxil.join(format!("{name}.dxil"));
    let Ok(ported_dxil) = std::fs::read(&ported_path) else {
        return ("could not run".into(), format!("no {}", ported_path.display()));
    };
    let ported_views = read_views(&cfg.dxil.join(format!("{name}.views")));
    let bytes = match std::fs::read(&console) {
        Ok(b) => b,
        Err(e) => return ("could not run".into(), e.to_string()),
    };
    let t = match super::translate(&bytes) {
        Ok(t) => t,
        Err(e) => return ("could not run".into(), format!("does not translate ({e}); the port source's .interface path is not covered")),
    };
    if stage != "compute" {
        return ("could not run".into(), format!("{stage} stage: the harness dispatches compute programs only"));
    }
    let disasm = |dxil: &[u8], tag: &str| -> Result<String, String> {
        let text = disassemble(&cfg.dxc, dxil, tag)?;
        if let Some(dir) = &cfg.dump {
            let _ = std::fs::create_dir_all(dir);
            let _ = std::fs::write(dir.join(format!("{name}.{tag}.ll")), &text);
        }
        Ok(text)
    };
    let (dt, lt) = match (disasm(&t.dxil, "darner"), disasm(&ported_dxil, "the port source")) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return ("could not run".into(), e),
    };
    // a first pass for the user data and root data, then the evaluation with them
    let empty = Uses::default();
    let first = setup(cfg, &t, &ported_views, &eval_text(&dt, &Known { user: &[], root: &HashMap::new() }), &empty);
    let known = Known { user: &first.user, root: &first.root };
    let (du, lu) = (eval_text(&dt, &known), eval_text(&lt, &known));
    let s = setup(cfg, &t, &ported_views, &du, &lu);
    let mut notes = s.notes.clone();
    if du.threads != lu.threads {
        notes.push(format!("group size: translation {:?}, the port source {:?}", du.threads, lu.threads));
    }
    if !s.structures.is_empty() {
        let list: Vec<String> = s
            .structures
            .iter()
            .map(|v| format!("t{}={}/{}{}", v.register, v.slot, v.dword, if v.positions { "+positions" } else { "" }))
            .collect();
        notes.push(format!("structure views (one synthetic top level for all): {}", list.join(" ")));
    }
    notes.push(format!(
        "heap slots made {} (translation's handles {} unresolved {}, the port source's {} unresolved {})",
        s.heaps[0].len(),
        du.handles,
        du.unresolved,
        lu.handles,
        lu.unresolved
    ));
    // The port source's immediate samplers (class 3, space 0) past the translation's
    let ported_samplers = lu
        .binds
        .iter()
        .filter(|b| b.class == 3 && b.space == super::SAMPLER_SPACE)
        .map(|b| b.lo + 1)
        .max()
        .unwrap_or(0);
    let kept = s.iface.static_samplers.len() as u32;
    if ported_samplers > kept {
        notes.push(format!(
            "the port source names immediate samplers s0-s{} but the translation keeps {kept}: s{kept}-s{} are point, wrap",
            ported_samplers - 1,
            ported_samplers - 1
        ));
    }
    let (root, params) = match root_signature(&host.device, &s.iface, ported_samplers) {
        Ok(r) => r,
        Err(e) => return ("could not run".into(), format!("{e}; {}", notes.join("; "))),
    };
    let pso_t = match host.compute_pipeline_with(&root, &t.dxil) {
        Ok(p) => p,
        Err(e) => return ("could not run".into(), format!("translation pipeline: {e}; {}", notes.join("; "))),
    };
    let pso_l = match host.compute_pipeline_with(&root, &ported_dxil) {
        Ok(p) => p,
        Err(e) => return ("could not run".into(), format!("the port source pipeline: {e}; {}", notes.join("; "))),
    };
    let runs = (|| -> Result<_, String> {
        let a1 = run(host, &root, &params, &pso_t, &s, cfg, nulls, 0).map_err(|e| format!("translation: {e}"))?;
        let a2 = run(host, &root, &params, &pso_t, &s, cfg, nulls, 0).map_err(|e| format!("translation, again: {e}"))?;
        let b = run(host, &root, &params, &pso_l, &s, cfg, nulls, 1).map_err(|e| format!("the port source: {e}"))?;
        Ok((a1, a2, b))
    })();
    let (a1, a2, b) = match runs {
        Ok(r) => r,
        Err(e) => return ("could not run".into(), format!("{e}; {}", notes.join("; "))),
    };
    if a1.is_empty() {
        return ("could not run".into(), format!("no output found to compare; {}", notes.join("; ")));
    }
    let v = compare(&a1, &a2, &b, cfg.ulp);
    if std::env::var_os("PORTED_MATCH_DEBUG").is_some() {
        for (x, z) in a1.iter().zip(&b) {
            println!("{}: translation {:x?} the port source {:x?} initial {:x?}", x.name, &x.words[..8.min(x.words.len())], &z.words[..8.min(z.words.len())], x.initial.as_ref().map(|i| i[..8.min(i.len())].to_vec()));
        }
    }
    let mut detail = String::new();
    let _ = write!(
        detail,
        "{} outputs, {} dwords compared, {} within {} ULP (max {}), {} unstable in the translation; dwords written: translation {}, the port source {}",
        a1.len(),
        v.compared,
        v.within_ulp,
        cfg.ulp,
        v.max_ulp,
        v.unstable,
        v.written[0],
        v.written[1]
    );
    if let Some(f) = &v.first {
        let _ = write!(detail, "; {} differ, first: {f}; by output: {}", v.differ, v.per_output.join(", "));
    }
    let _ = write!(detail, "; {}", notes.join("; "));
    let result = match (v.differ, v.written) {
        (0, [0, 0]) => "match, nothing written",
        (0, _) => "match",
        _ => "mismatch",
    };
    (result.into(), detail)
}

#[test]
#[ignore = "needs PORTED_MATCH_CONSOLE, PORTED_MATCH_DXIL and a GPU (or DARNER_WARP=1)"]
fn ported_match() {
    let cfg = match config() {
        Ok(c) => c,
        Err(e) => {
            println!("ported_match skipped: {e}");
            return;
        }
    };
    if std::env::var_os("DARNER_PORTED_SHADERS").is_none() {
        // SAFETY: set before any translation reads it; the test runs alone (it is ignored and
        // named by its filter).
        unsafe { std::env::set_var("DARNER_PORTED_SHADERS", "1") };
    }
    let ported_shaders = super::ported_shaders();
    super::set_view_heap_limit(NULL_SLOT);
    super::set_view_title_limit(TITLE_LIMIT);
    let fresh = || -> Result<(Host, ID3D12DescriptorHeap), String> {
        let host = Host::new(false).map_err(|e| format!("no device: {e}"))?;
        let nulls = null_heap(&host.device)?;
        Ok((host, nulls))
    };
    let mixed = std::env::var("PORTED_MATCH_DATA").is_ok_and(|v| v == "mixed");
    SMALL.set(!mixed);
    let mut gpu = match fresh() {
        Ok(h) => Some(h),
        Err(e) => {
            println!("ported_match skipped: {e}");
            return;
        }
    };
    let host = &gpu.as_ref().unwrap().0;
    // the translator told of the host as the game tells it (darner-gpu host.rs): its widest wave
    let mut o1 = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
    // SAFETY: the query writes the structure of the given size.
    if unsafe { host.device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS1, (&raw mut o1).cast(), size_of_val(&o1) as u32) }.is_ok() {
        super::set_host_max_wave(o1.WaveLaneCountMax);
    }
    let adapter = {
        // SAFETY: a plain query on a live device.
        let luid = unsafe { host.device.GetAdapterLuid() };
        let name = super::host::hardware_adapter().map(|a| a.1).unwrap_or_default();
        if std::env::var("DARNER_WARP").is_ok_and(|v| v == "1") { "WARP".to_owned() } else { format!("{name} (luid {:x})", luid.LowPart) }
    };
    let mut report = String::new();
    let _ = writeln!(report, "# Port-source match: live translation vs the port source's replacement\n");
    let _ = writeln!(
        report,
        "Device {adapter}, waves of {} lanes at most; data {}; DARNER_PORTED_SHADERS on: {ported_shaders}; groups {:?}; seed {}; float bound {} ULP; buffers {} KiB; textures {}.\n",
        o1.WaveLaneCountMax,
        if mixed { "mixed (small integers and floats in [0, 1))" } else { "small integers 0 to 15 (textures too, the same bits in every format)" },
        cfg.groups,
        cfg.seed,
        cfg.ulp,
        cfg.buffer_bytes / 1024,
        cfg.texture
    );
    let _ = writeln!(report, "| program | result | detail |\n|---|---|---|");
    let mut counts: BTreeMap<String, u32> = BTreeMap::new();
    let mut removals = 0u32;
    for name in &cfg.hashes {
        let name = if name.contains('.') { name.clone() } else { format!("{name}.compute") };
        let started = std::time::Instant::now();
        let attempt = |host: &Host, nulls: &ID3D12DescriptorHeap| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ported_match_one(&cfg, host, nulls, &name))).unwrap_or_else(|p| {
                let what = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_owned()));
                ("could not run".into(), format!("panicked: {}", what.unwrap_or_default()))
            })
        };
        let removed = |gpu: &Option<(Host, ID3D12DescriptorHeap)>| {
            // SAFETY: a plain query on a live device.
            gpu.as_ref().is_some_and(|(h, _)| unsafe { h.device.GetDeviceRemovedReason() }.is_err())
        };
        // (a removed device lives on while anything holds it: D3D12CreateDevice would give it again)
        let renew = |gpu: &mut Option<(Host, ID3D12DescriptorHeap)>| -> Result<(), String> {
            *gpu = None;
            *gpu = Some(fresh()?);
            Ok(())
        };
        let (h, n) = gpu.as_ref().unwrap();
        let mut found = attempt(h, n);
        if removed(&gpu) {
            removals += 1;
            let first = found.1.clone();
            if let Err(e) = renew(&mut gpu) {
                println!("{name}: no new device after a removal: {e}");
                let _ = writeln!(report, "| {name} | could not run | the device was removed and no new one was made: {e} |");
                break;
            }
            if SMALL.get() {
                found = ("could not run".into(), format!("the device was removed (a hang: {first})"));
            } else {
                // once more with small integers for all data
                SMALL.set(true);
                let (h, n) = gpu.as_ref().unwrap();
                found = attempt(h, n);
                SMALL.set(false);
                found.1 = format!("[small-integer data: the mixed data removed the device] {}", found.1);
                if removed(&gpu) {
                    removals += 1;
                    if let Err(e) = renew(&mut gpu) {
                        println!("{name}: no new device after a removal: {e}");
                        break;
                    }
                }
            }
        }
        let (result, detail) = found;
        println!("{name}: {result} ({:.1} s): {detail}", started.elapsed().as_secs_f32());
        *counts.entry(result.clone()).or_default() += 1;
        let _ = writeln!(report, "| {name} | {result} | {} |", detail.replace('|', "/"));
    }
    if removals > 0 {
        let _ = writeln!(report, "\nThe device was removed {removals} time(s) (a dispatch that hung): the card was reset for every process on it.");
    }
    let _ = writeln!(report, "\n{}", counts.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join(", "));
    if let Some(path) = &cfg.results {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::write(path, &report).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        println!("written {}", path.display());
    }
}
