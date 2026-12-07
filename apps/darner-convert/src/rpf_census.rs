//! `darner-convert rpf-census <folder-or-archive>... --game <exe> [--nested]`:
//! what the game's `.rpf` archives hold, by kind and size. A folder stands
//! for every `.rpf` under it. Prints one table over all archives: per entry
//! kind (files by kind byte; resources by kind byte and the tag their
//! inflated start carries, where it carries one): count, stored and
//! inflated bytes, a resource's system and graphics parts; the entries whose
//! bytes are payload-encrypted (not read) apart. Then one line per archive
//! (the groups by size and content mix). Then where the graphics bytes go
//! (`rpf::graphics`): per resource kind byte, the graphics bytes classed as
//! acceleration structures, vertex data, a mesh's second buffer, typed
//! buffers, textures, `0DRP` data, and unexplained (with the bytes of
//! system parts too large to read apart), and the share explained; the
//! records by version and word; and a summary of the textures (shape not
//! 0): count, bytes, bytes by format and by top-mip size, their share of all
//! resource bytes. `--nested` opens the archives nested in the given ones
//! (any depth) and counts their entries in.
//!
//! Only entries' starts are read: a resource's system part when it has a
//! graphics part (a texture dictionary's descriptors are there), else its
//! first chunk; a stored or raw-deflate file its first bytes. Nothing is
//! written anywhere. A window program like `rpf-list`: run it from a console
//! or pipe its output.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use darner_repack::rpf::graphics::{self, Class, Part};
use darner_repack::rpf::{self, Archive, Compression, Entry, Kind, textures};

/// Nested archives are opened this deep at most.
const MAX_DEPTH: usize = 4;
/// Bytes read of an entry that is not looked into further (its tag).
const HEAD: u64 = 64;
/// A system part larger than this is not read whole (only its head).
const MAX_SYSTEM: u64 = 16 << 20;
/// A raw deflate entry larger than this is not inflated for its tag.
const MAX_DEFLATE: u64 = 4 << 20;

struct Args {
    paths: Vec<PathBuf>,
    game: Option<PathBuf>,
    nested: bool,
}

const USAGE: &str = "usage: darner-convert rpf-census <folder-or-archive>... --game <exe> [--nested]";

fn args(list: &[String]) -> Result<Args, String> {
    let mut it = list.iter();
    let mut a = Args { paths: Vec::new(), game: None, nested: false };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--game" => a.game = Some(PathBuf::from(it.next().ok_or("--game needs the game's executable")?)),
            "--nested" => a.nested = true,
            other if !other.starts_with("--") => a.paths.push(PathBuf::from(other)),
            other => return Err(format!("rpf-census: unknown argument: {other}\n{USAGE}")),
        }
    }
    if a.paths.is_empty() {
        return Err(USAGE.into());
    }
    Ok(a)
}

