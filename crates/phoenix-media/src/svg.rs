//! Pure-Rust vector SVG/SVGZ rasterization (`resvg` + `usvg` + `tiny-skia`) for ingest probing,
//! thumbnail generation, dominant OKLab palette extraction, pHash clustering, and desktop previews.

use std::io::Read as _;
use std::path::Path;

use image::{DynamicImage, RgbaImage};

/// Maximum raw SVG/SVGZ file size accepted by the vector decoder (32 MiB).
pub const MAX_SVG_BYTES: usize = 32 * 1024 * 1024;
/// Maximum uncompressed SVG XML payload accepted after `.svgz` gzip decompression (32 MiB).
pub const MAX_SVG_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;
/// Maximum output pixel buffer accepted for a single SVG rasterization (64 MiB).
const MAX_SVG_RGBA_BYTES: u64 = 64 * 1024 * 1024;
/// Default maximum longest edge for vector rasterization.
pub const DEFAULT_SVG_MAX_EDGE: u32 = 2048;

/// Returns `true` when `path` carries a `.svg` or `.svgz` extension.
pub fn is_svg_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg") || ext.eq_ignore_ascii_case("svgz"))
}

/// Sniffs whether `bytes` looks like an SVG XML document (tolerating UTF-8 BOM, XML declarations,
/// DOCTYPE headers, and comments in the leading 8 KiB) or a gzipped `.svgz` stream (`1f 8b`).
pub fn looks_like_svg_bytes(bytes: &[u8]) -> bool {
    if bytes.len() < 4 || bytes.len() > MAX_SVG_BYTES {
        return false;
    }
    if bytes.starts_with(&[0x1F, 0x8B]) {
        return true;
    }
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let prefix = &body[..body.len().min(8192)];
    let trimmed = trim_ascii_start(prefix);
    if !(trimmed.starts_with(b"<") || trimmed.starts_with(b"<?") || trimmed.starts_with(b"<!")) {
        return false;
    }
    contains_svg_open_tag(trimmed)
}

fn trim_ascii_start(mut s: &[u8]) -> &[u8] {
    while let Some((&b, rest)) = s.split_first() {
        if b.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    s
}

fn contains_svg_open_tag(haystack: &[u8]) -> bool {
    if haystack.len() < 4 {
        return false;
    }
    for i in 0..=haystack.len() - 4 {
        if haystack[i] == b'<'
            && haystack[i + 1..i + 4].eq_ignore_ascii_case(b"svg")
            && haystack
                .get(i + 4)
                .is_none_or(|b| b.is_ascii_whitespace() || matches!(*b, b'>' | b'/'))
        {
            return true;
        }
    }
    false
}

/// Rasterizes raw SVG/SVGZ `bytes` at natural document dimensions (capped to 2048 px longest edge).
pub fn decode_svg_bytes(bytes: &[u8]) -> Option<DynamicImage> {
    decode_svg_bytes_bounded(bytes, 0, DEFAULT_SVG_MAX_EDGE)
}

fn unpack_svg_xml_with_limit(
    bytes: &[u8],
    max_decompressed: usize,
) -> Option<std::borrow::Cow<'_, [u8]>> {
    if bytes.is_empty() || bytes.len() > MAX_SVG_BYTES {
        return None;
    }
    if bytes.starts_with(&[0x1F, 0x8B]) {
        let mut decoded = Vec::new();
        flate2::read::MultiGzDecoder::new(bytes)
            .take(max_decompressed as u64 + 1)
            .read_to_end(&mut decoded)
            .ok()?;
        if decoded.is_empty()
            || decoded.len() > max_decompressed
            || decoded.starts_with(&[0x1F, 0x8B])
            || !looks_like_svg_bytes(&decoded)
        {
            return None;
        }
        Some(std::borrow::Cow::Owned(decoded))
    } else if looks_like_svg_bytes(bytes) {
        Some(std::borrow::Cow::Borrowed(bytes))
    } else {
        None
    }
}

fn sandboxed_usvg_options() -> (resvg::usvg::Options, resvg::usvg::Resolvers<'static>) {
    let opts = resvg::usvg::Options::default();
    let mut resolvers = resvg::usvg::Resolvers::default();
    // Never touch the host filesystem or network when resolving external `<image href="...">`
    // paths (`file://`, `http://`, `https://`, absolute paths, or relative paths).
    resolvers.image_href.resolve_string = Box::new(|_, _, _| None);
    // Guard inline `data:` image payloads against nested `.svgz` gzip bombs and oversized buffers.
    let default_data = resvg::usvg::ImageHrefResolver::default_data_resolver();
    resolvers.image_href.resolve_data = Box::new(move |mime, data, opts, resolvers| {
        if data.len() > MAX_SVG_DECOMPRESSED_BYTES || data.starts_with(&[0x1F, 0x8B]) {
            return None;
        }
        default_data(mime, data, opts, resolvers)
    });
    (opts, resolvers)
}

