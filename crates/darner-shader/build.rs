//! Lists every `DARNER_*` switch the translator reads, for the shader cache
//! key (`darner-gpu`'s `shader_cache`), whose values join the key at run time.
//! Reads only this crate's `src` folder; writes nothing but cargo directives.

use std::path::{Path, PathBuf};

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

fn main() {
    // Read when the script runs, not baked in when it is compiled: worktrees sharing a target
    // folder can be given one compiled script, which then scanned another tree's sources (the
    // switch list missed DARNER_LEGACY_FINITE and three more).
    let src = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR")).join("src");
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=Cargo.toml");
    let mut list = Vec::new();
    files(&src, &mut list);
    list.sort();
    let mut switches = std::collections::BTreeSet::new();
    for p in &list {
        let text = std::fs::read(p).unwrap_or_default();
        let s = String::from_utf8_lossy(&text);
        let mut rest = &s[..];
        while let Some(at) = rest.find("\"DARNER_") {
            let tail = &rest[at + 1..];
            let end = tail
                .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                .unwrap_or(tail.len());
            if tail[end..].starts_with('"') {
                switches.insert(tail[..end].to_string());
            }
            rest = &tail[end..];
        }
    }
    let joined: Vec<_> = switches.into_iter().collect();
    println!("cargo:rustc-env=DARNER_SHADER_SWITCHES={}", joined.join(","));
}
