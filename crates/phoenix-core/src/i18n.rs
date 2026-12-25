//! Internationalization (i18n) catalog engine shared across Phoenix crates.
//!
//! Embeds canonical JSON catalogs for English (`en`) plus 10 global languages (`zh-Hans`,
//! `zh-Hant`, `ja`, `ko`, `es`, `de`, `fr`, `pt-BR`, `ru`, `it`), parses each catalog lazily
//! on first use via [`OnceLock`], and falls back to English for any missing key.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

/// Supported UI locales plus [`Locale::System`] for OS-derived resolution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Locale {
    #[default]
    #[serde(rename = "system")]
    System,
    #[serde(rename = "en")]
    En,
    #[serde(rename = "zh-Hans")]
    ZhHans,
    #[serde(rename = "zh-Hant")]
    ZhHant,
    #[serde(rename = "ja")]
    Ja,
    #[serde(rename = "ko")]
    Ko,
    #[serde(rename = "es")]
    Es,
    #[serde(rename = "de")]
    De,
    #[serde(rename = "fr")]
    Fr,
    #[serde(rename = "pt-BR")]
    PtBr,
    #[serde(rename = "ru")]
    Ru,
    #[serde(rename = "it")]
    It,
}

impl Locale {
    /// All 11 concrete language locales in display order.
    pub const ALL_LANGUAGES: [Locale; 11] = [
        Self::En,
        Self::ZhHans,
        Self::ZhHant,
        Self::Ja,
        Self::Ko,
        Self::Es,
        Self::De,
        Self::Fr,
        Self::PtBr,
        Self::Ru,
        Self::It,
    ];

    /// All 12 selectable choices in settings (`System` followed by every concrete language).
    pub const ALL_CHOICES: [Locale; 12] = [
        Self::System,
        Self::En,
        Self::ZhHans,
        Self::ZhHant,
        Self::Ja,
        Self::Ko,
        Self::Es,
        Self::De,
        Self::Fr,
        Self::PtBr,
        Self::Ru,
        Self::It,
    ];

    /// Canonical BCP-47 tag (or `"system"` for [`Locale::System`]).
    pub const fn tag(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::En => "en",
            Self::ZhHans => "zh-Hans",
            Self::ZhHant => "zh-Hant",
            Self::Ja => "ja",
            Self::Ko => "ko",
            Self::Es => "es",
            Self::De => "de",
            Self::Fr => "fr",
            Self::PtBr => "pt-BR",
            Self::Ru => "ru",
            Self::It => "it",
        }
    }

    /// Native display name shown in language pickers.
    pub const fn native_name(self) -> &'static str {
        match self {
            Self::System => "System Default",
            Self::En => "English",
            Self::ZhHans => "简体中文",
            Self::ZhHant => "繁體中文",
            Self::Ja => "日本語",
            Self::Ko => "한국어",
            Self::Es => "Español",
            Self::De => "Deutsch",
            Self::Fr => "Français",
            Self::PtBr => "Português (Brasil)",
            Self::Ru => "Русский",
            Self::It => "Italiano",
        }
    }

    /// Parses an exact or case-insensitive canonical tag (`"system"`, `"en"`, `"zh-Hans"`, …).
    pub fn from_tag(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("system") {
            return Some(Self::System);
        }
        let norm = trimmed.replace('_', "-").to_ascii_lowercase();
        match norm.as_str() {
            "en" => Some(Self::En),
            "zh-hans" | "zh-cn" | "zh-sg" => Some(Self::ZhHans),
            "zh-hant" | "zh-tw" | "zh-hk" | "zh-mo" => Some(Self::ZhHant),
            "ja" => Some(Self::Ja),
            "ko" => Some(Self::Ko),
            "es" => Some(Self::Es),
            "de" => Some(Self::De),
            "fr" => Some(Self::Fr),
            "pt-br" | "pt" => Some(Self::PtBr),
            "ru" => Some(Self::Ru),
            "it" => Some(Self::It),
            _ => None,
        }
    }

    /// Converts a persisted optional language preference into a [`Locale`].
    /// `None`, empty strings, `"system"`, and unrecognized values yield [`Locale::System`].
    pub fn from_preference(pref: Option<&str>) -> Self {
        pref.and_then(Self::from_tag).unwrap_or(Self::System)
    }

    /// Resolves [`Locale::System`] into a concrete language locale; returns concrete locales as-is.
    pub fn resolve(self) -> Self {
        match self {
            Self::System => resolve_system_locale(),
            concrete => concrete,
        }
    }
}

