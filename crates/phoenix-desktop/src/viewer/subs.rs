//! External subtitle files for the video player: `.srt`, `.vtt` and `.ass` / `.ssa` parsing and
//! cue lookup, plus discovery of subtitle files that sit next to a video.
//!
//! The native player has no subtitle track API, so the viewer draws the active cue itself
//! (styling tags are stripped; ASS positioning and effects are ignored). Everything here is pure
//! and runs off the UI thread except [`active`], which is a binary search.

use std::path::{Path, PathBuf};

/// Largest subtitle file read (a feature-length `.ass` with styles is well under this).
pub const MAX_SUBTITLE_BYTES: u64 = 8 * 1024 * 1024;

/// One timed line of text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// A loaded subtitle file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleTrack {
    /// File name shown in the track menu.
    pub name: String,
    pub path: PathBuf,
    pub cues: Vec<Cue>,
}

/// Decodes subtitle bytes: UTF-8 (BOM stripped) or UTF-16 with a BOM; anything else is read
/// lossily as UTF-8.
pub fn decode_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    let utf16 = |rest: &[u8], le: bool| -> String {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    };
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(rest, false);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Parses `.srt` / `.vtt` / `.ass` / `.ssa` text by extension (case-insensitive, no dot).
pub fn parse(text: &str, ext: &str) -> Result<Vec<Cue>, String> {
    let mut cues = match ext.to_ascii_lowercase().as_str() {
        "srt" | "vtt" => parse_timed_blocks(text),
        "ass" | "ssa" => parse_ass(text),
        other => return Err(format!("Unsupported subtitle format .{other}")),
    };
    if cues.is_empty() {
        return Err("No subtitle lines found in this file".to_string());
    }
    cues.sort_by_key(|c| (c.start_ms, c.end_ms));
    Ok(cues)
}

/// Reads and parses one subtitle file (size-capped).
pub fn load(path: &Path) -> Result<SubtitleTrack, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("Cannot read subtitle file: {e}"))?;
    if !meta.is_file() || meta.len() > MAX_SUBTITLE_BYTES {
        return Err("Subtitle file is missing or too large".to_string());
    }
    let bytes = std::fs::read(path).map_err(|e| format!("Cannot read subtitle file: {e}"))?;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let cues = parse(&decode_text(&bytes), ext)?;
    Ok(SubtitleTrack {
        name: path.file_name().map_or_else(
            || "subtitles".to_string(),
            |n| n.to_string_lossy().into_owned(),
        ),
        path: path.to_path_buf(),
        cues,
    })
}

/// The cue showing at `ms`, if any (the latest-starting one when cues overlap).
pub fn active(cues: &[Cue], ms: u64) -> Option<&Cue> {
    let end = cues.partition_point(|c| c.start_ms <= ms);
    cues[..end].iter().rev().take(8).find(|c| ms < c.end_ms)
}

/// Subtitle files next to `video`: same stem, optionally followed by a language tag
/// (`clip.srt`, `clip.en.srt`, `clip.forced.ass`), sorted by name.
pub fn sidecars(video: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(stem)) = (video.parent(), video.file_stem().and_then(|s| s.to_str()))
    else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let stem_lower = stem.to_lowercase();
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let ext = path.extension()?.to_str()?.to_ascii_lowercase();
            if !matches!(ext.as_str(), "srt" | "vtt" | "ass" | "ssa") {
                return None;
            }
            let name = path.file_stem()?.to_str()?.to_lowercase();
            let tail = name.strip_prefix(&stem_lower)?;
            (tail.is_empty() || tail.starts_with('.')).then_some(path)
        })
        .collect();
    found.sort();
    found
}

/// `HH:MM:SS,mmm`, `HH:MM:SS.mmm`, `MM:SS.mmm` (VTT) or ASS `H:MM:SS.cc`.
fn parse_timestamp(raw: &str) -> Option<u64> {
    let raw = raw.trim().replace(',', ".");
    let (clock, frac) = raw.split_once('.').unwrap_or((raw.as_str(), "0"));
    let parts: Vec<&str> = clock.split(':').collect();
    let (h, m, s) = match parts.as_slice() {
        [m, s] => (0u64, m.parse::<u64>().ok()?, s.parse::<u64>().ok()?),
        [h, m, s] => (h.parse().ok()?, m.parse().ok()?, s.parse().ok()?),
        _ => return None,
    };
    if m >= 60 || s >= 60 {
        return None;
    }
    // `frac` is a decimal fraction of a second with any number of digits (cs, ms, µs).
    let digits: String = frac
        .chars()
        .take_while(char::is_ascii_digit)
        .take(3)
        .collect();
    if digits.is_empty() && !frac.is_empty() {
        return None;
    }
    let millis = format!("{digits:0<3}").parse::<u64>().ok()?;
    Some(((h * 60 + m) * 60 + s) * 1000 + millis)
}

fn parse_timed_blocks(text: &str) -> Vec<Cue> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    for block in text.split("\n\n") {
        let lines: Vec<&str> = block.lines().collect();
        let Some(at) = lines.iter().position(|l| l.contains("-->")) else {
            continue;
        };
        let Some((start, rest)) = lines[at].split_once("-->") else {
            continue;
        };
        // VTT may append cue settings after the end time.
        let end = rest.split_whitespace().next().unwrap_or("");
        let (Some(start_ms), Some(end_ms)) = (parse_timestamp(start), parse_timestamp(end)) else {
            continue;
        };
        let body = lines[at + 1..].join("\n");
        let body = clean_text(&body);
        if !body.is_empty() && end_ms > start_ms {
            cues.push(Cue {
                start_ms,
                end_ms,
                text: body,
            });
        }
    }
    cues
}

