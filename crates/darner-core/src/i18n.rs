//! In-process display language. Protocol text and saved option values are kept in English.

use std::borrow::Cow;
use std::fmt::Display;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

pub const LANGUAGE: &str = "DARNER_MENU_LANGUAGE";

/// The port source's name for the same switch, read when [`LANGUAGE`] is unset or empty.
pub const PORTED_LANGUAGE: &str = "DARNER_LANGUAGE";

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

/// The catalog [`set_language`] switched to at run time (an index into
/// `CATALOGS`), or `UNSET`: then the one [`initialize`] chose.
const UNSET: usize = usize::MAX;
static SWITCHED: AtomicUsize = AtomicUsize::new(UNSET);

/// The language in effect: the run-time switch's, else the one chosen at
/// start (`None`: English at lookup).
fn selected() -> Option<&'static Catalog> {
    match SWITCHED.load(Ordering::Acquire) {
        UNSET => SELECTED.get().copied().flatten(),
        index => CATALOGS.get(index),
    }
}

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

#[must_use]
pub fn language_tag(tag: &str) -> Option<&'static str> {
    find(tag).map(|locale| locale.tag)
}

fn parse_saved_language(text: &str) -> Option<String> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .rev()
        .filter_map(|line| line.split_once('='))
        .find(|(key, _)| key.trim().eq_ignore_ascii_case(LANGUAGE))
        .map(|(_, value)| value.trim().to_owned())
}

#[must_use]
pub fn saved_language() -> Option<String> {
    let home = || crate::config::home_override().or_else(|| {
        std::env::var_os("LOCALAPPDATA").map(|dir| std::path::PathBuf::from(dir).join("darner"))
    }).map(|dir| dir.join("darner-settings.txt"));
    let read = |file: std::path::PathBuf| {
        std::fs::read_to_string(file).ok().and_then(|text| parse_saved_language(&text))
    };
    std::env::var_os("DARNER_MENU_FILE").and_then(|file| read(file.into()))
        .or_else(|| home().and_then(read))
}

fn select<T: AsRef<str>>(
    explicit: Option<&str>,
    env: Option<&str>,
    saved: Option<&str>,
    system: impl IntoIterator<Item = T>,
) -> Option<&'static Catalog> {
    fn non_empty(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|tag| !tag.is_empty())
    }
    match non_empty(explicit).or_else(|| non_empty(env)).or_else(|| non_empty(saved)) {
        Some(tag) if !tag.eq_ignore_ascii_case("auto") && !tag.eq_ignore_ascii_case("system") => find(tag),
        _ => system.into_iter().find_map(|tag| find(tag.as_ref())),
    }
}

pub fn initialize(explicit: Option<&str>) {
    SELECTED.get_or_init(|| {
        let specified = explicit.map(str::trim).filter(|tag| !tag.is_empty());
        let env = specified.is_none().then(|| {
            std::env::var(LANGUAGE).ok().filter(|tag| !tag.trim().is_empty())
                .or_else(|| std::env::var(PORTED_LANGUAGE).ok())
        }).flatten();
        let has_env = env.as_deref().is_some_and(|tag| !tag.trim().is_empty());
        let saved = (specified.is_none() && !has_env).then(saved_language).flatten();
        let system = std::iter::once_with(system_languages).flatten();
        select(specified, env.as_deref(), saved.as_deref(), system)
    });
}

/// Switches the active language at run time (for example from a settings
/// menu). `None`, `"auto"` or `"system"` take the system's language; an
/// unknown tag takes English.
pub fn set_language(tag: Option<&str>) {
    let catalog = select(tag, None, None, std::iter::once_with(system_languages).flatten());
    let index = catalog
        .and_then(|catalog| CATALOGS.iter().position(|c| std::ptr::eq(c, catalog)))
        .unwrap_or(ENGLISH);
    SWITCHED.store(index, Ordering::Release);
}

/// The display name of the catalog `tag` names (`Deutsch`, `简体中文`).
#[must_use]
pub fn language_name(tag: &str) -> Option<&'static str> {
    find(tag).map(|locale| locale.name)
}

/// The tag of the language in effect (`en` when none was found).
#[must_use]
pub fn language() -> &'static str {
    selected().unwrap_or(&CATALOGS[ENGLISH]).tag
}