/// Strips POSIX encoding (`.UTF-8`) and modifier (`@euro`) suffixes, then returns `None` for
/// empty, `"C"`, `"POSIX"`, or unrecognized language tags.
fn try_resolve_locale_tag(tag: &str) -> Option<Locale> {
    let cleaned = tag
        .trim()
        .split('.')
        .next()
        .unwrap_or("")
        .split('@')
        .next()
        .unwrap_or("")
        .trim();
    if cleaned.is_empty()
        || cleaned.eq_ignore_ascii_case("c")
        || cleaned.eq_ignore_ascii_case("posix")
    {
        return None;
    }

    let normalized = cleaned.replace('_', "-").to_ascii_lowercase();
    let mut parts = normalized.split('-').filter(|p| !p.is_empty());
    let lang = parts.next()?;
    let rest: Vec<&str> = parts.collect();

    match lang {
        "en" => Some(Locale::En),
        "zh" => {
            if rest.contains(&"hans") {
                Some(Locale::ZhHans)
            } else if rest.contains(&"hant")
                || rest.contains(&"tw")
                || rest.contains(&"hk")
                || rest.contains(&"mo")
            {
                Some(Locale::ZhHant)
            } else {
                Some(Locale::ZhHans)
            }
        }
        "ja" => Some(Locale::Ja),
        "ko" => Some(Locale::Ko),
        "es" => Some(Locale::Es),
        "de" => Some(Locale::De),
        "fr" => Some(Locale::Fr),
        "pt" => Some(Locale::PtBr),
        "ru" => Some(Locale::Ru),
        "it" => Some(Locale::It),
        _ => None,
    }
}

/// Resolves a BCP-47 or POSIX locale tag (such as `"zh-CN"`, `"zh_TW.UTF-8"`, `"pt-PT"`,
/// `"ja-JP"`, `"de_DE@euro"`) into one of the 11 concrete [`Locale`] variants, defaulting
/// to [`Locale::En`] for empty, `"C"`, `"POSIX"`, or unsupported tags.
pub fn resolve_locale_tag(tag: &str) -> Locale {
    try_resolve_locale_tag(tag).unwrap_or(Locale::En)
}

/// Resolves the first supported locale across prioritized POSIX locale values (each of which may
/// be a colon-separated fallback list such as `LANGUAGE=sv:ja`), then native OS locale tags
/// (such as BCP-47 tags from macOS CoreFoundation or Windows Win32), falling back to
/// [`Locale::En`].
fn resolve_locale_candidates<'a>(
    env_values: impl IntoIterator<Item = &'a str>,
    native_locales: impl IntoIterator<Item = &'a str>,
) -> Locale {
    for val in env_values {
        for candidate in val.split(':') {
            if let Some(locale) = try_resolve_locale_tag(candidate) {
                return locale;
            }
        }
    }
    for tag in native_locales {
        if let Some(locale) = try_resolve_locale_tag(tag) {
            return locale;
        }
    }
    Locale::En
}

/// Resolves the first supported locale across prioritized POSIX locale values (each of which may
/// be a colon-separated fallback list such as `LANGUAGE=sv:ja`), falling back to [`Locale::En`].
#[cfg(test)]
fn resolve_locale_from_env_values<'a>(values: impl IntoIterator<Item = &'a str>) -> Locale {
    resolve_locale_candidates(values, std::iter::empty())
}

/// Parses a Windows UTF-16 double-NUL-terminated `PZZWSTR` buffer (as returned by
/// `GetUserPreferredUILanguages`) into non-empty locale tags.
#[cfg(any(target_os = "windows", test))]
fn parse_windows_multi_sz_utf16(buf: &[u16]) -> Vec<String> {
    let mut out = Vec::new();
    for segment in buf.split(|&c| c == 0) {
        if segment.is_empty() {
            break;
        }
        let tag = String::from_utf16_lossy(segment);
        let trimmed = tag.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    out
}

#[cfg(target_os = "windows")]
fn native_os_locales() -> Vec<String> {
    const MUI_LANGUAGE_NAME: u32 = 0x08;
    // LOCALE_NAME_MAX_LENGTH is 85 UTF-16 code units (including NUL terminator).
    const LOCALE_NAME_MAX_LENGTH: usize = 85;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserPreferredUILanguages(
            dw_flags: u32,
            pul_num_languages: *mut u32,
            pwsz_languages_buffer: *mut u16,
            pcch_languages_buffer: *mut u32,
        ) -> i32;
        fn GetUserDefaultLocaleName(lp_locale_name: *mut u16, cch_locale_name: i32) -> i32;
    }

    let mut out = Vec::new();

    let mut num_languages: u32 = 0;
    let mut buf_len: u32 = 0;
    // SAFETY: Querying the required buffer length with a null buffer pointer is documented by Win32.
    let ok = unsafe {
        GetUserPreferredUILanguages(
            MUI_LANGUAGE_NAME,
            &mut num_languages,
            std::ptr::null_mut(),
            &mut buf_len,
        )
    };
    if ok != 0 && buf_len > 1 && buf_len <= 65_536 {
        let mut buf = vec![0u16; buf_len as usize];
        // SAFETY: `buf` is a valid writable buffer of `buf_len` UTF-16 code units.
        let filled = unsafe {
            GetUserPreferredUILanguages(
                MUI_LANGUAGE_NAME,
                &mut num_languages,
                buf.as_mut_ptr(),
                &mut buf_len,
            )
        };
        if filled != 0 {
            let used = (buf_len as usize).min(buf.len());
            out.extend(parse_windows_multi_sz_utf16(&buf[..used]));
        }
    }

    let mut locale_buf = [0u16; LOCALE_NAME_MAX_LENGTH];
    // SAFETY: `locale_buf` is a valid writable buffer of `LOCALE_NAME_MAX_LENGTH` UTF-16 code units.
    let len =
        unsafe { GetUserDefaultLocaleName(locale_buf.as_mut_ptr(), LOCALE_NAME_MAX_LENGTH as i32) };
    if len > 1 {
        let slice = &locale_buf[..(len as usize).min(locale_buf.len())];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        let tag = String::from_utf16_lossy(&slice[..end]);
        let trimmed = tag.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }

    out
}

