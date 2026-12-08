use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::Path;

#[derive(serde::Deserialize)]
struct Locale {
    tag: String,
    name: String,
    #[serde(default)]
    aliases: Vec<String>,
    messages: BTreeMap<String, String>,
}

fn main() {
    let dir = Path::new("../../locales");
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "json"))
        .collect();
    files.sort();
    // (A changed file inside the folder does not always change the folder's
    // own time stamp, so each catalog is watched too.)
    for path in &files {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let locales: Vec<Locale> = files.iter().map(|path| {
        serde_json::from_slice(&std::fs::read(path).unwrap())
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }).collect();
    let english = locales.iter().position(|locale| locale.tag == "en").expect("missing English catalog");
    let mut output = format!("const ENGLISH: usize = {english};\nconst CATALOGS: &[Catalog] = &[\n");
    for (i, locale) in locales.iter().enumerate() {
        let path = &files[i];
        assert!(!locale.tag.trim().is_empty() && !locale.name.trim().is_empty(), "{}: missing language tag or name", path.display());
        assert!(
            !locales[..i].iter().any(|other| other.tag.eq_ignore_ascii_case(&locale.tag)),
            "{}: duplicate language tag {:?}", path.display(), locale.tag,
        );
        writeln!(
            output, "Catalog {{ tag: {:?}, name: {:?}, aliases: &{:?}, messages: &[",
            locale.tag, locale.name, locale.aliases
        ).unwrap();
        for (key, text) in &locale.messages {
            assert!(
                key.contains('.') && key.split('.').all(|part| !part.is_empty() &&
                    part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')),
                "{}: invalid message key {key:?}", path.display(),
            );
            assert!(
                locales[english].messages.contains_key(key),
                "{}: message key {key:?} has no English text", path.display(),
            );
            writeln!(output, "({key:?}, {text:?}),").unwrap();
        }
        output.push_str("]},\n");
    }
    output.push_str("];\n");
    let out = std::env::var_os("OUT_DIR").unwrap();
    std::fs::write(Path::new(&out).join("locales.rs"), output).unwrap();
}
