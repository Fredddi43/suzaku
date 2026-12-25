//! Naming and classification rules for files entering a library, shared by the desktop import
//! and the daemon upload so both store the same safe names and pick the same [`MediaKind`].

use crate::MediaKind;

/// Longest stored file name, in UTF-8 bytes.
const MAX_NAME_BYTES: usize = 180;

/// Reduces a file name to one safe path component (no separators, control characters,
/// Windows-reserved characters or Windows device names).
pub fn sanitize_filename(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    let cleaned: String = base
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches(|ch: char| ch == '.' || ch == ' ');
    if cleaned.is_empty() {
        return None;
    }
    // Keep names bounded without splitting a UTF-8 character.
    let mut out = String::new();
    for ch in cleaned.chars() {
        if out.len() + ch.len_utf8() > MAX_NAME_BYTES {
            break;
        }
        out.push(ch);
    }
    // Truncating can leave trailing dots or spaces, which Windows silently strips.
    let out = out.trim_end_matches(['.', ' ']).to_string();
    if out.is_empty() {
        return None;
    }
    // `CON`, `con.txt`, `NUL.tar.gz`: a device name is reserved with or without an extension.
    if is_windows_reserved_stem(out.split('.').next().unwrap_or(&out)) {
        return Some(format!("_{out}"));
    }
    Some(out)
}

/// Whether `stem` (the part of a name before its first dot) is a Windows device name.
fn is_windows_reserved_stem(stem: &str) -> bool {
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9']))
}

/// Normalized font file extensions supported for specimen previews and `font` Smart Folder rules.
pub const FONT_EXTENSIONS: &[&str] = &["ttf", "otf", "woff", "woff2", "ttc"];

/// Returns `true` when `ext` (with or without leading dot, case-insensitive) is a font extension.
pub fn is_font_ext(ext: &str) -> bool {
    let clean = ext.trim().trim_start_matches('.');
    FONT_EXTENSIONS
        .iter()
        .any(|candidate| clean.eq_ignore_ascii_case(candidate))
}

/// Normalized 3D model file extensions supported for studio preview rendering and `kind:3d`
/// queries while remaining [`MediaKind::Other`] in the catalog schema.
pub const MODEL_3D_EXTENSIONS: &[&str] = &["glb", "gltf", "obj", "fbx", "stl"];

/// Returns `true` when `ext` (with or without leading dot, case-insensitive) is a supported
/// 3D model extension (`.glb`, `.gltf`, `.obj`, `.fbx`, `.stl`).
pub fn is_3d_model_ext(ext: &str) -> bool {
    let clean = ext.trim().trim_start_matches('.');
    MODEL_3D_EXTENSIONS
        .iter()
        .any(|candidate| clean.eq_ignore_ascii_case(candidate))
}

/// Normalized camera RAW file extensions decoded via `phoenix-media::raw` and classified as
/// [`MediaKind::Image`].
pub const RAW_EXTENSIONS: &[&str] = &[
    "dng", "cr2", "cr3", "nef", "arw", "orf", "rw2", "pef", "raf", "srw",
];

/// Returns `true` when `ext` (with or without leading dot, case-insensitive) is a supported
/// camera RAW extension.
pub fn is_raw_ext(ext: &str) -> bool {
    let clean = ext.trim().trim_start_matches('.');
    RAW_EXTENSIONS
        .iter()
        .any(|candidate| clean.eq_ignore_ascii_case(candidate))
}