#[cfg(target_os = "macos")]
fn native_os_locales() -> Vec<String> {
    use std::ffi::{CStr, c_char, c_void};

    type CFTypeRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFLocaleRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFIndex = isize;
    type CFStringEncoding = u32;
    type Boolean = u8;

    const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFLocaleCopyPreferredLanguages() -> CFArrayRef;
        fn CFLocaleCopyCurrent() -> CFLocaleRef;
        fn CFLocaleGetIdentifier(locale: CFLocaleRef) -> CFStringRef;
        fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
        fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> CFTypeRef;
        fn CFStringGetCString(
            the_string: CFStringRef,
            buffer: *mut c_char,
            buffer_size: CFIndex,
            encoding: CFStringEncoding,
        ) -> Boolean;
        fn CFRelease(cf: CFTypeRef);
    }

    let read_cf_string = |cf_str: CFStringRef| -> Option<String> {
        if cf_str.is_null() {
            return None;
        }
        let mut buf = [0u8; 128];
        // SAFETY: `buf` is a valid writable buffer of `buf.len()` bytes; `CFStringGetCString`
        // NUL-terminates the UTF-8 output whenever it returns non-zero.
        let ok = unsafe {
            CFStringGetCString(
                cf_str,
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len() as CFIndex,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return None;
        }
        // SAFETY: `CFStringGetCString` guarantees NUL termination on success.
        let raw = unsafe { CStr::from_ptr(buf.as_ptr().cast::<c_char>()) }
            .to_str()
            .ok()?;
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    };

    let mut out = Vec::new();
    // SAFETY: Returns a newly retained CFArray of CFString (or null) released below.
    let langs = unsafe { CFLocaleCopyPreferredLanguages() };
    if !langs.is_null() {
        // SAFETY: `langs` is a valid CFArrayRef.
        let count = unsafe { CFArrayGetCount(langs) };
        for i in 0..count {
            // SAFETY: `0 <= i < count` and elements are CFStringRefs owned by `langs`.
            let item = unsafe { CFArrayGetValueAtIndex(langs, i) };
            if let Some(tag) = read_cf_string(item) {
                out.push(tag);
            }
        }
        // SAFETY: `langs` follows the CoreFoundation Copy rule and must be released once.
        unsafe { CFRelease(langs) };
    }

    if out.is_empty() {
        // SAFETY: Returns a newly retained CFLocaleRef (or null) released below.
        let current = unsafe { CFLocaleCopyCurrent() };
        if !current.is_null() {
            // SAFETY: `current` is a valid CFLocaleRef; identifier follows the Get rule.
            let ident = unsafe { CFLocaleGetIdentifier(current) };
            if let Some(tag) = read_cf_string(ident) {
                out.push(tag);
            }
            // SAFETY: `current` follows the CoreFoundation Copy rule and must be released once.
            unsafe { CFRelease(current) };
        }
    }

    out
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn native_os_locales() -> Vec<String> {
    Vec::new()
}

/// Detects the current process/system locale from standard POSIX locale environment variables
/// (`LC_ALL`, `LC_MESSAGES`, `LANG`, `LANGUAGE`) and native OS locale APIs on macOS
/// (CoreFoundation) and Windows (Win32), falling back to [`Locale::En`].
pub fn resolve_system_locale() -> Locale {
    let env_values: Vec<String> = ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"]
        .into_iter()
        .filter_map(|var| std::env::var(var).ok())
        .collect();
    let native_locales = native_os_locales();
    resolve_locale_candidates(
        env_values.iter().map(String::as_str),
        native_locales.iter().map(String::as_str),
    )
}

const RAW_EN: &str = include_str!("../locales/en.json");
const RAW_ZH_HANS: &str = include_str!("../locales/zh-Hans.json");
const RAW_ZH_HANT: &str = include_str!("../locales/zh-Hant.json");
const RAW_JA: &str = include_str!("../locales/ja.json");
const RAW_KO: &str = include_str!("../locales/ko.json");
const RAW_ES: &str = include_str!("../locales/es.json");
const RAW_DE: &str = include_str!("../locales/de.json");
const RAW_FR: &str = include_str!("../locales/fr.json");
const RAW_PT_BR: &str = include_str!("../locales/pt-BR.json");
const RAW_RU: &str = include_str!("../locales/ru.json");
const RAW_IT: &str = include_str!("../locales/it.json");

fn parse_catalog(raw: &'static str, tag: &'static str) -> HashMap<String, String> {
    serde_json::from_str(raw)
        .unwrap_or_else(|err| panic!("embedded locale catalog `{tag}` must be valid JSON: {err}"))
}

fn raw_catalog(locale: Locale) -> &'static str {
    match locale.resolve() {
        Locale::En | Locale::System => RAW_EN,
        Locale::ZhHans => RAW_ZH_HANS,
        Locale::ZhHant => RAW_ZH_HANT,
        Locale::Ja => RAW_JA,
        Locale::Ko => RAW_KO,
        Locale::Es => RAW_ES,
        Locale::De => RAW_DE,
        Locale::Fr => RAW_FR,
        Locale::PtBr => RAW_PT_BR,
        Locale::Ru => RAW_RU,
        Locale::It => RAW_IT,
    }
}