fn parse_ass(text: &str) -> Vec<Cue> {
    let mut cues = Vec::new();
    let mut in_events = false;
    let (mut start_col, mut end_col, mut text_col) = (1usize, 2usize, 9usize);
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_events = line.eq_ignore_ascii_case("[events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(format) = line.strip_prefix("Format:") {
            let cols: Vec<String> = format
                .split(',')
                .map(|c| c.trim().to_ascii_lowercase())
                .collect();
            let find =
                |name: &str, default: usize| cols.iter().position(|c| c == name).unwrap_or(default);
            start_col = find("start", 1);
            end_col = find("end", 2);
            text_col = find("text", cols.len().saturating_sub(1));
            continue;
        }
        let Some(dialogue) = line.strip_prefix("Dialogue:") else {
            continue;
        };
        // The text column is last and may itself contain commas.
        let fields: Vec<&str> = dialogue.trim_start().splitn(text_col + 1, ',').collect();
        let (Some(start), Some(end), Some(body)) = (
            fields.get(start_col),
            fields.get(end_col),
            fields.get(text_col),
        ) else {
            continue;
        };
        let (Some(start_ms), Some(end_ms)) = (parse_timestamp(start), parse_timestamp(end)) else {
            continue;
        };
        let body = clean_text(
            &body
                .replace("\\N", "\n")
                .replace("\\n", "\n")
                .replace("\\h", " "),
        );
        if !body.is_empty() && end_ms > start_ms {
            cues.push(Cue {
                start_ms,
                end_ms,
                text: body,
            });
        }
    }
    cues
}

/// Strips `<i>`-style HTML tags and `{\an8}`-style ASS override blocks, trims each line.
fn clean_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    let mut in_override = false;
    for ch in raw.chars() {
        match ch {
            '<' if !in_override => in_tag = true,
            '>' if in_tag => in_tag = false,
            '{' if !in_tag => in_override = true,
            '}' if in_override => in_override = false,
            _ if in_tag || in_override => {}
            _ => out.push(ch),
        }
    }
    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRT: &str = "1\r\n00:00:01,000 --> 00:00:02,500\r\n<i>Hello</i>\r\nthere\r\n\r\n2\r\n00:00:03,000 --> 00:00:04,000\r\n{\\an8}Top\r\n\r\n";

    #[test]
    fn srt_parses_times_and_strips_tags() {
        let cues = parse(SRT, "srt").unwrap();
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start_ms, 1000);
        assert_eq!(cues[0].end_ms, 2500);
        assert_eq!(cues[0].text, "Hello\nthere");
        assert_eq!(cues[1].text, "Top");
    }

    #[test]
    fn vtt_accepts_short_timestamps_and_cue_settings() {
        let vtt = "WEBVTT\n\nNOTE comment\n\nintro\n00:05.000 --> 00:07.250 align:start\nLine\n";
        let cues = parse(vtt, "vtt").unwrap();
        assert_eq!(cues.len(), 1);
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (5000, 7250));
    }

    #[test]
    fn ass_reads_the_event_format_and_commas_in_text() {
        let ass = "[Script Info]\nTitle: x\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.50,0:00:03.00,Default,,0,0,0,,{\\i1}Wait, what?\\Nreally\n";
        let cues = parse(ass, "ass").unwrap();
        assert_eq!(cues.len(), 1);
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (1500, 3000));
        assert_eq!(cues[0].text, "Wait, what?\nreally");
    }

    #[test]
    fn unsupported_and_empty_files_report_clearly() {
        assert!(parse("x", "txt").unwrap_err().contains("Unsupported"));
        assert!(
            parse("not a subtitle", "srt")
                .unwrap_err()
                .contains("No subtitle")
        );
    }

    #[test]
    fn active_cue_lookup_respects_gaps_and_overlap() {
        let cues = parse(SRT, "srt").unwrap();
        assert!(active(&cues, 500).is_none());
        assert_eq!(active(&cues, 1000).unwrap().start_ms, 1000);
        assert!(active(&cues, 2500).is_none());
        assert_eq!(active(&cues, 3500).unwrap().text, "Top");
        let overlap = vec![
            Cue {
                start_ms: 0,
                end_ms: 10_000,
                text: "long".into(),
            },
            Cue {
                start_ms: 2000,
                end_ms: 3000,
                text: "short".into(),
            },
        ];
        assert_eq!(active(&overlap, 2500).unwrap().text, "short");
        assert_eq!(active(&overlap, 5000).unwrap().text, "long");
    }

    #[test]
    fn utf16_with_bom_decodes() {
        let mut bytes = vec![0xFF, 0xFE];
        for u in "1\n00:00:01,000 --> 00:00:02,000\nhi\n".encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        let cues = parse(&decode_text(&bytes), "srt").unwrap();
        assert_eq!(cues[0].text, "hi");
    }

    #[test]
    fn sidecars_match_stem_and_language_tags_only() {
        let dir = std::env::temp_dir().join(format!("suzaku-subs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "clip.mp4",
            "clip.srt",
            "clip.en.srt",
            "clip2.srt",
            "clipx.vtt",
            "other.ass",
        ] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        let names: Vec<String> = sidecars(&dir.join("clip.mp4"))
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["clip.en.srt", "clip.srt"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
