//! `darner-convert rpf-list <archive> [--game <exe>] [--nested] [--verify] [--names]`:
//! what an `.rpf` archive holds, read with `darner_repack::rpf`. Prints
//! entry counts by kind and the total stored and read sizes; `--nested` also
//! opens the archives nested in it (one level) and counts their entries
//! apart; `--verify` reads every entry (chunks inflated) on all processors
//! and prints how many read correctly and a checksum over them
//! (`rpf::Checksum`), so two reads of an archive can be compared; `--names`
//! prints one line per entry (its name hash: the archives hold no plain
//! names). `--game` names the game's executable, where the directory keys
//! are found (`rpf::GameExe`); nothing is written anywhere.
//!
//! This program is a window program, so the lines go to the console it was
//! started from (attached) or to a pipe. PowerShell does not wait for a
//! window program: run it as `darner-convert rpf-list ... | Out-Host`.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use darner_repack::rpf::{self, Archive, Compression, Entry, Kind};

/// Entries larger than this are not read by `--verify`; they are counted.
const MAX_READ: u64 = 1 << 30;

struct Args {
    archive: PathBuf,
    game: Option<PathBuf>,
    nested: bool,
    verify: bool,
    names: bool,
}

const USAGE: &str = "usage: darner-convert rpf-list <archive> [--game <exe>] [--nested] [--verify] [--names]";

fn args(list: &[String]) -> Result<Args, String> {
    let mut it = list.iter();
    let mut a = Args { archive: PathBuf::new(), game: None, nested: false, verify: false, names: false };
    let mut archive = None;
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--game" => a.game = Some(PathBuf::from(it.next().ok_or("--game needs the game's executable")?)),
            "--nested" => a.nested = true,
            "--verify" => a.verify = true,
            "--names" => a.names = true,
            other if !other.starts_with("--") && archive.is_none() => archive = Some(PathBuf::from(other)),
            other => return Err(format!("rpf-list: unknown argument: {other}\n{USAGE}")),
        }
    }
    a.archive = archive.ok_or(USAGE)?;
    Ok(a)
}

pub(crate) fn attach_console() {
    // SAFETY: plain Win32 call; failing (no parent console, or a pipe
    // already given) leaves the standard handles as they are.
    unsafe {
        let _ = windows::Win32::System::Console::AttachConsole(windows::Win32::System::Console::ATTACH_PARENT_PROCESS);
    }
}

fn kind(e: &Entry) -> &'static str {
    match e.kind {
        Kind::File => "file",
        Kind::Resource => "resource",
        Kind::Archive => "archive",
    }
}