/// Returns the lazily parsed translation map for a concrete locale (resolving [`Locale::System`]).
pub fn catalog_for(locale: Locale) -> &'static HashMap<String, String> {
    static EN: OnceLock<HashMap<String, String>> = OnceLock::new();
    static ZH_HANS: OnceLock<HashMap<String, String>> = OnceLock::new();
    static ZH_HANT: OnceLock<HashMap<String, String>> = OnceLock::new();
    static JA: OnceLock<HashMap<String, String>> = OnceLock::new();
    static KO: OnceLock<HashMap<String, String>> = OnceLock::new();
    static ES: OnceLock<HashMap<String, String>> = OnceLock::new();
    static DE: OnceLock<HashMap<String, String>> = OnceLock::new();
    static FR: OnceLock<HashMap<String, String>> = OnceLock::new();
    static PT_BR: OnceLock<HashMap<String, String>> = OnceLock::new();
    static RU: OnceLock<HashMap<String, String>> = OnceLock::new();
    static IT: OnceLock<HashMap<String, String>> = OnceLock::new();

    let resolved = locale.resolve();
    let slot = match resolved {
        Locale::En | Locale::System => &EN,
        Locale::ZhHans => &ZH_HANS,
        Locale::ZhHant => &ZH_HANT,
        Locale::Ja => &JA,
        Locale::Ko => &KO,
        Locale::Es => &ES,
        Locale::De => &DE,
        Locale::Fr => &FR,
        Locale::PtBr => &PT_BR,
        Locale::Ru => &RU,
        Locale::It => &IT,
    };
    slot.get_or_init(|| parse_catalog(raw_catalog(resolved), resolved.tag()))
}

fn resolve_template<'a>(
    locale: Locale,
    own: Option<&'a str>,
    en: Option<&'a str>,
    key: &'a str,
) -> (Locale, &'a str) {
    if let Some(value) = own {
        return (locale, value);
    }
    if let Some(fallback) = en {
        return (Locale::En, fallback);
    }
    (Locale::En, key)
}

fn lookup_template(locale: Locale, key: &str) -> (Locale, &str) {
    let resolved = locale.resolve();
    let own = catalog_for(resolved).get(key).map(String::as_str);
    let en = if own.is_none() && resolved != Locale::En {
        catalog_for(Locale::En).get(key).map(String::as_str)
    } else {
        None
    };
    resolve_template(resolved, own, en, key)
}

/// Translates `key` for `locale`, falling back to English if missing in `locale`, and to `key`
/// itself if missing from English.
pub fn tr(locale: Locale, key: &str) -> &str {
    lookup_template(locale, key).1
}

/// Separates the plural forms of one catalog message, e.g. `"{count} item || {count} items"`.
const PLURAL_SEPARATOR: &str = " || ";

/// Number of plural forms `locale`'s catalog messages carry, in [`plural_index`] order.
fn plural_forms(locale: Locale) -> usize {
    match locale {
        Locale::Ja | Locale::Ko | Locale::ZhHans | Locale::ZhHant => 1,
        Locale::Ru => 3,
        _ => 2,
    }
}

fn is_group_separator(ch: char) -> bool {
    matches!(ch, ',' | '.' | ' ' | '\u{a0}' | '\u{202f}')
}

