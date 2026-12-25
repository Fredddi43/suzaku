//! Bounded reads of full prompt fields. The inspector's short text previews
//! intentionally stop well before many ComfyUI graphs reach their text nodes.
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use super::Tags;

const MAX_TEXT: usize = 2 * 1024 * 1024;
const MAX_CHUNKS: usize = 8192;

pub(super) fn read(path: &Path, tags: &mut Tags) -> io::Result<()> {
    let mut f = BufReader::new(File::open(path)?);
    let mut header = [0; 12];
    f.read_exact(&mut header)?;
    if &header[..8] == b"\x89PNG\r\n\x1a\n" {
        f.seek(SeekFrom::Start(8))?;
        png(&mut f, tags)?;
    } else if &header[..4] == b"RIFF" && &header[8..] == b"WEBP" {
        webp(&mut f, tags)?;
    } else if header.starts_with(&[0xff, 0xd8, 0xff]) {
        f.rewind()?;
        // APP1 is bounded by a 16-bit segment length. Stop at the first scan.
        if let Ok(exif) = exif::Reader::new().read_from_container(&mut f) {
            add_exif(tags, &exif);
        }
    }
    Ok(())
}

fn webp(f: &mut (impl Read + Seek), tags: &mut Tags) -> io::Result<()> {
    for _ in 0..MAX_CHUNKS {
        let mut chunk = [0; 8];
        match f.read_exact(&mut chunk) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            result => result?,
        }
        let size = u32::from_le_bytes(chunk[4..].try_into().unwrap());
        if &chunk[..4] == b"EXIF" {
            if size as usize <= MAX_TEXT {
                let mut buf = vec![0; size as usize];
                f.read_exact(&mut buf)?;
                if buf.starts_with(b"Exif\0\0") {
                    buf.drain(..6);
                }
                if let Ok(exif) = exif::Reader::new().read_raw(buf) {
                    add_exif(tags, &exif);
                }
            }
            break;
        }
        f.seek(SeekFrom::Current(i64::from(size) + i64::from(size % 2)))?;
    }
    Ok(())
}

fn add_exif(tags: &mut Tags, exif: &exif::Exif) {
    use exif::{In, Tag, Value};
    for key in [
        Tag::Make,
        Tag::Model,
        Tag::ImageDescription,
        Tag::UserComment,
    ] {
        if let Some(field) = exif.get_field(key, In::PRIMARY) {
            let data = match &field.value {
                Value::Undefined(b, _) => b.as_slice(),
                Value::Ascii(values) if !values.is_empty() => &values[0],
                _ => continue,
            };
            let text = decode_comment(data);
            tags.exif_text(&text, key == Tag::UserComment);
        }
    }
}

fn decode_comment(data: &[u8]) -> String {
    if let Some(bytes) = data.strip_prefix(b"UNICODE\0") {
        // A1111 / piexif uses UTF-16BE without a BOM.
        let little = bytes.starts_with(&[0xff, 0xfe]);
        let bytes = if little || bytes.starts_with(&[0xfe, 0xff]) {
            &bytes[2..]
        } else {
            bytes
        };
        let words = bytes.as_chunks::<2>().0.iter().map(|pair| {
            let bytes = [pair[0], pair[1]];
            if little {
                u16::from_le_bytes(bytes)
            } else {
                u16::from_be_bytes(bytes)
            }
        });
        String::from_utf16_lossy(&words.collect::<Vec<_>>())
    } else {
        let bytes = data.strip_prefix(b"ASCII\0\0\0").unwrap_or(data);
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn png(f: &mut (impl Read + Seek), tags: &mut Tags) -> io::Result<()> {
    let mut remaining = MAX_TEXT;
    let mut input_budget = 2 * MAX_TEXT;
    for _ in 0..MAX_CHUNKS {
        let mut chunk = [0; 8];
        f.read_exact(&mut chunk)?;
        let len = u32::from_be_bytes(chunk[..4].try_into().unwrap());
        let kind = &chunk[4..];
        if kind == b"IEND" || remaining == 0 {
            break;
        }
        if !matches!(kind, b"tEXt" | b"iTXt" | b"zTXt") || len as usize > input_budget {
            f.seek(SeekFrom::Current(i64::from(len) + 4))?;
            continue;
        }
        input_budget -= len as usize;
        let mut data = vec![0; len as usize];
        let mut checksum = [0; 4];
        f.read_exact(&mut data)?;
        f.read_exact(&mut checksum)?;
        let mut crc = crc32fast::Hasher::new();
        crc.update(kind);
        crc.update(&data);
        if crc.finalize() != u32::from_be_bytes(checksum) {
            continue;
        }
        let Some((key, text)) = png_text(kind, &data, &mut remaining) else {
            continue;
        };
        tags.field(key, &text);
    }
    Ok(())
}

fn nul_split(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = bytes.iter().position(|b| *b == 0)?;
    Some((&bytes[..end], &bytes[end + 1..]))
}

fn png_text<'a>(kind: &[u8], data: &'a [u8], budget: &mut usize) -> Option<(&'a str, String)> {
    let (key, bytes) = nul_split(data)?;
    let key = std::str::from_utf8(key).ok()?;
    if !key.eq_ignore_ascii_case("prompt") && !key.eq_ignore_ascii_case("parameters") {
        return None;
    }
    let (bytes, compressed) = match kind {
        b"tEXt" => (bytes, false),
        b"zTXt" => (bytes.strip_prefix(&[0])?, true),
        b"iTXt" if bytes.len() >= 2 && bytes[0] <= 1 && bytes[1] == 0 => {
            let (_, translated) = nul_split(&bytes[2..])?;
            let (_, text) = nul_split(translated)?;
            (text, bytes[0] == 1)
        }
        _ => return None,
    };
    let mut inflated = Vec::new();
    let bytes = if compressed {
        let result = flate2::read::ZlibDecoder::new(bytes)
            .take(*budget as u64 + 1)
            .read_to_end(&mut inflated);
        if result.is_err() {
            *budget = budget.saturating_sub(inflated.len());
            return None;
        }
        &inflated
    } else {
        bytes
    };
    if bytes.len() > *budget {
        *budget = 0;
        return None;
    }
    *budget -= bytes.len();
    // Many PNG writers encode tEXt in UTF-8 even though the spec says Latin-1.
    let text = match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) if kind != b"iTXt" => bytes.iter().copied().map(char::from).collect(),
        Err(_) => return None,
    };
    Some((key, text))
}