/// Rasterizes raw SVG/SVGZ `bytes` into an unpremultiplied `DynamicImage::ImageRgba8`, upscaling
/// tiny vector icons when `min_edge > 0` and downscaling oversized artboards to `max_edge`.
pub fn decode_svg_bytes_bounded(
    bytes: &[u8],
    min_edge: u32,
    max_edge: u32,
) -> Option<DynamicImage> {
    let xml = unpack_svg_xml_with_limit(bytes, MAX_SVG_DECOMPRESSED_BYTES)?;
    let (opts, resolvers) = sandboxed_usvg_options();
    let tree = resvg::usvg::Tree::from_data(&xml, &opts, &resolvers).ok()?;
    let size = tree.size();
    let (src_w, src_h) = (size.width(), size.height());
    if !src_w.is_finite() || !src_h.is_finite() || src_w <= 0.0 || src_h <= 0.0 {
        return None;
    }

    let cap = if max_edge == 0 {
        DEFAULT_SVG_MAX_EDGE
    } else {
        max_edge
    };
    let longest = src_w.max(src_h);
    let mut scale = 1.0_f32;
    if min_edge > 0 && longest < min_edge as f32 {
        scale = min_edge as f32 / longest;
    }
    if longest * scale > cap as f32 {
        scale = cap as f32 / longest;
    }

    let dst_w = ((src_w * scale).round() as u32).clamp(1, cap);
    let dst_h = ((src_h * scale).round() as u32).clamp(1, cap);
    if u64::from(dst_w) * u64::from(dst_h) * 4 > MAX_SVG_RGBA_BYTES {
        return None;
    }

    let mut pixmap = resvg::tiny_skia::Pixmap::new(dst_w, dst_h)?;
    let transform =
        resvg::tiny_skia::Transform::from_scale(dst_w as f32 / src_w, dst_h as f32 / src_h);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    let mut rgba = pixmap.take();
    demultiply_alpha_in_place(&mut rgba);
    RgbaImage::from_raw(dst_w, dst_h, rgba).map(DynamicImage::ImageRgba8)
}