/// Parses a plain integer (`"42"`, `"-1"`) or strictly 3-digit-grouped integer (`"1,204"`,
/// `"1 000"`) into its unsigned magnitude. Decimals (`"0.1"`, `"1.5"`) and abbreviations
/// (`"1.2K"`) return `None`.
fn parse_plural_count(raw: &str) -> Option<u64> {
    let unsigned = raw
        .strip_prefix('-')
        .or_else(|| raw.strip_prefix('\u{2212}'))
        .unwrap_or(raw);
    if unsigned.is_empty() {
        return None;
    }
    if unsigned.bytes().all(|b| b.is_ascii_digit()) {
        return unsigned.parse::<u64>().ok();
    }
    let sep = unsigned.chars().find(|&c| is_group_separator(c))?;
    let mut groups = unsigned.split(sep);
    let first = groups.next()?;
    if first.is_empty()
        || first.len() > 3
        || first.starts_with('0')
        || !first.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut digits = String::with_capacity(unsigned.len());
    digits.push_str(first);
    let mut group_count = 0usize;
    for group in groups {
        if group.len() != 3 || !group.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.push_str(group);
        group_count += 1;
    }
    if group_count == 0 {
        return None;
    }
    digits.parse::<u64>().ok()
}

/// Index of the plural form for `count`: one/other for European languages (French and Brazilian
/// Portuguese treat 0 as singular), one/few/many for Russian, a single form for Chinese, Japanese
/// and Korean. Whole numbers (including 3-digit-grouped and negative integers) follow CLDR
/// `n = |value|`; decimals, abbreviations, or missing counts use the last form.
fn plural_index(locale: Locale, count: Option<&str>) -> usize {
    let last = plural_forms(locale) - 1;
    let Some(n) = count.and_then(parse_plural_count) else {
        return last;
    };
    match locale {
        _ if last == 0 => 0,
        Locale::Ru => match (n % 10, n % 100) {
            (1, m) if m != 11 => 0,
            (2..=4, m) if !(12..=14).contains(&m) => 1,
            _ => 2,
        },
        Locale::Fr | Locale::PtBr => usize::from(n > 1),
        _ => usize::from(n != 1),
    }
}

/// Picks the plural form of `template` for the `count` argument; messages without forms pass
/// through unchanged.
fn select_plural<'a>(locale: Locale, template: &'a str, args: &[(&str, &str)]) -> &'a str {
    if !template.contains(PLURAL_SEPARATOR) {
        return template;
    }
    let count = args.iter().find(|(k, _)| *k == "count").map(|&(_, v)| v);
    let index = plural_index(locale, count);
    template
        .split(PLURAL_SEPARATOR)
        .nth(index)
        .or_else(|| template.rsplit(PLURAL_SEPARATOR).next())
        .unwrap_or(template)
}

