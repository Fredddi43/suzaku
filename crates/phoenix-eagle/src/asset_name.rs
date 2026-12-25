//! Portable names shared by explicit sync and standalone library exports.

use phoenix_core::{PhoenixError, Result};

/// Keep display names separate from the portable filenames used for assets.
pub(crate) fn safe_file_stem(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return "item".to_string();
    }
    let base = trimmed
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || (base.starts_with("COM") || base.starts_with("LPT"))
        && matches!(
            &base[3..],
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
    {
        return format!("_{trimmed}");
    }
    trimmed.to_string()
}

pub(crate) fn safe_extension(ext: &str) -> bool {
    ext.len() <= 64
        && ext
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'+'))
}

/// Outgoing sync must use the same name in the JSON and on disk. Reserve
/// space for both the extension and the longest supported thumbnail suffix.
pub(crate) fn synced_stem(name: &str, ext: &str) -> String {
    let mut stem = safe_file_stem(name);
    let limit = 255usize.saturating_sub((ext.len() + 1).max("_thumbnail.webp".len()));
    if stem.len() > limit {
        let mut end = limit;
        while !stem.is_char_boundary(end) {
            end -= 1;
        }
        stem = safe_file_stem(&stem[..end]);
    }
    if (stem.eq_ignore_ascii_case("metadata") && ext.eq_ignore_ascii_case("json"))
        || (ext.is_empty() && stem.eq_ignore_ascii_case("metadata.json"))
    {
        stem.insert(0, '_');
    }
    stem
}

pub(crate) fn payload_name(stem: &str, ext: &str) -> Result<String> {
    let name = if ext.is_empty() {
        stem.to_owned()
    } else {
        format!("{stem}.{ext}")
    };
    if name.eq_ignore_ascii_case("metadata.json") || !safe_extension(ext) {
        return Err(PhoenixError::InvalidInput(
            "The original has a reserved or invalid filename.".into(),
        ));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_stems_and_extensions_cannot_collide_with_metadata() {
        assert_eq!(safe_file_stem("a/b:c?"), "a_b_c_");
        assert_eq!(safe_file_stem("..."), "item");
        assert_eq!(safe_file_stem("COM1.txt"), "_COM1.txt");
        assert_eq!(payload_name("nomedia", "").unwrap(), "nomedia");
        assert!(payload_name("Metadata", "JSON").is_err());
        assert!(payload_name("metadata.json", "").is_err());
    }

    #[test]
    fn synced_names_leave_room_for_sidecars_and_survive_a_second_pass() {
        for (input, ext) in [
            ("日".repeat(200), "png"),
            ("NUL".into(), "mp4"),
            ("metadata".into(), "json"),
            ("metadata.json".into(), ""),
            ("x".repeat(400), "webp"),
        ] {
            let name = synced_stem(&input, ext);
            assert_eq!(synced_stem(&name, ext), name);
            assert!(payload_name(&name, ext).unwrap().len() <= 255);
            assert!(format!("{name}_thumbnail.webp").len() <= 255);
        }
    }
}