#[cfg(windows)]
fn system_languages() -> Vec<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserPreferredUILanguages(flags: u32, count: *mut u32, names: *mut u16, size: *mut u32) -> i32;
        fn GetUserDefaultLocaleName(name: *mut u16, len: i32) -> i32;
    }

    const MUI_LANGUAGE_NAME: u32 = 8;
    const LOCALE_NAME_MAX_LENGTH: usize = 85;
    let (mut count, mut size) = (0, 0);
    // SAFETY: a null buffer queries the required count of UTF-16 units.
    let ok = unsafe {
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &raw mut count, std::ptr::null_mut(), &raw mut size)
    } != 0;
    if ok && size > 0 {
        let mut names = vec![0; size as usize];
        // SAFETY: the UTF-16 output buffer contains size units.
        if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &raw mut count, names.as_mut_ptr(), &raw mut size) } != 0 {
            let list: Vec<String> = names
                .split(|&unit| unit == 0)
                .take_while(|tag| !tag.is_empty())
                .map(String::from_utf16_lossy)
                .collect();
            if !list.is_empty() {
                return list;
            }
        }
    }
    let mut locale = [0u16; LOCALE_NAME_MAX_LENGTH];
    // SAFETY: `locale` is a valid writable buffer of `LOCALE_NAME_MAX_LENGTH` UTF-16 code units.
    let written = unsafe { GetUserDefaultLocaleName(locale.as_mut_ptr(), LOCALE_NAME_MAX_LENGTH as i32) };
    if written > 1 {
        let end = (written as usize).saturating_sub(1).min(locale.len());
        let tag = String::from_utf16_lossy(&locale[..end]);
        if !tag.is_empty() {
            return vec![tag];
        }
    }
    Vec::new()
}

#[cfg(not(windows))]
fn system_languages() -> Vec<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|tag| !tag.is_empty()))
        .into_iter().collect()
}

#[must_use]
pub fn chinese() -> bool {
    selected().is_some_and(|locale| locale.tag == "zh-CN")
}

#[must_use]
pub fn lookup(key: &str) -> Option<&'static str> {
    lookup_in(selected(), key)
}

#[must_use]
pub fn text(key: &str) -> &str {
    lookup(key).unwrap_or(key)
}

fn lookup_in(selected: Option<&'static Catalog>, key: &str) -> Option<&'static str> {
    selected.and_then(|locale| locale.message(key))
        .or_else(|| CATALOGS[ENGLISH].message(key))
}

fn format_template(mut message: &str, args: &[&dyn Display]) -> String {
    use std::fmt::Write;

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

pub fn format(key: &str, args: &[&dyn Display]) -> String {
    format_template(text(key), args)
}

/// Terminal / overlay column width of a single Unicode scalar value:
/// 2 for CJK / full-width characters, 1 for ASCII and European Latin.
#[must_use]
pub const fn char_width(c: char) -> usize {
    let cp = c as u32;
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x2FFFD
    ) {
        2
    } else {
        1
    }
}

/// Total overlay column width of `text`.
pub fn display_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// Identifies a language-specific voice/localization archive path and maps it to a canonical
/// language tag (`"en"`, `"fr"`, `"zh-CN"`, etc.). Shared font/UI atlases and common/update
/// archives always return `None` so non-Latin fonts render immediately after hot-swapping.
#[must_use]
pub fn language_pack_of(path: &str) -> Option<&'static str> {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(lower.as_str());
    if file.is_empty()
        || ["font", "glyph", "atlas", "scaleform", "hud", "_ui", "ui_", "common", "shader", "update", "menu"]
            .iter()
            .any(|exempt| lower.contains(exempt))
    {
        return None;
    }
    let is_lang_container = ["speech", "voice", "audio", "sfx", "loc", "lang", "subtitle"]
        .iter()
        .any(|marker| lower.contains(marker));
    if !is_lang_container {
        return None;
    }
    if lower.contains("chinese_traditional") || lower.contains("tchinese") {
        return Some("zh-TW");
    }
    if lower.contains("chinese_simplified") || lower.contains("schinese") {
        return Some("zh-CN");
    }
    let stem = file.split('.').next().unwrap_or(file);
    for token in lower
        .split(['/', '_', '-'])
        .chain(stem.split(['_', '-']))
    {
        let token = token.split('.').next().unwrap_or(token);
        match token {
            "english" | "american" | "en" | "enus" => return Some("en"),
            "french" | "francais" | "fr" | "frfr" => return Some("fr"),
            "german" | "deutsch" | "de" | "dede" => return Some("de"),
            "spanish" | "espanol" | "mexican" | "es" | "eses" | "esmx" => return Some("es"),
            "italian" | "italiano" | "it" | "itit" => return Some("it"),
            "japanese" | "nihongo" | "ja" | "jp" | "jajp" => return Some("ja"),
            "korean" | "ko" | "kr" | "kokr" => return Some("ko"),
            "polish" | "polski" | "pl" | "plpl" => return Some("pl"),
            "portuguese" | "brazilian" | "pt" | "ptbr" => return Some("pt-BR"),
            "russian" | "ru" | "ruru" => return Some("ru"),
            "turkish" | "tr" | "trtr" => return Some("tr"),
            "chinese" | "zh" | "zhcn" | "chs" => return Some("zh-CN"),
            "zhtw" | "cht" => return Some("zh-TW"),
            _ => {}
        }
    }
    None
}