/// Translates `key` for `locale`, picks the plural form from the `count` argument, and substitutes `{name}` placeholders from `args` in a single
/// pass so replacement values containing `{other}` are never double-interpolated.
pub fn tr_fmt(locale: Locale, key: &str, args: &[(&str, &str)]) -> String {
    let (template_locale, raw_template) = lookup_template(locale, key);
    let template = select_plural(template_locale, raw_template, args);
    if args.is_empty() || !template.contains('{') {
        return template.to_string();
    }
    let bytes = template.as_bytes();
    let mut out = String::with_capacity(template.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end > start && end < bytes.len() && bytes[end] == b'}' {
                let name = &template[start..end];
                if let Some(&(_, value)) = args.iter().find(|&&(k, _)| k == name) {
                    out.push_str(value);
                    i = end + 1;
                    continue;
                }
            }
        }
        let ch = template[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn extract_placeholders(text: &str) -> BTreeSet<String> {
        let mut placeholders = BTreeSet::new();
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'{' {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() && bytes[end] != b'}' {
                    end += 1;
                }
                if end < bytes.len() && end > start {
                    let candidate = &text[start..end];
                    if candidate
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                    {
                        placeholders.insert(candidate.to_string());
                    }
                    i = end + 1;
                    continue;
                }
            }
            i += 1;
        }
        placeholders
    }

    #[test]
    fn all_eleven_catalogs_have_full_key_and_placeholder_parity() {
        let en = catalog_for(Locale::En);
        assert!(
            !en.is_empty(),
            "English catalog must contain UI translations"
        );
        let en_keys: BTreeSet<&String> = en.keys().collect();

        for locale in Locale::ALL_LANGUAGES {
            let catalog = catalog_for(locale);
            let keys: BTreeSet<&String> = catalog.keys().collect();

            let missing: Vec<&&String> = en_keys.difference(&keys).collect();
            let extra: Vec<&&String> = keys.difference(&en_keys).collect();
            assert!(
                missing.is_empty(),
                "locale {} is missing keys: {:?}",
                locale.tag(),
                missing
            );
            assert!(
                extra.is_empty(),
                "locale {} has extra stale keys: {:?}",
                locale.tag(),
                extra
            );

            for (key, en_val) in en {
                let val = &catalog[key];
                assert!(
                    !val.trim().is_empty(),
                    "locale {} has empty translation for key `{key}`",
                    locale.tag()
                );
                let expected_ph = extract_placeholders(en_val);
                let plural = en_val.contains(PLURAL_SEPARATOR);
                let forms: Vec<&str> = val.split(PLURAL_SEPARATOR).collect();
                assert_eq!(
                    forms.len(),
                    if plural { plural_forms(locale) } else { 1 },
                    "locale {} has the wrong number of plural forms for `{key}`: {val:?}",
                    locale.tag()
                );
                if plural {
                    assert!(
                        expected_ph.contains("count"),
                        "plural `{key}` needs {{count}}"
                    );
                }
                for form in forms {
                    assert!(!form.trim().is_empty(), "empty plural form in `{key}`");
                    let actual_ph = extract_placeholders(form);
                    assert_eq!(
                        actual_ph,
                        expected_ph,
                        "locale {} has placeholder mismatch for key `{key}`: expected {:?}, got {:?} (value: {:?})",
                        locale.tag(),
                        expected_ph,
                        actual_ph,
                        val
                    );
                }
                assert!(
                    !key.to_ascii_lowercase().contains("eagle")
                        && !val.to_ascii_lowercase().contains("eagle"),
                    "locale {} must not contain trademarked app name in `{key}` = {:?}",
                    locale.tag(),
                    val
                );
            }
        }
    }

    #[test]
    fn env_fallback_skips_c_utf8_and_unsupported_language_entries() {
        assert_eq!(resolve_locale_from_env_values(["sv:ja"]), Locale::Ja);
        assert_eq!(
            resolve_locale_from_env_values(["C.UTF-8", "POSIX.UTF-8", "de_DE.UTF-8"]),
            Locale::De
        );
        assert_eq!(
            resolve_locale_from_env_values(["sv:nb:pt_BR.UTF-8"]),
            Locale::PtBr
        );
        assert_eq!(
            resolve_locale_from_env_values(["C.UTF-8", "sv:fi"]),
            Locale::En
        );
    }

    #[test]
    fn tr_fmt_single_pass_prevents_double_interpolation() {
        assert_eq!(
            tr_fmt(
                Locale::En,
                "count.of_total",
                &[("current", "{total}"), ("total", "9")]
            ),
            "{total} of 9"
        );
        assert_eq!(
            tr_fmt(
                Locale::En,
                "count.of_total",
                &[("total", "9"), ("current", "{total}")]
            ),
            "{total} of 9"
        );
        assert_eq!(
            tr_fmt(Locale::En, "toast.saved_item", &[("name", "a {name} b")]),
            "Saved \"a {name} b\""
        );
    }

    #[test]
    fn locale_tag_resolution_handles_bcp47_and_posix_variants() {
        assert_eq!(resolve_locale_tag("zh-CN"), Locale::ZhHans);
        assert_eq!(resolve_locale_tag("zh_CN.UTF-8"), Locale::ZhHans);
        assert_eq!(resolve_locale_tag("zh-SG"), Locale::ZhHans);
        assert_eq!(resolve_locale_tag("zh-Hans"), Locale::ZhHans);
        assert_eq!(resolve_locale_tag("zh-Hans-CN"), Locale::ZhHans);
        assert_eq!(resolve_locale_tag("zh-Hans-TW"), Locale::ZhHans);
        assert_eq!(resolve_locale_tag("zh-Hans-US"), Locale::ZhHans);
        assert_eq!(resolve_locale_tag("zh"), Locale::ZhHans);

        assert_eq!(resolve_locale_tag("zh-TW"), Locale::ZhHant);
        assert_eq!(resolve_locale_tag("zh-HK"), Locale::ZhHant);
        assert_eq!(resolve_locale_tag("zh-MO"), Locale::ZhHant);
        assert_eq!(resolve_locale_tag("zh-Hant"), Locale::ZhHant);
        assert_eq!(resolve_locale_tag("zh-Hant-TW"), Locale::ZhHant);
        assert_eq!(resolve_locale_tag("zh-Hant-CN"), Locale::ZhHant);
        assert_eq!(resolve_locale_tag("zh_TW.UTF-8"), Locale::ZhHant);

        assert_eq!(resolve_locale_tag("pt-BR"), Locale::PtBr);
        assert_eq!(resolve_locale_tag("pt-PT"), Locale::PtBr);
        assert_eq!(resolve_locale_tag("pt"), Locale::PtBr);

        assert_eq!(resolve_locale_tag("ja-JP"), Locale::Ja);
        assert_eq!(resolve_locale_tag("ja_JP.UTF-8"), Locale::Ja);
        assert_eq!(resolve_locale_tag("ko-KR"), Locale::Ko);
        assert_eq!(resolve_locale_tag("es-MX"), Locale::Es);
        assert_eq!(resolve_locale_tag("es-419"), Locale::Es);
        assert_eq!(resolve_locale_tag("de-DE"), Locale::De);
        assert_eq!(resolve_locale_tag("de_DE@euro"), Locale::De);
        assert_eq!(resolve_locale_tag("fr-CA"), Locale::Fr);
        assert_eq!(resolve_locale_tag("ru-RU"), Locale::Ru);
        assert_eq!(resolve_locale_tag("it-IT"), Locale::It);
        assert_eq!(resolve_locale_tag("en-US"), Locale::En);
        assert_eq!(resolve_locale_tag("en-GB"), Locale::En);

        assert_eq!(resolve_locale_tag(""), Locale::En);
        assert_eq!(resolve_locale_tag("   "), Locale::En);
        assert_eq!(resolve_locale_tag("C"), Locale::En);
        assert_eq!(resolve_locale_tag("POSIX"), Locale::En);
        assert_eq!(resolve_locale_tag("xx-UNKNOWN"), Locale::En);
    }

    #[test]
    fn native_os_locale_candidates_and_env_override_resolution() {
        // GUI-launched macOS / Windows apps with empty POSIX env vars resolve from native OS tags.
        assert_eq!(
            resolve_locale_candidates([], ["ja-JP", "en-US"]),
            Locale::Ja
        );
        assert_eq!(
            resolve_locale_candidates([], ["zh-Hant-TW", "en-US"]),
            Locale::ZhHant
        );
        assert_eq!(
            resolve_locale_candidates([], ["zh-Hans-CN", "en-US"]),
            Locale::ZhHans
        );
        assert_eq!(
            resolve_locale_candidates([], ["zh-TW", "en-US"]),
            Locale::ZhHant
        );
        assert_eq!(
            resolve_locale_candidates([], ["zh-HK", "en-US"]),
            Locale::ZhHant
        );
        assert_eq!(resolve_locale_candidates([], ["pt-BR"]), Locale::PtBr);
        assert_eq!(resolve_locale_candidates([], ["de-DE"]), Locale::De);
        assert_eq!(
            resolve_locale_candidates([], ["en-US", "ja-JP"]),
            Locale::En
        );

        // Unsupported first native OS locale falls through to the next supported preference.
        assert_eq!(
            resolve_locale_candidates([], ["sv-SE", "nb-NO", "ja-JP"]),
            Locale::Ja
        );

        // Empty or unsupported native OS tags fall back cleanly to English.
        assert_eq!(
            resolve_locale_candidates([], ["", "   ", "xx-ZZ"]),
            Locale::En
        );
        assert_eq!(resolve_locale_candidates([], []), Locale::En);

        // Explicit POSIX env var overrides native OS locale.
        assert_eq!(
            resolve_locale_candidates(["fr_FR.UTF-8"], ["ja-JP"]),
            Locale::Fr
        );
        assert_eq!(
            resolve_locale_candidates(["en_US.UTF-8"], ["ja-JP"]),
            Locale::En
        );

        // Non-language POSIX placeholders ("C", "POSIX") fall through to native OS locale.
        assert_eq!(
            resolve_locale_candidates(["C.UTF-8", "POSIX"], ["ja-JP"]),
            Locale::Ja
        );
    }

    #[test]
    fn windows_multi_sz_utf16_parser_extracts_ordered_tags() {
        let mut buf: Vec<u16> = "sv-SE\0zh-Hant-TW\0en-US\0\0".encode_utf16().collect();
        assert_eq!(
            parse_windows_multi_sz_utf16(&buf),
            vec!["sv-SE", "zh-Hant-TW", "en-US"]
        );

        // Trailing garbage after double-NUL terminator is ignored.
        buf.extend("ja-JP\0".encode_utf16());
        assert_eq!(
            parse_windows_multi_sz_utf16(&buf),
            vec!["sv-SE", "zh-Hant-TW", "en-US"]
        );

        // Empty or NUL-only buffers yield empty list.
        assert!(parse_windows_multi_sz_utf16(&[]).is_empty());
        assert!(parse_windows_multi_sz_utf16(&[0, 0]).is_empty());
    }

    #[test]
    fn tr_and_tr_fmt_translate_interpolate_and_fallback() {
        assert_eq!(tr(Locale::En, "nav.all_items"), "All Items");
        assert_eq!(tr(Locale::Ja, "nav.all_items"), "すべての項目");
        assert_eq!(tr(Locale::De, "nav.trash"), "Papierkorb");
        assert_eq!(tr(Locale::ZhHans, "settings.language"), "语言");
        assert_eq!(tr(Locale::ZhHant, "settings.language"), "語言");

        // Unknown key falls back cleanly to key string
        assert_eq!(tr(Locale::Fr, "nonexistent.key"), "nonexistent.key");

        // Placeholder interpolation
        assert_eq!(
            tr_fmt(Locale::En, "count.items", &[("count", "42")]),
            "42 items"
        );
        assert_eq!(
            tr_fmt(Locale::Ja, "count.items", &[("count", "42")]),
            "42 件の項目"
        );
        assert_eq!(
            tr_fmt(
                Locale::Es,
                "count.of_total",
                &[("current", "3"), ("total", "10")]
            ),
            "3 de 10"
        );
    }

    #[test]
    fn plural_messages_pick_the_form_each_language_needs() {
        let items = |locale, count| tr_fmt(locale, "count.items", &[("count", count)]);
        assert_eq!(items(Locale::En, "1"), "1 item");
        assert_eq!(items(Locale::En, "0"), "0 items");
        assert_eq!(items(Locale::En, "1,000"), "1,000 items");
        assert_eq!(items(Locale::En, "1,201"), "1,201 items");
        assert_eq!(items(Locale::En, "1 000"), "1 000 items");
        assert_eq!(items(Locale::En, "1.2K"), "1.2K items");
        assert_eq!(items(Locale::De, "1"), "1 Element");
        assert_eq!(items(Locale::Fr, "0"), "0 élément");
        assert_eq!(items(Locale::Ru, "1"), "1 элемент");
        assert_eq!(items(Locale::Ru, "22"), "22 элемента");
        assert_eq!(items(Locale::Ru, "12"), "12 элементов");
        assert_eq!(items(Locale::Ru, "111"), "111 элементов");
        assert_eq!(items(Locale::Ru, "1 001"), "1 001 элемент");
        assert_eq!(items(Locale::Ru, "1,000"), "1,000 элементов");
        assert_eq!(items(Locale::Ja, "1"), "1 件の項目");

        // Fractional strings always use the "other" form, never collapsing to an integer.
        assert_eq!(items(Locale::En, "0.1"), "0.1 items");
        assert_eq!(items(Locale::En, "1.0"), "1.0 items");
        assert_eq!(items(Locale::En, "1.5"), "1.5 items");
        assert_eq!(items(Locale::En, "0,1"), "0,1 items");
        assert_eq!(items(Locale::En, "1,5"), "1,5 items");
        assert_eq!(items(Locale::En, "0.001"), "0.001 items");
        assert_eq!(items(Locale::Ru, "0.1"), "0.1 элементов");
        assert_eq!(items(Locale::Ru, "2.1"), "2.1 элементов");
        assert_eq!(items(Locale::Ru, "1,234.567"), "1,234.567 элементов");

        // Negative integer strings consistently follow CLDR n = |value|.
        assert_eq!(items(Locale::En, "-1"), "-1 item");
        assert_eq!(items(Locale::En, "\u{2212}1"), "\u{2212}1 item");
        assert_eq!(items(Locale::En, "-22"), "-22 items");
        assert_eq!(items(Locale::Ru, "-1"), "-1 элемент");
        assert_eq!(items(Locale::Ru, "-22"), "-22 элемента");
        assert_eq!(items(Locale::Ru, "\u{2212}22"), "\u{2212}22 элемента");
    }

    #[test]
    fn english_fallback_uses_english_plural_rules() {
        let en = Some("{count} item || {count} items");

        let (loc_ja, tpl_ja) = resolve_template(Locale::Ja, None, en, "missing.key");
        assert_eq!(loc_ja, Locale::En);
        assert_eq!(
            select_plural(loc_ja, tpl_ja, &[("count", "5")]),
            "{count} items"
        );
        assert_eq!(
            select_plural(loc_ja, tpl_ja, &[("count", "1")]),
            "{count} item"
        );

        let (loc_fr, tpl_fr) = resolve_template(Locale::Fr, None, en, "missing.key");
        assert_eq!(loc_fr, Locale::En);
        assert_eq!(
            select_plural(loc_fr, tpl_fr, &[("count", "0")]),
            "{count} items"
        );

        let (loc_ru, tpl_ru) = resolve_template(Locale::Ru, None, en, "missing.key");
        assert_eq!(loc_ru, Locale::En);
        assert_eq!(
            select_plural(loc_ru, tpl_ru, &[("count", "21")]),
            "{count} items"
        );
        assert_eq!(
            select_plural(loc_ru, tpl_ru, &[("count", "1")]),
            "{count} item"
        );
    }

    #[test]
    fn native_names_and_tags_round_trip() {
        assert_eq!(Locale::ALL_LANGUAGES.len(), 11);
        assert_eq!(Locale::ALL_CHOICES.len(), 12);
        for locale in Locale::ALL_CHOICES {
            assert_eq!(Locale::from_tag(locale.tag()), Some(locale));
            assert!(!locale.native_name().is_empty());
        }
        assert_eq!(Locale::from_preference(None), Locale::System);
        assert_eq!(Locale::from_preference(Some("system")), Locale::System);
        assert_eq!(Locale::from_preference(Some("ja")), Locale::Ja);
        assert_eq!(Locale::from_preference(Some("pt-BR")), Locale::PtBr);
        assert_eq!(Locale::from_preference(Some("invalid")), Locale::System);
    }
}
