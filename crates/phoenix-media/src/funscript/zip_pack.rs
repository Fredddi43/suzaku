//! Fast, bounded Central-Directory inspection and extraction of `.funscript` entries from `.zip`
//! archives (e.g. EroScripts script packs or watched Downloads folders containing large non-script
//! archives).

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use super::MAX_FUNSCRIPT_BYTES;

/// Maximum directory entries inspected in a single `.zip` archive.
pub const MAX_ZIP_ENTRIES: usize = 4_096;
/// Maximum cumulative uncompressed bytes extracted from a single `.zip` archive (128 MiB).
pub const MAX_ZIP_TOTAL_EXTRACTED_BYTES: u64 = 128 * 1024 * 1024;

/// Summary of a `.zip` archive's Central Directory without decompressing any payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ZipInspection {
    /// True iff the archive has at least one `.funscript` file and zero non-script/non-doc files.
    pub is_pure_funscript_pack: bool,
    pub funscript_entries: usize,
    pub non_doc_entries: usize,
}

/// One `.funscript` file extracted safely from a `.zip` archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedZipScript {
    /// Normalized forward-slash relative path inside the archive.
    pub relative_path: String,
    /// Original filename stem without `.funscript`.
    pub file_stem: String,
    /// Grouping key combining the parent folder inside the archive and normalized base stem.
    pub folder_key: String,
    /// Raw file bytes (size-bounded to `MAX_FUNSCRIPT_BYTES`).
    pub bytes: Vec<u8>,
}

fn is_safe_entry_name(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('/')
        || name.starts_with('\\')
        || name.contains('\0')
        || name.contains(':')
        || name.chars().any(|c| c.is_control())
    {
        return false;
    }
    for segment in name.split(['/', '\\']) {
        if segment == ".." {
            return false;
        }
    }
    true
}

fn is_ignored_meta_entry(norm: &str) -> bool {
    let lower = norm.to_ascii_lowercase();
    if lower.starts_with("__macosx/") || lower.contains("/__macosx/") {
        return true;
    }
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    file.is_empty()
        || file.starts_with("._")
        || matches!(file, ".ds_store" | "desktop.ini" | "thumbs.db")
}

fn is_harmless_doc_entry(norm: &str) -> bool {
    let lower = norm.to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    if matches!(file, "readme" | "license" | "copying" | "credits") {
        return true;
    }
    file.ends_with(".txt") || file.ends_with(".md") || file.ends_with(".nfo")
}

fn is_funscript_entry(norm: &str) -> bool {
    let lower = norm.to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    !file.starts_with("._") && file.ends_with(".funscript")
}

fn normalize_entry_path(raw: &str) -> String {
    raw.replace('\\', "/").trim_matches('/').to_string()
}

/// Inspects only the ZIP Central Directory (`<1 ms` even on multi-gigabyte archives) to classify
/// whether `path` contains `.funscript` files and whether it is a pure funscript pack.
pub fn inspect_zip_path(path: &Path) -> io::Result<ZipInspection> {
    let file = File::open(path)?;
    let archive = zip::ZipArchive::new(file)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    inspect_archive(&archive)
}

fn inspect_archive<R: Read + io::Seek>(archive: &zip::ZipArchive<R>) -> io::Result<ZipInspection> {
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("zip archive has too many entries ({})", archive.len()),
        ));
    }
    let mut funscript_entries = 0usize;
    let mut non_doc_entries = 0usize;
    for idx in 0..archive.len() {
        let raw_name = match archive.name_for_index(idx) {
            Some(Ok(name)) => name,
            // Non-UTF-8 (e.g. Shift-JIS/CP437) or unreadable entry names must fail closed as
            // non-doc entries so a mixed archive is NEVER misclassified as pure and deleted.
            Some(Err(_)) | None => {
                non_doc_entries += 1;
                continue;
            }
        };
        let raw_name = raw_name.as_ref();
        if raw_name.ends_with('/') || raw_name.ends_with('\\') {
            continue;
        }
        if !is_safe_entry_name(raw_name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "zip archive contains unsafe entry path",
            ));
        }
        let norm = normalize_entry_path(raw_name);
        if is_ignored_meta_entry(&norm) {
            continue;
        }
        if is_funscript_entry(&norm) {
            funscript_entries += 1;
        } else if !is_harmless_doc_entry(&norm) {
            non_doc_entries += 1;
        }
    }
    Ok(ZipInspection {
        is_pure_funscript_pack: funscript_entries >= 1 && non_doc_entries == 0,
        funscript_entries,
        non_doc_entries,
    })
}