/// Returns `true` if `path` belongs to an inactive localization/voice archive that should start
/// as a cold stub (keeping English fallback + the active language pack warm).
#[must_use]
pub fn is_cold_language_pack(path: &str) -> bool {
    let Some(pack) = language_pack_of(path) else {
        return false;
    };
    pack != "en" && !pack.eq_ignore_ascii_case(language())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn tags_normalise_separators_encodings_aliases_and_subtags() {
        assert_eq!(language_tag("en"), Some("en"));
        assert_eq!(language_tag("en-GB"), Some("en"));
        assert_eq!(language_tag("en_US.UTF-8"), Some("en"));
        assert_eq!(language_tag("en-AU"), Some("en"));
        assert_eq!(language_tag("de-AT"), Some("de"));
        assert_eq!(language_tag("fr-CA"), Some("fr"));
        assert_eq!(language_tag("es-ES"), Some("es"));
        assert_eq!(language_tag("es_MX.UTF-8"), Some("es"));
        assert_eq!(language_tag("pl-PL"), Some("pl"));
        assert_eq!(language_tag("pt"), Some("pt-BR"));
        assert_eq!(language_tag("pt-BR"), Some("pt-BR"));
        assert_eq!(language_tag("pt_BR.UTF-8"), Some("pt-BR"));
        assert_eq!(language_tag("tr-TR"), Some("tr"));
        assert_eq!(language_tag("zh-Hant-TW"), Some("zh-TW"));
        assert_eq!(language_tag("zh-HK"), Some("zh-TW"));
        assert_eq!(language_tag("ZH_cn.UTF-8@Hans"), Some("zh-CN"));
        assert_eq!(language_tag("zh-CN-u-ca-chinese"), Some("zh-CN"));
        assert_eq!(language_tag("  zh-CN  "), Some("zh-CN"));
        assert_eq!(language_tag(""), None);
        assert_eq!(language_tag("xx-YY"), None);
    }

    #[test]
    fn explicit_overrides_environment_saved_and_system_while_auto_uses_system() {
        let tag = |c: Option<&Catalog>| c.map(|l| l.tag);

        assert_eq!(
            tag(select(Some("en"), Some("zh-CN"), Some("zh-CN"), ["zh-CN"])),
            Some("en")
        );
        assert_eq!(
            tag(select(Some("   "), Some("zh-CN"), Some("en"), ["en"])),
            Some("zh-CN")
        );
        assert_eq!(
            tag(select(None, None, Some("zh-CN"), ["en"])),
            Some("zh-CN")
        );
        assert_eq!(
            tag(select(Some("auto"), Some("en"), Some("en"), ["xx_YY.UTF-8", "zh_CN.UTF-8"])),
            Some("zh-CN")
        );
        assert_eq!(
            tag(select(None, Some("SYSTEM"), Some("en"), ["zh-CN"])),
            Some("zh-CN")
        );
        // An unknown explicit tag falls back to English at lookup rather than picking a different language.
        assert_eq!(
            tag(select(Some("xx-YY"), Some("zh-CN"), Some("zh-CN"), ["zh-CN"])),
            None
        );
    }

    #[test]
    fn saved_settings_strip_bom_and_keep_the_last_language_entry() {
        let settings = "\u{feff}# comment\r\nDARNER_MENU_RES=1440\r\ndarner_menu_language = en \r\nDARNER_MENU_LANGUAGE=zh-CN\r\n";
        assert_eq!(parse_saved_language(settings).as_deref(), Some("zh-CN"));
        assert_eq!(parse_saved_language("DARNER_MENU_RES=1440\n"), None);
    }

    #[test]
    fn untranslated_keys_fall_back_to_english_and_unknown_keys_stay_none() {
        let zh = find("zh-CN").expect("bundled zh-CN catalog");
        let en = &CATALOGS[ENGLISH];
        assert_ne!(lookup_in(Some(zh), "cli.about"), lookup_in(Some(en), "cli.about"));

        let missing_in_zh = en
            .messages
            .iter()
            .map(|&(k, _)| k)
            .find(|&k| zh.message(k).is_none());
        if let Some(key) = missing_in_zh {
            assert_eq!(lookup_in(Some(zh), key), en.message(key));
        }
        assert_eq!(lookup_in(Some(zh), "no.such.key"), None);
    }

    #[test]
    fn templates_replace_numbered_arguments_and_keep_other_braces_literal() {
        assert_eq!(
            format_template("{1} of {0} ({0} again)", &[&"two", &1]),
            "1 of two (two again)"
        );
        assert_eq!(
            format_template("missing {2}, named {name}, trailing {", &[&"a"]),
            "missing {2}, named {name}, trailing {"
        );
    }

    #[test]
    fn display_width_counts_cjk_double_and_latin_single() {
        assert_eq!(display_width("Settings"), 8);
        assert_eq!(display_width("Français / Türkçe / Łódź"), 24);
        assert_eq!(display_width("设置 Settings"), 13);
        assert_eq!(display_width("繁體中文"), 8);
    }

    fn placeholders(text: &str) -> BTreeSet<&str> {
        let mut set = BTreeSet::new();
        let mut rest = text;
        while let Some((_, after_open)) = rest.split_once('{') {
            if let Some((token, after_close)) = after_open.split_once('}') {
                set.insert(token);
                rest = after_close;
            } else {
                break;
            }
        }
        set
    }

    #[test]
    fn every_catalog_is_sorted_unique_and_keeps_english_placeholders() {
        let english = &CATALOGS[ENGLISH];
        let mut seen_names = Vec::<&str>::new();
        for locale in CATALOGS {
            for id in std::iter::once(locale.tag).chain(locale.aliases.iter().copied()) {
                assert!(
                    !seen_names.iter().any(|prev| prev.eq_ignore_ascii_case(id)),
                    "duplicate locale tag or alias {id:?}"
                );
                seen_names.push(id);
            }
            for pair in locale.messages.windows(2) {
                assert!(
                    pair[0].0 < pair[1].0,
                    "{}: unsorted keys {:?} >= {:?}",
                    locale.tag,
                    pair[0].0,
                    pair[1].0
                );
            }
            for &(key, translated) in locale.messages {
                let base = english
                    .message(key)
                    .unwrap_or_else(|| panic!("{}: key {key:?} missing in English", locale.tag));
                assert_eq!(
                    placeholders(translated),
                    placeholders(base),
                    "{}: placeholder mismatch on {key:?}",
                    locale.tag
                );
            }
        }
    }

    #[test]
    fn language_pack_classification_exempts_fonts_and_keeps_english_warm() {
        assert_eq!(language_pack_of(r"G:\x64\audio\sfx\speech_french.rpf"), Some("fr"));
        assert_eq!(language_pack_of(r"G:\audio\speech_american.rpf"), Some("en"));
        assert_eq!(language_pack_of(r"G:\loc\chinese_traditional.rpf"), Some("zh-TW"));
        assert_eq!(language_pack_of(r"G:\fonts\font_lib_efigs.rpf"), None);
        assert_eq!(language_pack_of(r"G:\scaleform\hud_ui_atlas_fr.rpf"), None);
        assert_eq!(language_pack_of(r"G:\x64\levels\japan_city.rpf"), None);
        assert!(!is_cold_language_pack(r"G:\audio\speech_american.rpf"));
        assert!(!is_cold_language_pack(r"G:\fonts\font_lib_jp.rpf"));
    }
}
