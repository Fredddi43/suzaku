//! Filename & metadata token normalization, date/part/variant extraction, and typo-tolerant
//! similarity scoring for Stage 1 Funscript ↔ Video matching.

use std::collections::{BTreeSet, HashSet};

/// Parsed, normalized components of a funscript or video name (+ optional metadata).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedName {
    pub creator_norm: String,
    pub series_norm: String,
    pub title_norm: String,
    pub date_ymd: Option<String>,
    pub part_tokens: Vec<String>,
    pub variant_flags: BTreeSet<String>,
    pub tokens: Vec<String>,
    pub raw_clean: String,
}

/// Parses a filename stem (e.g. `[Totonito] [2025-04-02] [Roshidere] Alya on the Beach pt 2 - EN Version`)
/// plus optional metadata `title` / `creator` into normalized matching features.
pub fn parse_name(
    raw_stem: &str,
    meta_creator: Option<&str>,
    meta_title: Option<&str>,
) -> ParsedName {
    let mut out = ParsedName::default();
    let nfc = super::name_key(raw_stem);

    let mut bracket_tags: Vec<String> = Vec::new();
    let mut remainder = String::with_capacity(nfc.len());
    let mut in_bracket = false;
    let mut current_tag = String::new();
    for ch in nfc.chars() {
        match ch {
            '[' | '【' if !in_bracket => {
                in_bracket = true;
                current_tag.clear();
                remainder.push(' ');
            }
            ']' | '】' if in_bracket => {
                in_bracket = false;
                let trimmed = current_tag.trim().to_string();
                if !trimmed.is_empty() {
                    bracket_tags.push(trimmed);
                }
            }
            _ if in_bracket => current_tag.push(ch),
            _ => remainder.push(ch),
        }
    }
    if in_bracket && !current_tag.trim().is_empty() {
        remainder.push_str(&current_tag);
    }

    // Inspect bracketed tags for dates, CRC32 hashes, variants, creator, series.
    let mut semantic_tags: Vec<String> = Vec::new();
    for tag in &bracket_tags {
        if is_crc32_hex(tag) || is_noise_token(tag) {
            continue;
        }
        if out.date_ymd.is_none()
            && let Some(date) = extract_date_ymd(tag)
        {
            out.date_ymd = Some(date);
            continue;
        }
        let found_variants = extract_variant_flags(tag);
        if !found_variants.is_empty() {
            out.variant_flags.extend(found_variants);
            if strip_variant_words(tag).trim().is_empty() {
                continue;
            }
        }
        semantic_tags.push(clean_phrase(tag));
    }

    if out.date_ymd.is_none() {
        out.date_ymd = extract_date_ymd(&remainder);
    }

    // Creator from metadata or first bracket tag.
    if let Some(c) = meta_creator.map(clean_phrase).filter(|s| !s.is_empty()) {
        out.creator_norm = c;
    } else if let Some(first) = semantic_tags.first() {
        out.creator_norm = first.clone();
    }
    if semantic_tags.len() >= 2 {
        out.series_norm = semantic_tags[1].clone();
    }

    // Combine remainder + optional metadata title for variants, parts, and tokens.
    let mut full_text = remainder.clone();
    if let Some(t) = meta_title {
        let tn = super::name_key(t);
        if !tn.is_empty() && !full_text.contains(&tn) {
            full_text.push(' ');
            full_text.push_str(&tn);
        }
    }

    out.variant_flags.extend(extract_variant_flags(&full_text));
    out.part_tokens = extract_part_tokens(&full_text);

    // Strip dates and noise tokens to build clean title and token list.
    let stripped = strip_dates(&remainder);
    let stripped = strip_variant_words(&stripped);
    out.title_norm = clean_phrase(&stripped);
    out.raw_clean = clean_phrase(&nfc);

    let mut token_source = Vec::new();
    token_source.extend(tokenize(&out.title_norm));
    for tag in &semantic_tags {
        token_source.extend(tokenize(tag));
    }
    if let Some(t) = meta_title {
        token_source.extend(tokenize(&clean_phrase(&super::name_key(t))));
    }
    if !out.creator_norm.is_empty() {
        token_source.extend(tokenize(&out.creator_norm));
    }

    let mut seen = HashSet::new();
    for tok in token_source {
        if !is_noise_token(&tok) && !is_stop_word(&tok) && seen.insert(tok.clone()) {
            out.tokens.push(tok);
        }
    }
    out
}