/// Inspects a `.zip` archive and extracts all `.funscript` entries safely with strict size and
/// total-byte caps so forged ZIP headers cannot exhaust memory.
pub fn extract_zip_funscripts(path: &Path) -> io::Result<(ZipInspection, Vec<ExtractedZipScript>)> {
    let file = File::open(path)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let inspection = inspect_archive(&archive)?;
    if inspection.funscript_entries == 0 {
        return Ok((inspection, Vec::new()));
    }
    let mut out = Vec::with_capacity(inspection.funscript_entries);
    let mut total_bytes = 0u64;
    for idx in 0..archive.len() {
        let raw_name = match archive.name_for_index(idx) {
            Some(Ok(name)) => name.into_owned(),
            _ => continue,
        };
        if raw_name.ends_with('/') || raw_name.ends_with('\\') {
            continue;
        }
        if !is_safe_entry_name(&raw_name) {
            continue;
        }
        let norm = normalize_entry_path(&raw_name);
        if is_ignored_meta_entry(&norm) || !is_funscript_entry(&norm) {
            continue;
        }
        let entry = archive
            .by_index(idx)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        if entry.is_dir() {
            continue;
        }
        if entry.size() > MAX_FUNSCRIPT_BYTES as u64 {
            continue;
        }
        let remaining_budget = MAX_ZIP_TOTAL_EXTRACTED_BYTES.saturating_sub(total_bytes);
        let read_limit = (MAX_FUNSCRIPT_BYTES as u64).min(remaining_budget);
        let mut bytes = Vec::new();
        entry
            .take(read_limit.saturating_add(1))
            .read_to_end(&mut bytes)?;
        // Always charge decompressed bytes against the archive budget BEFORE any per-entry skip
        // so forged headers / oversized entries cannot decompress gigabytes past the 128 MiB cap.
        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
        if total_bytes > MAX_ZIP_TOTAL_EXTRACTED_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "zip archive exceeds maximum extracted funscript size",
            ));
        }
        if bytes.len() > MAX_FUNSCRIPT_BYTES {
            continue;
        }
        let (parent_dir, file_name) = match norm.rsplit_once('/') {
            Some((p, f)) => (p, f),
            None => ("", norm.as_str()),
        };
        let file_stem = file_name
            .strip_suffix(".funscript")
            .or_else(|| {
                let len = file_name.len();
                (len > 10 && file_name[len - 10..].eq_ignore_ascii_case(".funscript"))
                    .then(|| &file_name[..len - 10])
            })
            .unwrap_or(file_name)
            .to_string();
        let (base_stem, _axis) = super::split_script_axis_stem(&file_stem);
        let folder_key = if parent_dir.is_empty() {
            super::name_key(&base_stem)
        } else {
            format!(
                "{}/{}",
                super::name_key(parent_dir),
                super::name_key(&base_stem)
            )
        };
        out.push(ExtractedZipScript {
            relative_path: norm,
            file_stem,
            folder_key,
            bytes,
        });
    }
    Ok((inspection, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn make_zip(entries: &[(&str, &[u8])]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pack.zip");
        let file = File::create(&path).unwrap();
        let mut w = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        for (name, data) in entries {
            w.start_file(*name, opts).unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap();
        (dir, path)
    }

    #[test]
    fn pure_funscript_zip_pack_is_detected_and_extracted_with_group_keys() {
        let script = br#"{"actions":[{"at":0,"pos":10},{"at":500,"pos":90}]}"#;
        let (_dir, path) = make_zip(&[
            ("Artist/Clip.funscript", script),
            ("Artist/Clip.roll.funscript", script),
            ("README.txt", b"Enjoy"),
            (".DS_Store", b"x"),
            ("__MACOSX/._Clip.funscript", b"x"),
        ]);
        let (info, extracted) = extract_zip_funscripts(&path).unwrap();
        assert!(info.is_pure_funscript_pack);
        assert_eq!(info.funscript_entries, 2);
        assert_eq!(info.non_doc_entries, 0);
        assert_eq!(extracted.len(), 2);
        assert_eq!(extracted[0].folder_key, extracted[1].folder_key);
    }

    #[test]
    fn mixed_zip_with_video_or_executable_is_never_pure() {
        let script = br#"{"actions":[{"at":0,"pos":10}]}"#;
        let (_dir, path) = make_zip(&[("Clip.funscript", script), ("Clip.mp4", b"fakevideo")]);
        let (info, extracted) = extract_zip_funscripts(&path).unwrap();
        assert!(!info.is_pure_funscript_pack);
        assert_eq!(info.funscript_entries, 1);
        assert_eq!(info.non_doc_entries, 1);
        assert_eq!(extracted.len(), 1);
    }

    #[test]
    fn traversal_and_colon_entries_are_rejected() {
        let (_dir, path) = make_zip(&[("../evil.funscript", b"{}")]);
        assert!(inspect_zip_path(&path).is_err());

        let (_dir2, path2) = make_zip(&[("C:evil.funscript", b"{}")]);
        assert!(inspect_zip_path(&path2).is_err());
    }

    #[test]
    fn non_utf8_entry_makes_zip_mixed_and_never_pure() {
        let script = br#"{"actions":[{"at":0,"pos":10}]}"#;
        let (_dir, path) = make_zip(&[("clip.funscript", script), ("ZZZZ.mp4", b"video")]);
        // Patch the second entry name in both Local File Header and Central Directory to invalid
        // UTF-8 bytes (Shift-JIS-like `0x82 0xA0`) so `name_for_index` returns `Some(Err(_))`.
        let mut raw = std::fs::read(&path).unwrap();
        let needle = b"ZZZZ.mp4";
        let mut patched = 0usize;
        for i in 0..=raw.len().saturating_sub(needle.len()) {
            if &raw[i..i + needle.len()] == needle {
                raw[i] = 0x82;
                raw[i + 1] = 0xA0;
                patched += 1;
            }
        }
        assert_eq!(
            patched, 2,
            "expected local + central directory header match"
        );
        std::fs::write(&path, &raw).unwrap();

        let insp = inspect_zip_path(&path).unwrap();
        assert!(
            !insp.is_pure_funscript_pack,
            "non-UTF-8 entry must never be pure"
        );
        assert_eq!(insp.funscript_entries, 1);
        assert_eq!(insp.non_doc_entries, 1);
    }

    #[test]
    fn zip_bomb_total_budget_caps_oversized_skipped_entries() {
        // 3 entries of 65 MiB of zeros (compresses to ~65 KiB each with deflate, > MAX_FUNSCRIPT_BYTES).
        // Without charging skipped bytes to `total_bytes`, all 3 would decompress (195 MiB > 128 MiB).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bomb.zip");
        let file = File::create(&path).unwrap();
        let mut w = zip::ZipWriter::new(file);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let chunk = vec![b' '; 1024 * 1024];
        for n in 0..3 {
            w.start_file(format!("huge_{n}.funscript"), opts).unwrap();
            for _ in 0..64 {
                w.write_all(&chunk).unwrap();
            }
        }
        w.finish().unwrap();

        let err = extract_zip_funscripts(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