/// The [`MediaKind`] for a normalized (lowercase, dotless) extension. `animated` marks a WebP
/// whose header carries the animation flag.
pub fn kind_for(ext: &str, animated: bool) -> MediaKind {
    match ext {
        "gif" | "apng" => MediaKind::AnimatedImage,
        "webp" if animated => MediaKind::AnimatedImage,
        "jpg" | "jpeg" | "png" | "webp" | "avif" | "heic" | "heif" | "bmp" | "tif" | "tiff"
        | "svg" | "svgz" | "ico" | "psd" | "dng" | "cr2" | "cr3" | "nef" | "arw" | "orf"
        | "rw2" | "pef" | "raf" | "srw" => MediaKind::Image,
        "mp4" | "mov" | "webm" | "mkv" | "m4v" | "avi" | "wmv" | "flv" => MediaKind::Video,
        _ => MediaKind::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_are_reduced_to_a_safe_component() {
        assert_eq!(
            sanitize_filename("../../etc/passwd").as_deref(),
            Some("passwd")
        );
        assert_eq!(
            sanitize_filename("C:\\temp\\pic.jpg").as_deref(),
            Some("pic.jpg")
        );
        assert_eq!(
            sanitize_filename("a<b>c?.png").as_deref(),
            Some("a_b_c_.png")
        );
        assert_eq!(sanitize_filename("..").as_deref(), None);
        assert_eq!(sanitize_filename("   ").as_deref(), None);
        assert!(sanitize_filename(&"é".repeat(400)).expect("name").len() <= MAX_NAME_BYTES);
    }

    #[test]
    fn trailing_dots_and_spaces_are_trimmed_even_after_truncation() {
        assert_eq!(
            sanitize_filename("photo.jpg. . ").as_deref(),
            Some("photo.jpg")
        );
        // The cut lands right after a dot: Windows would strip it, so it is trimmed here.
        let raw = format!("{}.{}", "a".repeat(MAX_NAME_BYTES - 1), "b".repeat(20));
        let safe = sanitize_filename(&raw).expect("name");
        assert_eq!(safe, "a".repeat(MAX_NAME_BYTES - 1));
        let raw = format!("x{}", ". ".repeat(200));
        assert_eq!(sanitize_filename(&raw).as_deref(), Some("x"));
    }

    #[test]
    fn windows_device_names_are_made_safe_with_or_without_an_extension() {
        for raw in [
            "CON",
            "con",
            "PRN.txt",
            "aux.tar.gz",
            "NUL",
            "Nul.png",
            "COM1",
            "com9.jpg",
            "LPT1",
            "lpt9.png",
            "CON .txt",
        ] {
            let safe = sanitize_filename(raw).unwrap();
            assert!(safe.starts_with('_'), "{raw} -> {safe}");
            assert!(
                !is_windows_reserved_stem(safe.split('.').next().unwrap()),
                "{raw} -> {safe} must not be a device name"
            );
        }
        // Names that merely contain or resemble one stay as they were.
        for raw in [
            "console.png",
            "COM0.png",
            "COM10.png",
            "lpt.png",
            "nulled",
            "a.con",
        ] {
            assert_eq!(sanitize_filename(raw).as_deref(), Some(raw));
        }
    }

    #[test]
    fn media_kinds_follow_the_extension() {
        assert_eq!(kind_for("jpg", false), MediaKind::Image);
        assert_eq!(kind_for("gif", false), MediaKind::AnimatedImage);
        assert_eq!(kind_for("webp", false), MediaKind::Image);
        assert_eq!(kind_for("webp", true), MediaKind::AnimatedImage);
        assert_eq!(kind_for("svg", false), MediaKind::Image);
        assert_eq!(kind_for("svgz", false), MediaKind::Image);
        assert_eq!(kind_for("psd", false), MediaKind::Image);
        assert_eq!(kind_for("mkv", false), MediaKind::Video);
        assert_eq!(kind_for("zip", false), MediaKind::Other);
        assert_eq!(kind_for("ttf", false), MediaKind::Other);
        assert!(is_font_ext("ttf"));
        assert!(is_font_ext(".OTF"));
        assert!(is_font_ext("woff"));
        assert!(is_font_ext("WOFF2"));
        assert!(is_font_ext("ttc"));
        assert!(!is_font_ext("png"));
        for raw_ext in RAW_EXTENSIONS {
            assert_eq!(kind_for(raw_ext, false), MediaKind::Image, "{raw_ext}");
            assert!(is_raw_ext(raw_ext), "{raw_ext}");
            assert!(is_raw_ext(&format!(".{}", raw_ext.to_ascii_uppercase())));
        }
        assert!(!is_raw_ext("jpg"));
        assert!(!is_raw_ext("tiff"));
        for model_ext in MODEL_3D_EXTENSIONS {
            assert_eq!(kind_for(model_ext, false), MediaKind::Other, "{model_ext}");
            assert!(is_3d_model_ext(model_ext), "{model_ext}");
            assert!(is_3d_model_ext(&format!(
                ".{}",
                model_ext.to_ascii_uppercase()
            )));
        }
        assert!(!is_3d_model_ext("png"));
        assert!(!is_3d_model_ext("blend"));
    }
}