fn is_crc32_hex(s: &str) -> bool {
    let s = s.trim();
    s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_noise_token(tok: &str) -> bool {
    matches!(
        tok,
        "1080p"
            | "2160p"
            | "720p"
            | "480p"
            | "4k"
            | "8k"
            | "hd"
            | "fhd"
            | "uhd"
            | "60fps"
            | "30fps"
            | "24fps"
            | "120fps"
            | "h264"
            | "h265"
            | "x264"
            | "x265"
            | "hevc"
            | "av1"
            | "vp9"
            | "mp4"
            | "mkv"
            | "webm"
            | "mov"
            | "avi"
            | "wmv"
            | "funscript"
            | "script"
            | "version"
            | "ver"
            | "v1"
            | "v2"
            | "v3"
            | "final"
            | "full"
            | "video"
            | "clip"
    ) || is_crc32_hex(tok)
}

fn is_stop_word(tok: &str) -> bool {
    matches!(
        tok,
        "the" | "a" | "an" | "of" | "in" | "on" | "at" | "to" | "for" | "and" | "with" | "by"
    )
}

fn clean_phrase(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

fn tokenize(s: &str) -> Vec<String> {
    s.split_whitespace()
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Extracts a `YYYY-MM-DD` date from text (accepting `YYYY-M-D`, `YYYY.MM.DD`, `YYYY_MM_DD`).
pub fn extract_date_ymd(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i + 7 < len {
        if bytes[i].is_ascii_digit()
            && i + 4 <= len
            && bytes[i..i + 4].iter().all(u8::is_ascii_digit)
            && (i == 0 || !bytes[i - 1].is_ascii_digit())
        {
            let year: u32 = s[i..i + 4].parse().ok()?;
            if (1990..=2099).contains(&year) && i + 4 < len {
                let sep = bytes[i + 4];
                if matches!(sep, b'-' | b'.' | b'_' | b'/') {
                    let m_start = i + 5;
                    let mut m_end = m_start;
                    while m_end < len && m_end < m_start + 2 && bytes[m_end].is_ascii_digit() {
                        m_end += 1;
                    }
                    if m_end > m_start && m_end < len && bytes[m_end] == sep {
                        let d_start = m_end + 1;
                        let mut d_end = d_start;
                        while d_end < len && d_end < d_start + 2 && bytes[d_end].is_ascii_digit() {
                            d_end += 1;
                        }
                        let trailing_ok = d_end == len || !bytes[d_end].is_ascii_digit();
                        if d_end > d_start && trailing_ok {
                            let month: u32 = s[m_start..m_end].parse().ok()?;
                            let day: u32 = s[d_start..d_end].parse().ok()?;
                            if (1..=12).contains(&month) && (1..=31).contains(&day) {
                                return Some(format!("{year:04}-{month:02}-{day:02}"));
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn strip_dates(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if i + 7 < chars.len()
            && chars[i..i + 4].iter().all(|c| c.is_ascii_digit())
            && matches!(chars[i + 4], '-' | '.' | '_' | '/')
        {
            let slice: String = chars[i..(i + 10).min(chars.len())].iter().collect();
            if extract_date_ymd(&slice).is_some() {
                // Skip through the digits/separators of this date token.
                let mut end = i + 5;
                let mut seps = 0;
                while end < chars.len() {
                    if chars[end].is_ascii_digit() {
                        end += 1;
                    } else if seps == 0 && chars[end] == chars[i + 4] {
                        seps += 1;
                        end += 1;
                    } else {
                        break;
                    }
                }
                out.push(' ');
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Converts a `YYYY-MM-DD` string to days since Unix epoch (Howard Hinnant's algorithm).
pub fn parse_ymd_days(ymd: &str) -> Option<i64> {
    let mut parts = ymd.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Absolute day difference between two `YYYY-MM-DD` strings.
pub fn date_distance_days(a: &str, b: &str) -> Option<i64> {
    Some((parse_ymd_days(a)? - parse_ymd_days(b)?).abs())
}

/// Extracts part/episode markers (e.g. `pt 2`, `pt1.5`, `part 02`, `#1`) into canonical forms.
pub fn extract_part_tokens(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let lower = s.to_ascii_lowercase();
    let raw_words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric() && c != '.' && c != '#')
        .filter(|w| !w.is_empty())
        .collect();
    let mut i = 0;
    while i < raw_words.len() {
        let w = raw_words[i];
        let num_str: Option<&str> = if matches!(w, "pt" | "part" | "ep" | "episode" | "vol") {
            let next = raw_words.get(i + 1).copied();
            if next.is_some_and(|n| n.chars().next().is_some_and(|c| c.is_ascii_digit())) {
                i += 1;
                next
            } else {
                None
            }
        } else if let Some(rest) = w
            .strip_prefix("pt")
            .or_else(|| w.strip_prefix("part"))
            .or_else(|| w.strip_prefix("ep"))
            .or_else(|| w.strip_prefix('#'))
        {
            if !rest.is_empty() && rest.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                Some(rest)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(num) = num_str {
            let trimmed = num.trim_matches('.');
            if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit() || c == '.') {
                let norm = normalize_part_number(trimmed);
                if !parts.contains(&norm) {
                    parts.push(norm);
                }
            }
        }
        i += 1;
    }
    parts
}

fn normalize_part_number(raw: &str) -> String {
    if let Some((a, b)) = raw.split_once('.') {
        let a_trim = a.trim_start_matches('0');
        let a_clean = if a_trim.is_empty() { "0" } else { a_trim };
        format!("{a_clean}.{b}")
    } else {
        let trim = raw.trim_start_matches('0');
        if trim.is_empty() {
            "0".to_string()
        } else {
            trim.to_string()
        }
    }
}

/// Checks if two part markers match (including fuzzy `15` ↔ `1.5` when dots were stripped).
pub fn part_tokens_match(a: &[String], b: &[String]) -> bool {
    if a.is_empty() || b.is_empty() {
        return true;
    }
    for pa in a {
        for pb in b {
            if pa == pb || pa.replace('.', "") == pb.replace('.', "") {
                return true;
            }
        }
    }
    false
}

/// Extracts canonical variant flags from text.
pub fn extract_variant_flags(s: &str) -> BTreeSet<String> {
    let mut flags = BTreeSet::new();
    let cleaned = clean_phrase(s);
    if cleaned.contains("no male sound")
        || cleaned.contains("no male")
        || cleaned.contains("nomale")
        || cleaned.contains("female only")
    {
        flags.insert("no_male_sounds".to_string());
    }
    if cleaned.contains("en version")
        || cleaned.contains("eng version")
        || cleaned.contains("english dub")
        || cleaned.contains("en dub")
        || cleaned.contains("english")
    {
        flags.insert("en".to_string());
    }
    if cleaned.contains("jp version")
        || cleaned.contains("jap version")
        || cleaned.contains("jpn version")
        || cleaned.contains("jp dub")
        || cleaned.contains("japanese")
    {
        flags.insert("jp".to_string());
    }
    if cleaned.contains("fap hero")
        || cleaned.contains("cock hero")
        || cleaned.contains("compilation")
    {
        flags.insert("compilation".to_string());
    }
    for tok in cleaned.split_whitespace() {
        match tok {
            "en" | "eng" | "english" => {
                flags.insert("en".to_string());
            }
            "jp" | "jap" | "jpn" | "japanese" => {
                flags.insert("jp".to_string());
            }
            "futa" | "futanari" => {
                flags.insert("futa".to_string());
            }
            "uncensored" | "decensored" => {
                flags.insert("uncensored".to_string());
            }
            "censored" | "mosaic" => {
                flags.insert("censored".to_string());
            }
            "comp" | "compilation" | "pmv" | "hmv" | "megacomp" => {
                flags.insert("compilation".to_string());
            }
            "pov" => {
                flags.insert("pov".to_string());
            }
            "vr" => {
                flags.insert("vr".to_string());
            }
            _ => {}
        }
    }
    flags
}

fn strip_variant_words(s: &str) -> String {
    let mut out = s.to_string();
    for phrase in [
        "no male sounds",
        "no male sound",
        "en version",
        "eng version",
        "jp version",
        "jap version",
        "jpn version",
        "english dub",
        "japanese dub",
    ] {
        out = out.replace(phrase, " ");
    }
    out
}

/// Penalty in `[0.0, 0.5]` when variant flags conflict (`en` vs `jp`, `no_male_sounds`, `futa`, etc.).
pub fn variant_conflict_penalty(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f32 {
    let mut penalty = 0.0f32;
    if (a.contains("en") && b.contains("jp")) || (a.contains("jp") && b.contains("en")) {
        penalty += 0.35;
    }
    if a.contains("no_male_sounds") != b.contains("no_male_sounds") {
        penalty += 0.20;
    }
    if a.contains("futa") != b.contains("futa") {
        penalty += 0.25;
    }
    if (a.contains("uncensored") && b.contains("censored"))
        || (a.contains("censored") && b.contains("uncensored"))
    {
        penalty += 0.20;
    }
    penalty.min(0.5)
}

/// Character 3-gram Jaccard similarity in `[0.0, 1.0]`, robust to small typos (`Palying` ↔ `Playing`).
pub fn trigram_jaccard(a: &str, b: &str) -> f32 {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    if a_chars.is_empty() || b_chars.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    if a_chars.len() < 3 || b_chars.len() < 3 {
        return normalized_edit_sim(a, b);
    }
    let set_a: HashSet<[char; 3]> = a_chars.windows(3).map(|w| [w[0], w[1], w[2]]).collect();
    let set_b: HashSet<[char; 3]> = b_chars.windows(3).map(|w| [w[0], w[1], w[2]]).collect();
    let inter = set_a.intersection(&set_b).count();
    let union = set_a.len() + set_b.len() - inter;
    if union == 0 {
        0.0
    } else {
        inter as f32 / union as f32
    }
}

/// Normalized Levenshtein similarity in `[0.0, 1.0]`.
pub fn normalized_edit_sim(a: &str, b: &str) -> f32 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let max_len = a.len().max(b.len());
    if max_len == 0 {
        return 1.0;
    }
    if a == b {
        return 1.0;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    1.0 - (prev[b.len()] as f32 / max_len as f32)
}

/// Fuzzy token similarity between two normalized token lists in `[0.0, 1.0]`.
pub fn token_set_similarity(a: &[String], b: &[String]) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let best_match = |tok: &str, others: &[String]| -> f32 {
        others
            .iter()
            .map(|o| {
                if tok == o {
                    1.0
                } else if tok.len() >= 4 && o.len() >= 4 {
                    let sim = trigram_jaccard(tok, o).max(normalized_edit_sim(tok, o));
                    if sim >= 0.65 { sim } else { 0.0 }
                } else {
                    0.0
                }
            })
            .fold(0.0f32, f32::max)
    };
    let score_a: f32 = a.iter().map(|t| best_match(t, b)).sum::<f32>() / a.len() as f32;
    let score_b: f32 = b.iter().map(|t| best_match(t, a)).sum::<f32>() / b.len() as f32;
    if score_a + score_b == 0.0 {
        0.0
    } else {
        2.0 * score_a * score_b / (score_a + score_b)
    }
}

/// Formats variant flags deterministically for DB storage (comma-separated).
pub fn format_variant_flags(flags: &BTreeSet<String>) -> String {
    flags.iter().cloned().collect::<Vec<_>>().join(",")
}

/// Parses stored comma-separated variant flags back into a set.
pub fn parse_variant_flags(raw: &str) -> BTreeSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_creator_date_series_parts_and_variants() {
        let p = parse_name(
            "[Totonito] [2025-04-02] [Roshidere] Alya on the Beach pt 2 - EN Version [A1B2C3D4] 1080p 60fps",
            None,
            None,
        );
        assert_eq!(p.creator_norm, "totonito");
        assert_eq!(p.series_norm, "roshidere");
        assert_eq!(p.date_ymd.as_deref(), Some("2025-04-02"));
        assert_eq!(p.part_tokens, vec!["2"]);
        assert!(p.variant_flags.contains("en"));
        assert!(!p.tokens.contains(&"1080p".to_string()));
        assert!(!p.tokens.contains(&"a1b2c3d4".to_string()));
    }

    #[test]
    fn handles_typos_dates_parts_and_variant_conflicts() {
        assert!(normalized_edit_sim("palying", "playing") >= 0.7);
        assert!(normalized_edit_sim("totonnito", "totonito") >= 0.85);
        assert_eq!(date_distance_days("2025-07-01", "2025-07-02"), Some(1));
        assert_eq!(
            extract_date_ymd("2025-7-1 - Chizuru's Thanks").as_deref(),
            Some("2025-07-01")
        );
        assert!(part_tokens_match(&["15".into()], &["1.5".into()]));
        assert!(!part_tokens_match(&["1".into()], &["2".into()]));

        let en: BTreeSet<String> = ["en".into()].into();
        let jp: BTreeSet<String> = ["jp".into()].into();
        assert!(variant_conflict_penalty(&en, &jp) >= 0.3);
    }
}