/// Reads and rasterizes an SVG/SVGZ file from disk under bounded memory.
pub fn decode_svg_file(path: &Path, min_edge: u32, max_edge: u32) -> Option<DynamicImage> {
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_SVG_BYTES as u64 {
        return None;
    }
    if !is_svg_path(path) {
        let mut head = [0u8; 8192];
        let mut probe = std::fs::File::open(path).ok()?;
        let n = probe.read(&mut head).ok()?;
        // Avoid treating arbitrary `.gz` files as SVGZ unless the filename says `.svgz`.
        if head[..n].starts_with(&[0x1F, 0x8B]) || !looks_like_svg_bytes(&head[..n]) {
            return None;
        }
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_SVG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_SVG_BYTES {
        return None;
    }
    decode_svg_bytes_bounded(&bytes, min_edge, max_edge)
}

/// Converts `tiny-skia` premultiplied RGBA8 pixels to straight (unpremultiplied) RGBA8 in place.
fn demultiply_alpha_in_place(rgba: &mut [u8]) {
    for px in rgba.as_chunks_mut::<4>().0 {
        let a = px[3];
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            let a16 = u16::from(a);
            let half = a16 / 2;
            px[0] = ((u16::from(px[0]) * 255 + half) / a16).min(255) as u8;
            px[1] = ((u16::from(px[1]) * 255 + half) / a16).min(255) as u8;
            px[2] = ((u16::from(px[2]) * 255 + half) / a16).min(255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_svg() -> Vec<u8> {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <svg xmlns=\"{}://www.w3.org/2000/svg\" width=\"64\" height=\"32\" viewBox=\"0 0 64 32\">\
               <rect x=\"0\" y=\"0\" width=\"32\" height=\"32\" fill=\"rgb(225,29,72)\"/>\
               <circle cx=\"48\" cy=\"16\" r=\"12\" fill=\"rgb(37,99,235)\" fill-opacity=\"0.5\"/>\
             </svg>",
            "http"
        )
        .into_bytes()
    }

    #[test]
    fn sniffs_and_rasterizes_svg_with_alpha_and_colors() {
        let svg = sample_svg();
        assert!(looks_like_svg_bytes(&svg));
        assert!(!looks_like_svg_bytes(b"<html><body>not svg</body></html>"));

        let img = decode_svg_bytes(&svg).expect("decode sample svg");
        assert_eq!((img.width(), img.height()), (64, 32));
        let rgba = img.to_rgba8();
        let left = rgba.get_pixel(8, 16).0;
        assert_eq!(left, [225, 29, 72, 255]);

        let right = rgba.get_pixel(48, 16).0;
        assert!((126..=129).contains(&right[3]), "alpha={}", right[3]);
        assert!((35..=39).contains(&right[0]), "r={}", right[0]);
        assert!((97..=101).contains(&right[1]), "g={}", right[1]);
        assert!((233..=237).contains(&right[2]), "b={}", right[2]);
    }

    #[test]
    fn upscales_small_icons_when_min_edge_is_requested() {
        let tiny = format!(
            "<svg xmlns=\"{}://www.w3.org/2000/svg\" viewBox=\"0 0 16 16\">\
               <rect width=\"16\" height=\"16\" fill=\"rgb(16,185,129)\"/>\
             </svg>",
            "http"
        )
        .into_bytes();
        let hi = decode_svg_bytes_bounded(&tiny, 512, 2048).expect("upscale tiny icon");
        assert_eq!((hi.width(), hi.height()), (512, 512));
    }

    #[test]
    fn decompresses_valid_svgz_and_rejects_oversized_gzip_bombs() {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write as _;

        let svg = sample_svg();
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&svg).expect("gzip write");
        let svgz = enc.finish().expect("gzip finish");

        let img = decode_svg_bytes(&svgz).expect("decode valid svgz");
        assert_eq!((img.width(), img.height()), (64, 32));

        // A compressed stream that expands past the uncompressed limit is rejected cleanly.
        assert!(unpack_svg_xml_with_limit(&svgz, 16).is_none());

        let mut bomb_enc = GzEncoder::new(Vec::new(), Compression::best());
        bomb_enc.write_all(b"<svg>").expect("prefix");
        bomb_enc.write_all(&vec![b' '; 64 * 1024]).expect("padding");
        bomb_enc.write_all(b"</svg>").expect("suffix");
        let bomb = bomb_enc.finish().expect("bomb finish");
        assert!(unpack_svg_xml_with_limit(&bomb, 4096).is_none());
    }

    #[test]
    fn decompresses_multi_member_svgz_and_enforces_total_limit() {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write as _;

        let svg = sample_svg();
        let split = svg.len() / 2;

        let mut member1 = GzEncoder::new(Vec::new(), Compression::default());
        member1.write_all(&svg[..split]).expect("member 1");
        let mut multi_svgz = member1.finish().expect("finish member 1");

        let mut member2 = GzEncoder::new(Vec::new(), Compression::default());
        member2.write_all(&svg[split..]).expect("member 2");
        multi_svgz.extend_from_slice(&member2.finish().expect("finish member 2"));

        let img = decode_svg_bytes(&multi_svgz).expect("decode multi-member svgz");
        assert_eq!((img.width(), img.height()), (64, 32));
        assert_eq!(img.to_rgba8().get_pixel(8, 16).0, [225, 29, 72, 255]);

        // Combined decompressed length across members is still strictly bounded.
        assert!(unpack_svg_xml_with_limit(&multi_svgz, split + 4).is_none());
    }

    #[test]
    fn blocks_local_filesystem_image_href_reads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let secret_path = dir.path().join("secret.svg");
        let xmlns = concat!("http", ":", "//", "www.w3.org/2000/svg");
        let secret_svg = format!(
            "<svg xmlns=\"{xmlns}\" width=\"32\" height=\"32\">
               <rect width=\"32\" height=\"32\" fill=\"rgb(255,0,0)\"/>
             </svg>"
        );
        std::fs::write(&secret_path, secret_svg).expect("write secret svg");

        let href = secret_path.to_string_lossy().replace('\\', "/");
        let outer = format!(
            "<svg xmlns=\"{xmlns}\" width=\"32\" height=\"32\">
               <rect width=\"32\" height=\"32\" fill=\"rgb(0,255,0)\"/>
               <image href=\"{href}\" x=\"0\" y=\"0\" width=\"32\" height=\"32\"/>
             </svg>"
        );
        let img = decode_svg_bytes(outer.as_bytes()).expect("decode outer svg");
        let px = img.to_rgba8().get_pixel(16, 16).0;
        // Local `secret.svg` red fill must NOT be read or composited over the green background.
        assert_eq!(px, [0, 255, 0, 255]);
    }

    #[test]
    fn blocks_file_http_https_and_relative_image_hrefs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let secret_path = dir.path().join("secret.svg");
        let xmlns = concat!("http", ":", "//", "www.w3.org/2000/svg");
        let xlink = concat!("http", ":", "//", "www.w3.org/1999/xlink");
        let secret_svg = format!(
            "<svg xmlns=\"{xmlns}\" width=\"32\" height=\"32\">\
               <rect width=\"32\" height=\"32\" fill=\"rgb(255,0,0)\"/>\
             </svg>"
        );
        std::fs::write(&secret_path, &secret_svg).expect("write secret svg");

        let file_uri = format!(
            "file:///{}",
            secret_path
                .to_string_lossy()
                .replace('\\', "/")
                .trim_start_matches('/')
        );
        let http_uri = concat!("http", "://127.0.0.1:9/ssrf.svg");
        let https_uri = concat!("https", "://127.0.0.1:9/ssrf.svg");

        for href in [file_uri.as_str(), "secret.svg", http_uri, https_uri] {
            let outer = format!(
                "<svg xmlns=\"{xmlns}\" xmlns:xlink=\"{xlink}\" width=\"32\" height=\"32\">\
                   <rect width=\"32\" height=\"32\" fill=\"rgb(0,255,0)\"/>\
                   <image href=\"{href}\" x=\"0\" y=\"0\" width=\"32\" height=\"32\"/>\
                   <image xlink:href=\"{href}\" x=\"0\" y=\"0\" width=\"32\" height=\"32\"/>\
                 </svg>"
            );
            let img = decode_svg_bytes(outer.as_bytes()).expect("decode outer svg");
            let px = img.to_rgba8().get_pixel(16, 16).0;
            assert_eq!(px, [0, 255, 0, 255], "href `{href}` must be blocked");
        }
    }

    #[test]
    fn guards_inline_data_uri_nested_svg_and_blocks_gzipped_data_payloads() {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let secret_path = dir.path().join("secret.svg");
        let xmlns = concat!("http", ":", "//", "www.w3.org/2000/svg");
        let secret_svg = format!(
            "<svg xmlns=\"{xmlns}\" width=\"32\" height=\"32\">\
               <rect width=\"32\" height=\"32\" fill=\"rgb(255,0,0)\"/>\
             </svg>"
        );
        std::fs::write(&secret_path, &secret_svg).expect("write secret svg");

        // 1. Gzipped `data:` payload (nested `.svgz`) must be rejected by `resolve_data`.
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(secret_svg.as_bytes()).expect("gzip write");
        let gz_bytes = enc.finish().expect("gzip finish");
        let gz_b64 = encode_base64(&gz_bytes);
        let gz_outer = format!(
            "<svg xmlns=\"{xmlns}\" width=\"32\" height=\"32\">\
               <rect width=\"32\" height=\"32\" fill=\"rgb(0,255,0)\"/>\
               <image href=\"data:image/svg+xml;base64,{gz_b64}\" x=\"0\" y=\"0\" width=\"32\" height=\"32\"/>\
             </svg>"
        );
        let img = decode_svg_bytes(gz_outer.as_bytes()).expect("decode gz outer svg");
        assert_eq!(img.to_rgba8().get_pixel(16, 16).0, [0, 255, 0, 255]);

        // 2. Non-gzipped nested `data:image/svg+xml` cannot escape the sandbox to read local files,
        //    while its own inline vector content still renders safely.
        let secret_href = secret_path.to_string_lossy().replace('\\', "/");
        let nested_svg = format!(
            "<svg xmlns=\"{xmlns}\" width=\"32\" height=\"32\">\
               <rect width=\"32\" height=\"32\" fill=\"rgb(0,0,255)\"/>\
               <image href=\"{secret_href}\" x=\"0\" y=\"0\" width=\"32\" height=\"32\"/>\
             </svg>"
        );
        let nested_b64 = encode_base64(nested_svg.as_bytes());
        let nested_outer = format!(
            "<svg xmlns=\"{xmlns}\" width=\"32\" height=\"32\">\
               <rect width=\"32\" height=\"32\" fill=\"rgb(0,255,0)\"/>\
               <image href=\"data:image/svg+xml;base64,{nested_b64}\" x=\"0\" y=\"0\" width=\"32\" height=\"32\"/>\
             </svg>"
        );
        let img = decode_svg_bytes(nested_outer.as_bytes()).expect("decode nested outer svg");
        // Blue from safe inline nested SVG, NOT red from `secret.svg` on disk.
        assert_eq!(img.to_rgba8().get_pixel(16, 16).0, [0, 0, 255, 255]);
    }

    fn encode_base64(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
            let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    }
}