pub fn main(list: &[String]) -> ExitCode {
    attach_console();
    let a = match args(list) {
        Ok(a) => a,
        Err(why) => {
            eprintln!("{why}");
            return ExitCode::FAILURE;
        }
    };
    match run(&a) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(2),
        Err(e) => {
            eprintln!("rpf-list: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The counts of `e` (entries of one or more archives) under `label`.
fn summary(label: &str, e: &[&Entry]) {
    let count = |k: Kind| e.iter().filter(|x| x.kind == k).count();
    let stored: u64 = e.iter().map(|x| x.stored).sum();
    let size: u64 = e.iter().map(|x| x.size).sum();
    let system: u64 = e.iter().filter_map(|x| x.system).sum();
    let resources: u64 = e.iter().filter(|x| x.kind == Kind::Resource).map(|x| x.size).sum();
    let chunked = e.iter().filter(|x| matches!(x.compression, Compression::Chunks { .. })).count();
    let chunks: usize = e.iter().map(|x| x.chunks.len()).sum();
    println!(
        "{label} entries: {} (files {}, resources {}, nested archives {})",
        e.len(),
        count(Kind::File),
        count(Kind::Resource),
        count(Kind::Archive)
    );
    println!(
        "{label} sizes: stored {stored} bytes, read {size} bytes; resources: system {system}, graphics {}",
        resources - system
    );
    println!(
        "{label} storage: stored {}, deflate {}, chunked {chunked} ({chunks} chunks); payload-encrypted (not read) {}",
        e.iter().filter(|x| x.compression == Compression::Stored).count(),
        e.iter().filter(|x| x.compression == Compression::Deflate).count(),
        e.iter().filter(|x| x.encrypted_payload).count()
    );
}

/// Whether every entry read was read correctly.
fn run(a: &Args) -> Result<bool, String> {
    let keys: Box<dyn rpf::KeySource> = match &a.game {
        Some(exe) => Box::new(rpf::GameExe::new(exe)),
        None => Box::new(rpf::NoKeys),
    };
    let started = Instant::now();
    let top = Archive::open(&a.archive, keys.as_ref()).map_err(|e| format!("{e:#}"))?;
    let opened = started.elapsed();
    let keyed = match top.key {
        Some((k, n)) => format!("encrypted, key {} of {n} candidates", k + 1),
        None => "plain".into(),
    };
    println!("archive: {} bytes; directory {keyed}; opened in {:.1} ms", top.len, opened.as_secs_f64() * 1e3);
    summary("archive", &top.entries.iter().collect::<Vec<_>>());

    // Archive 0 is the one named; the nested ones follow.
    let mut archives = vec![top];
    if a.nested {
        let started = Instant::now();
        let (mut opened, mut failed) = (Vec::new(), Vec::new());
        for x in archives[0].entries.iter().filter(|x| x.kind == Kind::Archive) {
            match archives[0].nested(x, keys.as_ref()) {
                Ok(n) => opened.push(n),
                Err(e) => failed.push((x.index, format!("{e:#}"))),
            }
        }
        println!(
            "nested: {} archives opened, {} not, in {:.1} ms",
            opened.len(),
            failed.len(),
            started.elapsed().as_secs_f64() * 1e3
        );
        for (index, why) in failed.iter().take(8) {
            println!("  nested archive in entry {index}: {why}");
        }
        archives.extend(opened);
        summary("nested", &archives[1..].iter().flat_map(|n| &n.entries).collect::<Vec<_>>());
    }
    if a.names {
        for (i, archive) in archives.iter().enumerate() {
            for x in &archive.entries {
                let name = x.name_hash.map_or("-".into(), |h| format!("{h:016x}"));
                let split = x.system.map_or(String::new(), |s| format!(" (system {s}, graphics {})", x.size - s));
                println!(
                    "{i:4} {:6} {:8} {name} at {:#x} stored {} size {}{split} {:?}",
                    x.index,
                    kind(x),
                    x.offset,
                    x.stored,
                    x.size,
                    x.compression
                );
            }
        }
    }
    if !a.verify {
        return Ok(true);
    }

    // Every entry read on all processors; digests combined in order. A
    // nested archive opened is checked through its entries, not as bytes.
    let started = Instant::now();
    let readable = |i: usize, x: &Entry| {
        !x.encrypted_payload && x.size.max(x.stored) <= MAX_READ && !(a.nested && i == 0 && x.kind == Kind::Archive)
    };
    let todo: Vec<(usize, &Entry)> =
        archives.iter().enumerate().flat_map(|(i, n)| n.entries.iter().map(move |x| (i, x))).filter(|&(i, x)| readable(i, x)).collect();
    let skipped_large = archives
        .iter()
        .enumerate()
        .flat_map(|(i, n)| n.entries.iter().map(move |x| (i, x)))
        .filter(|&(i, x)| !x.encrypted_payload && x.size.max(x.stored) > MAX_READ && !(a.nested && i == 0 && x.kind == Kind::Archive))
        .count();
    let encrypted = archives.iter().flat_map(|n| &n.entries).filter(|x| x.encrypted_payload).count();
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    type Done = ((usize, usize), Result<(u64, [u8; 32]), String>);
    let mut results: Vec<Done> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&(n, x)) = todo.get(i) else { break };
                        let r = archives[n].read(x).map(|b| (b.len() as u64, rpf::digest(&b))).map_err(|e| format!("{e:#}"));
                        done.push(((n, x.index), r));
                    }
                    done
                })
            })
            .collect();
        workers.into_iter().flat_map(|w| w.join().unwrap_or_default()).collect()
    });
    results.sort_by_key(|r| r.0);
    let mut checksum = rpf::Checksum::default();
    let (mut ok, mut bytes, mut failed) = (0usize, 0u64, Vec::new());
    for ((n, index), r) in &results {
        match r {
            Ok((len, digest)) => {
                ok += 1;
                bytes += len;
                checksum.add_digest(n << 32 | index, *len, *digest);
            }
            Err(why) => failed.push((*n, *index, why)),
        }
    }
    let seconds = started.elapsed().as_secs_f64();
    println!(
        "verify: read correctly {ok}, failed {}, payload-encrypted skipped {encrypted}, over {} MiB skipped {skipped_large}; {bytes} bytes in {seconds:.2} s ({:.0} MB/s, {threads} threads)",
        failed.len(),
        MAX_READ >> 20,
        bytes as f64 / seconds / 1e6
    );
    println!("checksum: {}", checksum.hex());
    for (n, index, why) in failed.iter().take(8) {
        println!("  archive {n} entry {index}: {why}");
    }
    Ok(failed.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(list: &[&str]) -> Result<Args, String> {
        args(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn reads_its_arguments() {
        let a = parse(&["x.rpf", "--game", "g.exe", "--verify", "--nested"]).unwrap();
        assert_eq!(a.archive, PathBuf::from("x.rpf"));
        assert_eq!(a.game, Some(PathBuf::from("g.exe")));
        assert!(a.verify && a.nested && !a.names);
        assert!(parse(&[]).is_err());
        assert!(parse(&["x.rpf", "--game"]).is_err());
        assert!(parse(&["x.rpf", "y.rpf"]).is_err());
    }
}
