//! In-process display language. Protocol text and saved option values are kept in English.

use std::borrow::Cow;
use std::fmt::Display;
use std::sync::OnceLock;

pub const LANGUAGE: &str = "DARNER_MENU_LANGUAGE";

struct Catalog {
    tag: &'static str,
    name: &'static str,
    aliases: &'static [&'static str],
    messages: &'static [(&'static str, &'static str)],
}

impl Catalog {
    fn message(&self, key: &str) -> Option<&'static str> {
        let index = self.messages.binary_search_by_key(&key, |&(key, _)| key).ok()?;
        Some(self.messages[index].1)
    }
}

include!(concat!(env!("OUT_DIR"), "/locales.rs"));

static SELECTED: OnceLock<Option<&Catalog>> = OnceLock::new();

fn find(tag: &str) -> Option<&'static Catalog> {
    let tag = tag.trim().split(['.', '@']).next().unwrap_or_default();
    let tag = if tag.contains('_') { Cow::Owned(tag.replace('_', "-")) } else { Cow::Borrowed(tag) };
    let mut candidate = tag.as_ref();
    loop {
        if let Some(locale) = CATALOGS.iter()
            .find(|locale| locale.tag.eq_ignore_ascii_case(candidate))
            .or_else(|| CATALOGS.iter().find(|locale| locale.aliases.iter().any(|alias| alias.eq_ignore_ascii_case(candidate))))
        {
            return Some(locale);
        }
        (candidate, _) = candidate.rsplit_once('-')?;
    }
}

pub fn languages() -> impl Iterator<Item = (&'static str, &'static str)> {
    CATALOGS.iter().map(|locale| (locale.tag, locale.name))
}

pub fn language_tag(tag: &str) -> Option<&'static str> {
    find(tag).map(|locale| locale.tag)
}

pub fn saved_language() -> Option<String> {
    let home = || crate::config::home_override().or_else(|| {
        std::env::var_os("LOCALAPPDATA").map(|dir| std::path::PathBuf::from(dir).join("darner"))
    }).map(|dir| dir.join("darner-settings.txt"));
    let read = |file: std::path::PathBuf| {
        std::fs::read_to_string(file).ok()?.trim_start_matches('\u{feff}').lines().rev()
            .filter_map(|line| line.split_once('='))
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(LANGUAGE))
            .map(|(_, value)| value.trim().to_owned())
    };
    std::env::var_os("DARNER_MENU_FILE").and_then(|file| read(file.into()))
        .or_else(|| home().and_then(read))
}

pub fn initialize(explicit: Option<&str>) {
    SELECTED.get_or_init(|| {
        let specified = explicit.map(str::trim).filter(|tag| !tag.is_empty());
        let env = specified.is_none().then(|| std::env::var(LANGUAGE).ok()).flatten();
        let chosen = specified.or_else(|| env.as_deref().map(str::trim).filter(|tag| !tag.is_empty()));
        let saved = chosen.is_none().then(saved_language).flatten();
        match chosen.or_else(|| saved.as_deref().filter(|tag| !tag.is_empty())) {
            Some(tag) if !tag.eq_ignore_ascii_case("auto") && !tag.eq_ignore_ascii_case("system") => find(tag),
            _ => system_languages().iter().find_map(|tag| find(tag)),
        }
    });
}

#[cfg(windows)]
fn system_languages() -> Vec<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserPreferredUILanguages(flags: u32, count: *mut u32, names: *mut u16, size: *mut u32) -> i32;
    }

    const MUI_LANGUAGE_NAME: u32 = 8;
    let (mut count, mut size) = (0, 0);
    // SAFETY: a null buffer queries the required count of UTF-16 units.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, std::ptr::null_mut(), &mut size) } == 0 {
        return Vec::new();
    }
    let mut names = vec![0; size as usize];
    // SAFETY: the UTF-16 output buffer contains size units.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, names.as_mut_ptr(), &mut size) } == 0 {
        return Vec::new();
    }
    names.split(|&unit| unit == 0).take_while(|tag| !tag.is_empty()).map(String::from_utf16_lossy).collect()
}

#[cfg(not(windows))]
fn system_languages() -> Vec<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|tag| !tag.is_empty()))
        .into_iter().collect()
}

pub fn chinese() -> bool {
    SELECTED.get().copied().flatten().is_some_and(|locale| locale.tag == "zh-CN")
}

pub fn lookup(key: &str) -> Option<&'static str> {
    SELECTED.get().copied().flatten().and_then(|locale| locale.message(key))
        .or_else(|| CATALOGS[ENGLISH].message(key))
}

pub fn text(key: &str) -> &str {
    lookup(key).unwrap_or(key)
}

pub fn format(key: &str, args: &[&dyn Display]) -> String {
    use std::fmt::Write;

    let mut message = text(key);
    let mut out = String::with_capacity(message.len());
    while let Some((before, rest)) = message.split_once('{') {
        out.push_str(before);
        if let Some((index, after)) = rest.split_once('}')
            && let Ok(index) = index.parse::<usize>()
            && let Some(value) = args.get(index)
        {
            write!(out, "{value}").unwrap();
            message = after;
        } else {
            out.push('{');
            message = rest;
        }
    }
    out.push_str(message);
    out
}