pub fn main(list: &[String]) -> ExitCode {
    crate::rpf_list::attach_console();
    let a = match args(list) {
        Ok(a) => a,
        Err(why) => {
            eprintln!("{why}");
            return ExitCode::FAILURE;
        }
    };
    match run(&a) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rpf-census: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Every `.rpf` named or under a folder named, sorted.
fn archives(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
        let list = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        for item in list {
            let path = item.map_err(|e| format!("{}: {e}", dir.display()))?.path();
            if path.is_dir() {
                walk(&path, out)?;
            } else if path.extension().is_some_and(|x| x.eq_ignore_ascii_case("rpf")) {
                out.push(path);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            walk(p, &mut out)?;
        } else {
            out.push(p.clone());
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// The tag at the start of an entry's bytes: four letters or digits, as
/// container formats begin; `None` when it starts otherwise.
fn tag(head: &[u8]) -> Option<String> {
    let t = head.get(..4)?;
    t.iter().all(|b| b.is_ascii_alphanumeric()).then(|| String::from_utf8_lossy(t).into_owned())
}

/// One row of the table.
#[derive(Default, Clone, Copy)]
struct Row {
    count: u64,
    stored: u64,
    size: u64,
    system: u64,
}

impl Row {
    fn add(&mut self, e: &Entry) {
        self.count += 1;
        self.stored += e.stored;
        self.size += e.size;
        self.system += e.system.unwrap_or(0);
    }
    fn merge(&mut self, o: &Row) {
        self.count += o.count;
        self.stored += o.stored;
        self.size += o.size;
        self.system += o.system;
    }
}

/// A table row's key: kind, kind byte, tag (`(encrypted)` for entries not
/// read, `?` when the start could not be read, `-` when it has no tag).
type Key = (&'static str, u8, String);

fn kind(e: &Entry) -> &'static str {
    match e.kind {
        Kind::File => "file",
        Kind::Resource => "resource",
        Kind::Archive => "archive",
    }
}

/// What one entry gave.
struct Seen {
    key: Key,
    /// What its graphics part holds, as its system part says.
    parts: Vec<Part>,
    /// Its system part was read whole (a resource with a graphics part).
    system_read: bool,
    /// A chunk ends where its system part ends (resources with both parts).
    split_on_chunk: Option<bool>,
}

fn look(archive: &Archive, e: &Entry) -> Seen {
    let graphics = e.system.map_or(0, |s| e.size - s);
    let split_on_chunk = (graphics > 0 && !e.chunks.is_empty()).then(|| {
        let mut end = 0;
        e.chunks.iter().any(|c| {
            end += c.size;
            Some(end) == e.system
        })
    });
    let seen = |tag: String| Seen { key: (kind(e), e.kind_byte, tag), parts: Vec::new(), system_read: false, split_on_chunk };
    if e.encrypted_payload {
        return seen("(encrypted)".into());
    }
    if e.compression == Compression::Deflate && e.size > MAX_DEFLATE {
        return seen("?".into());
    }
    let system = e.system.unwrap_or(0);
    let want = if graphics > 0 && system <= MAX_SYSTEM { system.max(HEAD) } else { HEAD };
    let head = match archive.read_head(e, want) {
        Ok(h) => h,
        Err(_) => return seen("?".into()),
    };
    let mut s = seen(tag(&head).unwrap_or_else(|| "-".into()));
    if graphics > 0 && head.len() as u64 >= system {
        s.parts = graphics::parts(&head[..system as usize], graphics);
        s.system_read = true;
    }
    s
}

/// Totals of one archive file (with what is nested in it).
#[derive(Default)]
struct Totals {
    entries: Row,
    resources: Row,
    encrypted: u64,
    nested: usize,
    nested_failed: usize,
    texture_bytes: u64,
}

#[derive(Default)]
struct TextureSums {
    dictionaries: u64,
    count: u64,
    bytes: u64,
    by_format: HashMap<u8, (u64, u64)>,
    by_class: [(u64, u64); 5],
    /// Dictionaries by the kind byte of their record.
    kind_bytes: BTreeMap<u8, u64>,
    /// Textures by shape byte and whether they have layers or depth.
    shapes: BTreeMap<(u8, bool), u64>,
    /// Textures whose mips run down to 1x1 from their top mip.
    full_chain: u64,
}

/// Where one resource kind byte's graphics bytes go.
#[derive(Default)]
struct GraphicsRow {
    count: u64,
    graphics: u64,
    /// Covered bytes by class, in `graphics::CLASSES` order (a byte inside
    /// two parts goes to the first class that claims it in that order).
    by_class: [u64; graphics::CLASSES.len()],
    overlap: u64,
    /// Graphics bytes of resources whose system part was not read.
    unread: u64,
}

impl GraphicsRow {
    fn add(&mut self, graphics: u64, s: &Seen) {
        self.count += 1;
        self.graphics += graphics;
        if !s.system_read {
            self.unread += graphics;
            return;
        }
        let mut claimed: Vec<Part> = Vec::new();
        for (i, c) in graphics::CLASSES.iter().enumerate() {
            let mine: Vec<Part> = s.parts.iter().filter(|p| p.class == *c).copied().collect();
            if mine.is_empty() {
                continue;
            }
            let before = graphics::cover(&claimed).covered;
            claimed.extend(mine);
            self.by_class[i] += graphics::cover(&claimed).covered - before;
        }
        self.overlap += graphics::cover(&s.parts).overlap;
    }

    fn explained(&self) -> u64 {
        self.by_class.iter().sum()
    }
}

const CLASSES: [&str; 5] = ["<=256", "<=512", "<=1024", "<=2048", "4096+"];

fn size_class(t: &textures::Texture) -> usize {
    match t.width.max(t.height) {
        0..=256 => 0,
        257..=512 => 1,
        513..=1024 => 2,
        1025..=2048 => 3,
        _ => 4,
    }
}

fn mib(b: u64) -> String {
    format!("{:.1}", b as f64 / (1u64 << 20) as f64)
}

fn run(a: &Args) -> Result<(), String> {
    let keys: Box<dyn rpf::KeySource> = match &a.game {
        Some(exe) => Box::new(rpf::GameExe::new(exe)),
        None => Box::new(rpf::NoKeys),
    };
    let files = archives(&a.paths)?;
    let started = Instant::now();
    let mut table: BTreeMap<Key, Row> = BTreeMap::new();
    let mut sums = TextureSums::default();
    let mut graphics_rows: BTreeMap<u8, GraphicsRow> = BTreeMap::new();
    // Parts by class, record version and word: count, bytes.
    let mut records: BTreeMap<(Class, u16, u32), (u64, u64)> = BTreeMap::new();
    let mut split = (0u64, 0u64);
    let mut per_file = Vec::new();
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    for path in &files {
        let mut t = Totals::default();
        let top = match Archive::open(path, keys.as_ref()) {
            Ok(x) => x,
            Err(e) => {
                println!("{}: not opened: {e:#}", path.display());
                continue;
            }
        };
        // Archive 0 is the file; nested ones follow, each opened from its
        // parent.
        let mut list = vec![top];
        let mut depth_of = vec![0usize];
        let mut i = 0;
        while a.nested && i < list.len() {
            if depth_of[i] < MAX_DEPTH {
                let mut found = Vec::new();
                for x in list[i].entries.iter().filter(|x| x.kind == Kind::Archive) {
                    match list[i].nested(x, keys.as_ref()) {
                        Ok(n) => found.push(n),
                        Err(_) => t.nested_failed += 1,
                    }
                }
                t.nested += found.len();
                depth_of.extend(std::iter::repeat_n(depth_of[i] + 1, found.len()));
                list.extend(found);
            }
            i += 1;
        }
        // Nested archives opened count through their entries, not as rows.
        let todo: Vec<(usize, &Entry)> = list
            .iter()
            .enumerate()
            .flat_map(|(n, x)| x.entries.iter().map(move |e| (n, e)))
            .filter(|&(_, e)| !(a.nested && e.kind == Kind::Archive))
            .collect();
        let next = AtomicUsize::new(0);
        let seen: Vec<(usize, Seen)> = std::thread::scope(|s| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    s.spawn(|| {
                        let mut done = Vec::new();
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            let Some(&(n, e)) = todo.get(i) else { break };
                            done.push((i, look(&list[n], e)));
                        }
                        done
                    })
                })
                .collect();
            workers.into_iter().flat_map(|w| w.join().unwrap_or_default()).collect()
        });
        for (i, s) in seen {
            let e = todo[i].1;
            table.entry(s.key.clone()).or_default().add(e);
            t.entries.add(e);
            if e.kind == Kind::Resource {
                t.resources.add(e);
            }
            t.encrypted += u64::from(e.encrypted_payload);
            if let Some(on) = s.split_on_chunk {
                if on { split.0 += 1 } else { split.1 += 1 }
            }
            if e.kind == Kind::Resource {
                let size = e.size - e.system.unwrap_or(0);
                if size > 0 {
                    graphics_rows.entry(e.kind_byte).or_default().add(size, &s);
                }
            }
            for p in &s.parts {
                let r = records.entry((p.class, p.version, p.word)).or_default();
                r.0 += 1;
                r.1 += p.bytes;
            }
            let found: Vec<&textures::Texture> =
                s.parts.iter().filter(|p| p.class == Class::Texture).filter_map(|p| p.texture.as_ref()).collect();
            if !found.is_empty() {
                sums.dictionaries += 1;
                *sums.kind_bytes.entry(e.kind_byte).or_default() += 1;
                for x in found {
                    sums.count += 1;
                    sums.bytes += x.bytes;
                    t.texture_bytes += x.bytes;
                    let f = sums.by_format.entry(x.format).or_default();
                    f.0 += 1;
                    f.1 += x.bytes;
                    let c = &mut sums.by_class[size_class(x)];
                    c.0 += 1;
                    c.1 += x.bytes;
                    *sums.shapes.entry((x.shape, x.depth > 1)).or_default() += 1;
                    sums.full_chain += u64::from(u32::from(x.mips) == 16 - x.width.max(x.height).leading_zeros());
                }
            }
        }
        per_file.push((path.clone(), list[0].len, t));
    }
    let seconds = started.elapsed().as_secs_f64();

    println!("{:<9} {:>4} {:<12} {:>9} {:>11} {:>11} {:>11} {:>11}", "kind", "byte", "tag", "count", "stored MiB", "read MiB", "system MiB", "graph. MiB");
    let mut all = Row::default();
    for ((k, b, tag), r) in &table {
        all.merge(r);
        let (system, graphics) = if *k == "resource" { (mib(r.system), mib(r.size - r.system)) } else { ("-".into(), "-".into()) };
        println!("{k:<9} {b:>4} {tag:<12} {:>9} {:>11} {:>11} {system:>11} {graphics:>11}", r.count, mib(r.stored), mib(r.size));
    }
    println!("{:<9} {:>4} {:<12} {:>9} {:>11} {:>11}", "all", "", "", all.count, mib(all.stored), mib(all.size));
    println!();
    println!("per archive: size MiB, entries, nested opened/failed, resources, resource read MiB, graphics share, texture MiB, encrypted");
    let mut resource_bytes = 0;
    for (path, len, t) in &per_file {
        resource_bytes += t.resources.size;
        let share = if t.resources.size > 0 { 100.0 * (t.resources.size - t.resources.system) as f64 / t.resources.size as f64 } else { 0.0 };
        println!(
            "  {:>10} {:>8} {:>5}/{:<3} {:>8} {:>10} {:>5.1}% {:>9} {:>5}  {}",
            mib(*len),
            t.entries.count,
            t.nested,
            t.nested_failed,
            t.resources.count,
            mib(t.resources.size),
            share,
            mib(t.texture_bytes),
            t.encrypted,
            path.display()
        );
    }
    println!();
    println!(
        "resources with a graphics part: a chunk ends where the system part ends in {}, not in {}",
        split.0, split.1
    );
    println!();
    print!("graphics MiB by resource kind byte:\n{:>4} {:>8} {:>10}", "byte", "count", "graphics");
    for c in graphics::CLASSES {
        print!(" {:>9}", c.name());
    }
    println!(" {:>9} {:>9} {:>9} {:>7}", "unread", "unknown", "overlap", "known");
    let mut total = GraphicsRow::default();
    let row = |b: &str, r: &GraphicsRow| {
        print!("{b:>4} {:>8} {:>10}", r.count, mib(r.graphics));
        for x in r.by_class {
            print!(" {:>9}", mib(x));
        }
        let unknown = r.graphics - r.unread - r.explained();
        let share = if r.graphics > 0 { 100.0 * r.explained() as f64 / r.graphics as f64 } else { 0.0 };
        println!(" {:>9} {:>9} {:>9} {share:>6.1}%", mib(r.unread), mib(unknown), mib(r.overlap));
    };
    for (b, r) in &graphics_rows {
        row(&b.to_string(), r);
        total.count += r.count;
        total.graphics += r.graphics;
        total.unread += r.unread;
        total.overlap += r.overlap;
        for (t, x) in total.by_class.iter_mut().zip(r.by_class) {
            *t += x;
        }
    }
    row("all", &total);
    println!("allocations by class, record version and word: count, MiB");
    for ((c, v, w), (n, b)) in &records {
        println!("  {:<9} v{v} {w:#06x}: {n:>9} {:>11}", c.name(), mib(*b));
    }
    println!(
        "textures (shape not 0) in {} resources (record kind bytes {:?}): {}, {} MiB = {:.1}% of all resource bytes; by shape and layered {:?}; {} with every mip down to 1",
        sums.dictionaries,
        sums.kind_bytes,
        sums.count,
        mib(sums.bytes),
        if resource_bytes > 0 { 100.0 * sums.bytes as f64 / resource_bytes as f64 } else { 0.0 },
        sums.shapes,
        sums.full_chain
    );
    let mut formats: Vec<_> = sums.by_format.iter().collect();
    formats.sort_by(|x, y| y.1.1.cmp(&x.1.1));
    for (f, (n, b)) in formats.iter().take(8) {
        println!("  format {f:>3}: {n:>8} textures, {:>10} MiB", mib(*b));
    }
    for (c, (n, b)) in CLASSES.iter().zip(sums.by_class) {
        println!("  top mip {c:>6}: {n:>8} textures, {:>10} MiB", mib(b));
    }
    println!("{} archives, {} entries in {seconds:.1} s ({threads} threads)", per_file.len(), all.count);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(list: &[&str]) -> Result<Args, String> {
        args(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn reads_its_arguments() {
        let a = parse(&["a.rpf", "dir", "--game", "g.exe", "--nested"]).unwrap();
        assert_eq!(a.paths, vec![PathBuf::from("a.rpf"), PathBuf::from("dir")]);
        assert_eq!(a.game, Some(PathBuf::from("g.exe")));
        assert!(a.nested);
        assert!(parse(&[]).is_err());
        assert!(parse(&["a.rpf", "--game"]).is_err());
        assert!(parse(&["a.rpf", "--names"]).is_err());
    }

    #[test]
    fn tags_are_four_letters_or_digits() {
        assert_eq!(tag(b"RDS5\0\0"), Some("RDS5".into()));
        assert_eq!(tag(b"\x10\0\0\x50\0\0\0\0"), None);
        assert_eq!(tag(b"AB"), None);
    }

    #[test]
    fn graphics_bytes_are_classed_once() {
        let part = |class, offset, bytes| Part { class, offset, bytes, texture: None, version: 0, word: 0 };
        let seen = |parts, system_read| Seen { key: ("resource", 2, "-".into()), parts, system_read, split_on_chunk: None };
        let mut r = GraphicsRow::default();
        // Vertices 0..100 and a buffer 50..120 overlapping them; 30 unknown.
        r.add(150, &seen(vec![part(Class::Buffer, 50, 70), part(Class::Vertices, 0, 100)], true));
        r.add(1000, &seen(Vec::new(), false));
        assert_eq!((r.count, r.graphics, r.unread, r.overlap), (2, 1150, 1000, 50));
        let at = |c| graphics::CLASSES.iter().position(|x| *x == c).unwrap();
        assert_eq!((r.by_class[at(Class::Vertices)], r.by_class[at(Class::Buffer)]), (100, 20));
        assert_eq!(r.explained(), 120);
    }

    #[test]
    fn sizes_fall_into_classes() {
        let t = |w, h| textures::Texture { format: 71, width: w, height: h, depth: 1, mips: 1, shape: 1, offset: 0, bytes: 0 };
        assert_eq!(size_class(&t(256, 16)), 0);
        assert_eq!(size_class(&t(64, 257)), 1);
        assert_eq!(size_class(&t(2048, 2048)), 3);
        assert_eq!(size_class(&t(4096, 8)), 4);
    }
}
