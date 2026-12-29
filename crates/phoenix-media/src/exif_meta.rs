//! Standard EXIF camera and GPS metadata extraction (Make, Model, LensModel, ISO,
//! Aperture/FNumber, Shutter speed/ExposureTime, FocalLength, DateTimeOriginal, GPS coordinates)
//! for JPEG, WebP, TIFF, PNG, and supported RAW files using `kamadak-exif`.

use std::fs::File;
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Maximum EXIF payload size read from a WebP or PNG container chunk (2 MiB).
const MAX_EXIF_CHUNK_BYTES: usize = 2 * 1024 * 1024;
/// Maximum container chunks scanned when searching WebP/PNG for an EXIF block.
const MAX_CONTAINER_CHUNKS: usize = 4096;
/// Maximum file size read into memory for TIFF / non-streaming container EXIF parsing (64 MiB).
const MAX_EXIF_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Standard camera EXIF metadata extracted from an image file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CameraExif {
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens_model: Option<String>,
    pub iso: Option<u32>,
    /// Aperture f-number (e.g. `2.8` for f/2.8).
    pub aperture: Option<f64>,
    /// Shutter speed in seconds (e.g. `0.004` for 1/250 s).
    pub exposure_secs: Option<f64>,
    /// Formatted shutter speed string (e.g. `"1/250 s"`, `"2 s"`, `"0.5 s"`).
    pub exposure_label: Option<String>,
    /// Focal length in millimetres (e.g. `50.0`).
    pub focal_length_mm: Option<f64>,
    /// 35mm-equivalent focal length if present in EXIF.
    pub focal_length_35mm: Option<u32>,
    /// Capture timestamp (`DateTimeOriginal`), normalized to `YYYY-MM-DD HH:MM:SS`.
    pub taken_at: Option<String>,
    /// WGS-84 latitude in decimal degrees (`-90.0..=90.0`; positive = North, negative = South).
    pub gps_latitude: Option<f64>,
    /// WGS-84 longitude in decimal degrees (`-180.0..=180.0`; positive = East, negative = West).
    pub gps_longitude: Option<f64>,
    /// Optional altitude in metres relative to sea level (negative = below sea level).
    pub gps_altitude_m: Option<f64>,
}

impl CameraExif {
    /// Returns `true` when no camera or GPS EXIF fields were found.
    pub fn is_empty(&self) -> bool {
        self.make.is_none()
            && self.model.is_none()
            && self.lens_model.is_none()
            && self.iso.is_none()
            && self.aperture.is_none()
            && self.exposure_secs.is_none()
            && self.focal_length_mm.is_none()
            && self.focal_length_35mm.is_none()
            && self.taken_at.is_none()
            && self.gps_coords().is_none()
    }

    /// Validated WGS-84 `(latitude, longitude)` pair, if both are present, finite, in bounds,
    /// and not the `(0.0, 0.0)` no-fix sentinel.
    pub fn gps_coords(&self) -> Option<(f64, f64)> {
        let lat = self.gps_latitude?;
        let lon = self.gps_longitude?;
        (lat.is_finite()
            && lon.is_finite()
            && (-90.0..=90.0).contains(&lat)
            && (-180.0..=180.0).contains(&lon)
            && !(lat == 0.0 && lon == 0.0))
            .then_some((lat, lon))
    }

    /// Human-readable formatted coordinates (e.g. `"35.6762° N, 139.6503° E"` or
    /// `"35.6762° N, 139.6503° E · 43 m"` when altitude is available).
    pub fn gps_label(&self) -> Option<String> {
        let (lat, lon) = self.gps_coords()?;
        let lat_hem = if lat < 0.0 { 'S' } else { 'N' };
        let lon_hem = if lon < 0.0 { 'W' } else { 'E' };
        let base = format!("{:.4}° {lat_hem}, {:.4}° {lon_hem}", lat.abs(), lon.abs());
        if let Some(alt) = self.gps_altitude_m.filter(|a| a.is_finite()) {
            let rounded = normalize_zero(alt.round());
            Some(format!("{base} · {rounded:.0} m"))
        } else {
            Some(base)
        }
    }

    /// Plain decimal coordinates string suitable for clipboard copy (`"35.676200, 139.650300"`).
    pub fn gps_copy_text(&self) -> Option<String> {
        let (lat, lon) = self.gps_coords()?;
        Some(format!("{lat:.6}, {lon:.6}"))
    }

    /// External map URL for opening these coordinates in the user's browser/system maps app.
    pub fn gps_maps_url(&self) -> Option<String> {
        let (lat, lon) = self.gps_coords()?;
        Some(format!(
            "https://www.openstreetmap.org/?mlat={lat:.6}&mlon={lon:.6}#map=15/{lat:.6}/{lon:.6}"
        ))
    }

    /// Clean combined camera name (`"Canon EOS R5"` instead of `"Canon Canon EOS R5"`).
    pub fn camera_label(&self) -> Option<String> {
        match (self.make.as_deref(), self.model.as_deref()) {
            (Some(make), Some(model)) => {
                if model
                    .to_ascii_lowercase()
                    .starts_with(&make.to_ascii_lowercase())
                {
                    Some(model.to_string())
                } else {
                    Some(format!("{make} {model}"))
                }
            }
            (None, Some(model)) => Some(model.to_string()),
            (Some(make), None) => Some(make.to_string()),
            (None, None) => None,
        }
    }

    /// Formatted aperture label (e.g. `"f/2.8"`, `"f/8"`).
    pub fn aperture_label(&self) -> Option<String> {
        let f = self.aperture?;
        if !f.is_finite() || f <= 0.0 {
            return None;
        }
        if (f - f.round()).abs() < 0.05 {
            Some(format!("f/{:.0}", f.round()))
        } else {
            Some(format!("f/{f:.1}"))
        }
    }

    /// Formatted focal length label (e.g. `"50 mm"` or `"28 mm (42 mm eq.)"`).
    pub fn focal_length_label(&self) -> Option<String> {
        let fl = self.focal_length_mm?;
        if !fl.is_finite() || fl <= 0.0 {
            return None;
        }
        let base = if (fl - fl.round()).abs() < 0.05 {
            format!("{:.0} mm", fl.round())
        } else {
            format!("{fl:.1} mm")
        };
        if let Some(eq) = self.focal_length_35mm
            && eq > 0
            && (f64::from(eq) - fl).abs() >= 1.5
        {
            Some(format!("{base} ({eq} mm eq.)"))
        } else {
            Some(base)
        }
    }

    /// Formatted shutter speed label (e.g. `"1/250 s"`, `"2 s"`).
    pub fn exposure_display(&self) -> Option<String> {
        if let Some(label) = &self.exposure_label {
            return Some(label.clone());
        }
        self.exposure_secs.and_then(format_exposure_secs)
    }

    /// Ordered `(label, value)` rows for the Inspector Camera / EXIF card.
    pub fn display_rows(&self) -> Vec<(String, String)> {
        let mut rows = Vec::new();
        if let Some(cam) = self.camera_label() {
            rows.push(("Camera".into(), cam));
        }
        if let Some(lens) = &self.lens_model {
            rows.push(("Lens".into(), lens.clone()));
        }
        if let Some(fl) = self.focal_length_label() {
            rows.push(("Focal".into(), fl));
        }
        if let Some(ap) = self.aperture_label() {
            rows.push(("Aperture".into(), ap));
        }
        if let Some(shutter) = self.exposure_display() {
            rows.push(("Shutter".into(), shutter));
        }
        if let Some(iso) = self.iso {
            rows.push(("ISO".into(), iso.to_string()));
        }
        if let Some(taken) = &self.taken_at {
            rows.push(("Taken".into(), taken.clone()));
        }
        rows
    }
}

/// Whether `path` can be opened and read right now. [`read_camera_exif`] answers `None` both for a
/// read error and for "no EXIF"; callers that store the answer check this first.
pub fn is_readable(path: &Path) -> bool {
    File::open(path)
        .and_then(|mut file| file.read(&mut [0u8; 16]))
        .is_ok()
}

/// Reads standard EXIF camera metadata from an image file on disk (JPEG, WebP, TIFF, PNG).
/// Returns `None` if the file cannot be read or contains no camera EXIF fields.
pub fn read_camera_exif(path: &Path) -> Option<CameraExif> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let file_len = meta.len();
    let mut reader = BufReader::new(file);
    read_camera_exif_reader(&mut reader, Some(file_len))
}

/// Reads standard EXIF camera metadata from an in-memory image buffer (JPEG, WebP, TIFF, PNG).
pub fn read_camera_exif_bytes(bytes: &[u8]) -> Option<CameraExif> {
    let mut cursor = Cursor::new(bytes);
    read_camera_exif_reader(&mut cursor, Some(bytes.len() as u64))
}

fn read_camera_exif_reader<R: BufRead + Seek>(
    r: &mut R,
    file_len: Option<u64>,
) -> Option<CameraExif> {
    let mut header = [0u8; 24];
    let n = r.read(&mut header).ok()?;
    if n < 4 {
        return None;
    }
    r.seek(SeekFrom::Start(0)).ok()?;

    let is_png = n >= 8 && &header[..8] == b"\x89PNG\r\n\x1a\n";
    let is_webp = n >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP";
    let is_jpeg = header[0] == 0xFF && header[1] == 0xD8 && header[2] == 0xFF;
    let is_raf = n >= 16 && &header[..16] == b"FUJIFILMCCD-RAW ";
    let is_cr3 = n >= 12
        && crate::raw::sniff_unambiguous_raw_kind(&header[..n])
            == Some(crate::raw::RawKind::CanonCr3);

    // For PNG, WebP, RAF, and CR3, seek directly to the EXIF/preview segment so multi-hundred-MB
    // sensor or pixel payloads are never read into memory just to inspect EXIF metadata.
    if is_cr3 {
        let len = file_len?;
        return read_cr3_exif_fallback(r, len);
    }
    let parsed = if is_png {
        read_png_exif_fallback(r)
    } else if is_webp {
        read_webp_exif_fallback(r)
    } else if is_raf {
        let len = file_len?;
        read_raf_exif_fallback(r, len)
    } else if is_jpeg {
        exif::Reader::new().read_from_container(r).ok()
    } else {
        // TIFF and other container formats: cap file size before letting `kamadak-exif`
        // buffer the stream into memory.
        if file_len.is_some_and(|len| len > MAX_EXIF_FILE_BYTES) {
            return None;
        }
        exif::Reader::new().read_from_container(r).ok()
    }?;

    let meta = extract_camera_exif(&parsed);
    (!meta.is_empty()).then_some(meta)
}

fn read_raf_exif_fallback<R: Read + Seek>(r: &mut R, file_len: u64) -> Option<exif::Exif> {
    let (jpeg_off, jpeg_len) = crate::raw::extract_raf_jpeg_range(r, file_len)?;
    let read_len = jpeg_len.min(MAX_EXIF_CHUNK_BYTES as u64) as usize;
    r.seek(SeekFrom::Start(jpeg_off)).ok()?;
    let mut buf = vec![0u8; read_len];
    r.read_exact(&mut buf).ok()?;
    exif::Reader::new()
        .read_from_container(&mut Cursor::new(&buf))
        .ok()
}

fn read_cr3_exif_fallback<R: Read + Seek>(r: &mut R, file_len: u64) -> Option<CameraExif> {
    let blocks = crate::raw::extract_cr3_exif_blocks(r, file_len)?;
    let mut merged = CameraExif::default();
    if let Some(cmt1) = blocks.cmt1
        && let Ok(parsed) = exif::Reader::new().read_raw(cmt1)
    {
        merge_camera_exif(&mut merged, extract_camera_exif(&parsed));
    }
    if let Some(cmt2) = blocks.cmt2
        && let Ok(parsed) = exif::Reader::new().read_raw(cmt2)
    {
        // Real Canon CR3 CMT2 boxes store ExifIFD entries directly inside IFD0 (tagged with
        // Context::Tiff by kamadak-exif rather than Context::Exif via an ExifIFDPointer).
        merge_camera_exif(&mut merged, extract_camera_exif_inner(&parsed, true, false));
    }
    if let Some(cmt4) = blocks.cmt4
        && let Ok(parsed) = exif::Reader::new().read_raw(cmt4)
    {
        // Real Canon CR3 CMT4 boxes store GPS IFD entries directly inside IFD0 (tagged with
        // Context::Tiff by kamadak-exif rather than Context::Gps via a GPSInfoIFDPointer).
        merge_camera_exif(&mut merged, extract_camera_exif_inner(&parsed, false, true));
    }
    (!merged.is_empty()).then_some(merged)
}

fn merge_camera_exif(dst: &mut CameraExif, src: CameraExif) {
    let src_gps = src.gps_coords();
    let src_alt = src.gps_altitude_m;
    if dst.make.is_none() {
        dst.make = src.make;
    }
    if dst.model.is_none() {
        dst.model = src.model;
    }
    if dst.lens_model.is_none() {
        dst.lens_model = src.lens_model;
    }
    if dst.iso.is_none() {
        dst.iso = src.iso;
    }
    if dst.aperture.is_none() {
        dst.aperture = src.aperture;
    }
    if dst.exposure_secs.is_none() {
        dst.exposure_secs = src.exposure_secs;
    }
    if dst.exposure_label.is_none() {
        dst.exposure_label = src.exposure_label;
    }
    if dst.focal_length_mm.is_none() {
        dst.focal_length_mm = src.focal_length_mm;
    }
    if dst.focal_length_35mm.is_none() {
        dst.focal_length_35mm = src.focal_length_35mm;
    }
    if dst.taken_at.is_none() {
        dst.taken_at = src.taken_at;
    }
    if dst.gps_coords().is_none()
        && let Some((lat, lon)) = src_gps
    {
        dst.gps_latitude = Some(lat);
        dst.gps_longitude = Some(lon);
        dst.gps_altitude_m = src_alt;
    }
}

fn read_webp_exif_fallback<R: Read + Seek>(r: &mut R) -> Option<exif::Exif> {
    r.seek(SeekFrom::Start(12)).ok()?;
    for _ in 0..MAX_CONTAINER_CHUNKS {
        let mut hdr = [0u8; 8];
        if r.read_exact(&mut hdr).is_err() {
            break;
        }
        let size = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        if &hdr[..4] == b"EXIF" {
            if (size as usize) > MAX_EXIF_CHUNK_BYTES {
                return None;
            }
            let mut buf = vec![0u8; size as usize];
            r.read_exact(&mut buf).ok()?;
            if buf.starts_with(b"Exif\0\0") {
                buf.drain(..6);
            }
            return exif::Reader::new().read_raw(buf).ok();
        }
        let padded = i64::from(size) + i64::from(size % 2);
        if r.seek(SeekFrom::Current(padded)).is_err() {
            break;
        }
    }
    None
}

fn read_png_exif_fallback<R: Read + Seek>(r: &mut R) -> Option<exif::Exif> {
    r.seek(SeekFrom::Start(8)).ok()?;
    for _ in 0..MAX_CONTAINER_CHUNKS {
        let mut hdr = [0u8; 8];
        if r.read_exact(&mut hdr).is_err() {
            break;
        }
        let len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let kind = &hdr[4..8];
        if kind == b"IEND" {
            break;
        }
        if kind == b"eXIf" {
            if (len as usize) > MAX_EXIF_CHUNK_BYTES {
                return None;
            }
            let mut buf = vec![0u8; len as usize];
            r.read_exact(&mut buf).ok()?;
            if buf.starts_with(b"Exif\0\0") {
                buf.drain(..6);
            }
            return exif::Reader::new().read_raw(buf).ok();
        }
        if r.seek(SeekFrom::Current(i64::from(len) + 4)).is_err() {
            break;
        }
    }
    None
}

fn extract_camera_exif(exif: &exif::Exif) -> CameraExif {
    extract_camera_exif_inner(exif, false, false)
}

fn extract_camera_exif_inner(
    exif: &exif::Exif,
    allow_ifd0_exif_tags: bool,
    allow_ifd0_gps_tags: bool,
) -> CameraExif {
    use exif::{Context, In, Tag};

    let ascii = |tag: Tag| -> Option<String> {
        exif_ascii(exif, tag, In::PRIMARY).or_else(|| {
            allow_ifd0_exif_tags
                .then(|| exif_ascii(exif, Tag(Context::Tiff, tag.number()), In::PRIMARY))
                .flatten()
        })
    };
    let uint = |tag: Tag| -> Option<u32> {
        exif_uint(exif, tag, In::PRIMARY).or_else(|| {
            allow_ifd0_exif_tags
                .then(|| exif_uint(exif, Tag(Context::Tiff, tag.number()), In::PRIMARY))
                .flatten()
        })
    };
    let rational = |tag: Tag| -> Option<(u32, u32)> {
        exif_rational(exif, tag, In::PRIMARY).or_else(|| {
            allow_ifd0_exif_tags
                .then(|| exif_rational(exif, Tag(Context::Tiff, tag.number()), In::PRIMARY))
                .flatten()
        })
    };

    let make = exif_ascii(exif, Tag::Make, In::PRIMARY);
    let model = exif_ascii(exif, Tag::Model, In::PRIMARY);
    let lens_model = ascii(Tag::LensModel);
    let iso = uint(Tag::PhotographicSensitivity)
        .or_else(|| uint(Tag::ISOSpeed))
        .filter(|&v| v > 0);
    let aperture = rational(Tag::FNumber)
        .and_then(|(num, den)| (num > 0 && den > 0).then(|| f64::from(num) / f64::from(den)));
    let (exposure_secs, exposure_label) = match rational(Tag::ExposureTime) {
        Some((num, den)) if num > 0 && den > 0 => {
            let secs = f64::from(num) / f64::from(den);
            let label = format_exposure_rational(num, den);
            (Some(secs), label)
        }
        _ => (None, None),
    };
    let focal_length_mm = rational(Tag::FocalLength)
        .and_then(|(num, den)| (num > 0 && den > 0).then(|| f64::from(num) / f64::from(den)));
    let focal_length_35mm = uint(Tag::FocalLengthIn35mmFilm).filter(|&v| v > 0);
    let taken_at = ascii(Tag::DateTimeOriginal).map(|s| normalize_exif_datetime(&s));
    let (gps_latitude, gps_longitude, gps_altitude_m) = extract_gps(exif, allow_ifd0_gps_tags);

    CameraExif {
        make,
        model,
        lens_model,
        iso,
        aperture,
        exposure_secs,
        exposure_label,
        focal_length_mm,
        focal_length_35mm,
        taken_at,
        gps_latitude,
        gps_longitude,
        gps_altitude_m,
    }
}

fn extract_gps(
    exif: &exif::Exif,
    allow_ifd0_gps_tags: bool,
) -> (Option<f64>, Option<f64>, Option<f64>) {
    use exif::{Context, In, Tag};

    let gps_field = |tag: Tag| -> Option<&exif::Field> {
        exif.get_field(tag, In::PRIMARY).or_else(|| {
            allow_ifd0_gps_tags
                .then(|| exif.get_field(Tag(Context::Tiff, tag.number()), In::PRIMARY))
                .flatten()
        })
    };

    let gps_ref = |tag: Tag| -> Option<String> {
        let field = gps_field(tag)?;
        let raw = match &field.value {
            exif::Value::Ascii(values) => {
                let first = values.first()?;
                String::from_utf8_lossy(first).into_owned()
            }
            _ => return None,
        };
        let cleaned = raw
            .trim_matches(|c: char| c == '\0' || c.is_whitespace())
            .to_ascii_uppercase();
        (!cleaned.is_empty()).then_some(cleaned)
    };

    let gps_dms = |tag: Tag| -> Option<f64> {
        let field = gps_field(tag)?;
        let vals = match &field.value {
            exif::Value::Rational(vals) if vals.len() == 3 => vals,
            _ => return None,
        };
        // Reject zero denominators in degrees or minutes, or non-zero/0 in seconds.
        // Some cameras write 0/0 for unused seconds alongside fractional minutes: treat as 0.0.
        if vals[0].denom == 0 || vals[1].denom == 0 {
            return None;
        }
        let deg = f64::from(vals[0].num) / f64::from(vals[0].denom);
        let min = f64::from(vals[1].num) / f64::from(vals[1].denom);
        let sec = if vals[2].denom == 0 {
            if vals[2].num == 0 {
                0.0
            } else {
                return None;
            }
        } else {
            f64::from(vals[2].num) / f64::from(vals[2].denom)
        };
        if !deg.is_finite() || !min.is_finite() || !sec.is_finite() {
            return None;
        }
        if deg < 0.0 || min < 0.0 || sec < 0.0 {
            return None;
        }
        let dd = deg + (min / 60.0) + (sec / 3600.0);
        dd.is_finite().then_some(dd)
    };

    let lat_sign = match gps_ref(Tag::GPSLatitudeRef).as_deref() {
        Some("N") => 1.0,
        Some("S") => -1.0,
        _ => return (None, None, None),
    };
    let lon_sign = match gps_ref(Tag::GPSLongitudeRef).as_deref() {
        Some("E") => 1.0,
        Some("W") => -1.0,
        _ => return (None, None, None),
    };

    let Some(lat_abs) = gps_dms(Tag::GPSLatitude) else {
        return (None, None, None);
    };
    let Some(lon_abs) = gps_dms(Tag::GPSLongitude) else {
        return (None, None, None);
    };

    let lat = normalize_zero(lat_abs * lat_sign);
    let lon = normalize_zero(lon_abs * lon_sign);
    if !(-90.0..=90.0).contains(&lat)
        || !(-180.0..=180.0).contains(&lon)
        || (lat == 0.0 && lon == 0.0)
    {
        return (None, None, None);
    }

    let alt = gps_field(Tag::GPSAltitude).and_then(|field| {
        let (num, den) = match &field.value {
            exif::Value::Rational(vals) => vals.first().map(|r| (r.num, r.denom))?,
            _ => return None,
        };
        if den == 0 {
            return None;
        }
        let sign = match gps_field(Tag::GPSAltitudeRef).and_then(|f| f.value.get_uint(0)) {
            None | Some(0) => 1.0,
            Some(1) => -1.0,
            Some(_) => return None,
        };
        let meters = normalize_zero((f64::from(num) / f64::from(den)) * sign);
        meters.is_finite().then_some(meters)
    });

    (Some(lat), Some(lon), alt)
}

fn normalize_zero(v: f64) -> f64 {
    if v == 0.0 { 0.0 } else { v }
}

fn exif_ascii(exif: &exif::Exif, tag: exif::Tag, ifd: exif::In) -> Option<String> {
    let field = exif.get_field(tag, ifd)?;
    let raw = match &field.value {
        exif::Value::Ascii(values) => {
            let first = values.first()?;
            String::from_utf8_lossy(first).into_owned()
        }
        _ => return None,
    };
    let cleaned = raw.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    // Reject AI prompt dumps accidentally stuffed into Make/Model by ComfyUI/A1111 workflows.
    if cleaned.is_empty() || cleaned.len() > 120 || cleaned.contains('\n') {
        return None;
    }
    Some(cleaned.to_string())
}

fn exif_uint(exif: &exif::Exif, tag: exif::Tag, ifd: exif::In) -> Option<u32> {
    let field = exif.get_field(tag, ifd)?;
    field.value.get_uint(0)
}

fn exif_rational(exif: &exif::Exif, tag: exif::Tag, ifd: exif::In) -> Option<(u32, u32)> {
    let field = exif.get_field(tag, ifd)?;
    match &field.value {
        exif::Value::Rational(vals) => vals.first().map(|r| (r.num, r.denom)),
        _ => None,
    }
}

fn format_exposure_rational(num: u32, den: u32) -> Option<String> {
    if num == 0 || den == 0 {
        return None;
    }
    if num < den {
        let inv = (f64::from(den) / f64::from(num)).round() as u64;
        if inv >= 2 {
            return Some(format!("1/{inv} s"));
        }
    }
    format_exposure_secs(f64::from(num) / f64::from(den))
}

/// Formats a shutter duration in seconds into a camera-style label (`"1/250 s"`, `"0.5 s"`, `"2 s"`).
pub fn format_exposure_secs(secs: f64) -> Option<String> {
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    if secs < 0.5 {
        let inv = (1.0 / secs).round() as u64;
        if inv >= 2 {
            return Some(format!("1/{inv} s"));
        }
    }
    if (secs - secs.round()).abs() < 0.05 {
        Some(format!("{:.0} s", secs.round()))
    } else {
        Some(format!("{secs:.1} s"))
    }
}

/// Converts `"2026:06:15 14:23:10"` -> `"2026-06-15 14:23:10"`.
fn normalize_exif_datetime(raw: &str) -> String {
    let mut chars: Vec<char> = raw.chars().collect();
    if chars.len() >= 10 && chars[4] == ':' && chars[7] == ':' {
        chars[4] = '-';
        chars[7] = '-';
    }
    chars.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ExtendedColorType, ImageEncoder};

    /// Builds a minimal little-endian TIFF EXIF block containing standard camera tags:
    /// Make, Model, LensModel, ISO, FNumber, ExposureTime, FocalLength, DateTimeOriginal.
    fn sample_camera_tiff_exif() -> Vec<u8> {
        let mut buf = Vec::new();
        // TIFF header: "II", 42, IFD0 offset = 8
        buf.extend_from_slice(b"II");
        buf.extend_from_slice(&42u16.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());

        // IFD0 at offset 8: 3 entries (Make, Model, ExifIFD pointer) -> 2 + 3*12 + 4 = 42 bytes (ends at 50)
        let ifd0_count: u16 = 3;
        let exif_ifd_off: u32 = 50;
        // ExifIFD at offset 50: 6 entries (ExposureTime, FNumber, ISO, DateTimeOriginal, FocalLength, LensModel)
        // -> 2 + 6*12 + 4 = 78 bytes (ends at 128)
        let exif_ifd_count: u16 = 6;
        let mut data_off: u32 = 128;
        let mut data_blob = Vec::new();

        let push_ascii = |blob: &mut Vec<u8>, off: &mut u32, s: &[u8]| -> (u32, u32) {
            let start = *off;
            let len = s.len() as u32;
            blob.extend_from_slice(s);
            *off += len;
            (len, start)
        };
        let push_rational = |blob: &mut Vec<u8>, off: &mut u32, num: u32, den: u32| -> u32 {
            let start = *off;
            blob.extend_from_slice(&num.to_le_bytes());
            blob.extend_from_slice(&den.to_le_bytes());
            *off += 8;
            start
        };

        let (make_len, make_off) = push_ascii(&mut data_blob, &mut data_off, b"SONY\0");
        let (model_len, model_off) = push_ascii(&mut data_blob, &mut data_off, b"ILCE-7M4\0");
        let exp_off = push_rational(&mut data_blob, &mut data_off, 1, 250);
        let fnum_off = push_rational(&mut data_blob, &mut data_off, 28, 10);
        let (dt_len, dt_off) = push_ascii(&mut data_blob, &mut data_off, b"2026:06:15 14:23:10\0");
        let fl_off = push_rational(&mut data_blob, &mut data_off, 50, 1);
        let (lens_len, lens_off) = push_ascii(&mut data_blob, &mut data_off, b"FE 50mm F1.4 GM\0");

        let entry = |tag: u16, ty: u16, count: u32, val: u32| -> [u8; 12] {
            let mut e = [0u8; 12];
            e[0..2].copy_from_slice(&tag.to_le_bytes());
            e[2..4].copy_from_slice(&ty.to_le_bytes());
            e[4..8].copy_from_slice(&count.to_le_bytes());
            e[8..12].copy_from_slice(&val.to_le_bytes());
            e
        };

        // Write IFD0 (tags sorted ascending: 0x010F, 0x0110, 0x8769)
        buf.extend_from_slice(&ifd0_count.to_le_bytes());
        buf.extend_from_slice(&entry(0x010F, 2, make_len, make_off)); // Make
        buf.extend_from_slice(&entry(0x0110, 2, model_len, model_off)); // Model
        buf.extend_from_slice(&entry(0x8769, 4, 1, exif_ifd_off)); // ExifIFD
        buf.extend_from_slice(&0u32.to_le_bytes()); // next IFD

        assert_eq!(buf.len(), exif_ifd_off as usize);
        // Write ExifIFD (tags sorted ascending: 0x829A, 0x829D, 0x8827, 0x9003, 0x920A, 0xA434)
        buf.extend_from_slice(&exif_ifd_count.to_le_bytes());
        buf.extend_from_slice(&entry(0x829A, 5, 1, exp_off)); // ExposureTime
        buf.extend_from_slice(&entry(0x829D, 5, 1, fnum_off)); // FNumber
        buf.extend_from_slice(&entry(0x8827, 3, 1, 800)); // PhotographicSensitivity (ISO 800)
        buf.extend_from_slice(&entry(0x9003, 2, dt_len, dt_off)); // DateTimeOriginal
        buf.extend_from_slice(&entry(0x920A, 5, 1, fl_off)); // FocalLength
        buf.extend_from_slice(&entry(0xA434, 2, lens_len, lens_off)); // LensModel
        buf.extend_from_slice(&0u32.to_le_bytes()); // next IFD

        assert_eq!(buf.len(), 128);
        buf.extend_from_slice(&data_blob);
        buf
    }

    fn jpeg_with_exif(tiff: &[u8]) -> Vec<u8> {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
            .write_image(&[100u8; 4 * 4 * 3], 4, 4, ExtendedColorType::Rgb8)
            .expect("encode jpeg");
        let mut app1 = Vec::new();
        app1.extend_from_slice(&[0xFF, 0xE1]);
        let seg_len = (2 + 6 + tiff.len()) as u16;
        app1.extend_from_slice(&seg_len.to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(tiff);
        let mut out = jpeg[..2].to_vec();
        out.extend_from_slice(&app1);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    fn webp_with_exif(tiff: &[u8]) -> Vec<u8> {
        let mut exif_chunk = b"Exif\0\0".to_vec();
        exif_chunk.extend_from_slice(tiff);
        let pad = exif_chunk.len() % 2;
        let riff_payload_len = 4 + 8 + exif_chunk.len() + pad;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(riff_payload_len as u32).to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(b"EXIF");
        out.extend_from_slice(&(exif_chunk.len() as u32).to_le_bytes());
        out.extend_from_slice(&exif_chunk);
        if pad == 1 {
            out.push(0);
        }
        out
    }

    #[test]
    fn extracts_camera_exif_from_jpeg_webp_and_tiff() {
        let tiff = sample_camera_tiff_exif();
        for (name, bytes) in [
            ("jpeg", jpeg_with_exif(&tiff)),
            ("webp", webp_with_exif(&tiff)),
            ("tiff", tiff.clone()),
        ] {
            let meta = read_camera_exif_bytes(&bytes)
                .unwrap_or_else(|| panic!("expected camera exif for {name}"));
            assert_eq!(meta.make.as_deref(), Some("SONY"), "{name}");
            assert_eq!(meta.model.as_deref(), Some("ILCE-7M4"), "{name}");
            assert_eq!(meta.camera_label().as_deref(), Some("SONY ILCE-7M4"));
            assert_eq!(meta.lens_model.as_deref(), Some("FE 50mm F1.4 GM"));
            assert_eq!(meta.iso, Some(800));
            assert!((meta.aperture.unwrap() - 2.8).abs() < 0.001);
            assert_eq!(meta.aperture_label().as_deref(), Some("f/2.8"));
            assert!((meta.exposure_secs.unwrap() - 0.004).abs() < 1e-6);
            assert_eq!(meta.exposure_display().as_deref(), Some("1/250 s"));
            assert!((meta.focal_length_mm.unwrap() - 50.0).abs() < 0.001);
            assert_eq!(meta.focal_length_label().as_deref(), Some("50 mm"));
            assert_eq!(meta.taken_at.as_deref(), Some("2026-06-15 14:23:10"));
        }
    }

    #[test]
    fn camera_label_deduplicates_make_prefix() {
        let exif = CameraExif {
            make: Some("Canon".into()),
            model: Some("Canon EOS R5".into()),
            ..CameraExif::default()
        };
        assert_eq!(exif.camera_label().as_deref(), Some("Canon EOS R5"));
    }

    #[test]
    fn returns_none_for_non_exif_bytes() {
        assert!(read_camera_exif_bytes(b"plain text file").is_none());
        assert!(read_camera_exif_bytes(b"").is_none());
    }

    #[test]
    fn extracts_camera_exif_from_fuji_raf_and_canon_cr3() {
        let tiff = sample_camera_tiff_exif();
        let embedded_jpeg = jpeg_with_exif(&tiff);
        let mut raf = vec![0u8; 128];
        raf[0..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
        raf[84..88].copy_from_slice(&128u32.to_be_bytes());
        raf[88..92].copy_from_slice(&(embedded_jpeg.len() as u32).to_be_bytes());
        raf.extend_from_slice(&embedded_jpeg);

        let raf_exif = read_camera_exif_bytes(&raf).expect("raf camera exif");
        assert_eq!(raf_exif.make.as_deref(), Some("SONY"));
        assert_eq!(raf_exif.iso, Some(800));

        // Realistic Canon CR3 splitting IFD0 (Make/Model) in CMT1 and ExifIFD (ExposureTime,
        // FNumber, ISO, DateTimeOriginal, FocalLength, LensModel) in sibling CMT2 inside
        // moov -> uuid(CANON_CR3_META_UUID).
        let entry = |tag: u16, ty: u16, count: u32, val: u32| -> [u8; 12] {
            let mut e = [0u8; 12];
            e[0..2].copy_from_slice(&tag.to_le_bytes());
            e[2..4].copy_from_slice(&ty.to_le_bytes());
            e[4..8].copy_from_slice(&count.to_le_bytes());
            e[8..12].copy_from_slice(&val.to_le_bytes());
            e
        };
        let make = b"Canon\0";
        let model = b"Canon EOS R5\0";
        let mut cmt1 = Vec::new();
        cmt1.extend_from_slice(b"II");
        cmt1.extend_from_slice(&42u16.to_le_bytes());
        cmt1.extend_from_slice(&8u32.to_le_bytes());
        let cmt1_data_off = 8 + 2 + 2 * 12 + 4;
        cmt1.extend_from_slice(&2u16.to_le_bytes());
        cmt1.extend_from_slice(&entry(0x010F, 2, make.len() as u32, cmt1_data_off as u32));
        cmt1.extend_from_slice(&entry(
            0x0110,
            2,
            model.len() as u32,
            (cmt1_data_off + make.len()) as u32,
        ));
        cmt1.extend_from_slice(&0u32.to_le_bytes());
        cmt1.extend_from_slice(make);
        cmt1.extend_from_slice(model);

        let mut cmt2 = Vec::new();
        cmt2.extend_from_slice(b"II");
        cmt2.extend_from_slice(&42u16.to_le_bytes());
        cmt2.extend_from_slice(&8u32.to_le_bytes());
        let mut cmt2_data_off: u32 = 8 + 2 + 6 * 12 + 4;
        let mut cmt2_blob = Vec::new();
        let push_ascii = |blob: &mut Vec<u8>, off: &mut u32, s: &[u8]| -> (u32, u32) {
            let start = *off;
            let len = s.len() as u32;
            blob.extend_from_slice(s);
            *off += len;
            (len, start)
        };
        let push_rat = |blob: &mut Vec<u8>, off: &mut u32, num: u32, den: u32| -> u32 {
            let start = *off;
            blob.extend_from_slice(&num.to_le_bytes());
            blob.extend_from_slice(&den.to_le_bytes());
            *off += 8;
            start
        };
        let exp_off = push_rat(&mut cmt2_blob, &mut cmt2_data_off, 1, 500);
        let fnum_off = push_rat(&mut cmt2_blob, &mut cmt2_data_off, 18, 10);
        let (dt_len, dt_off) =
            push_ascii(&mut cmt2_blob, &mut cmt2_data_off, b"2026:08:20 17:45:00\0");
        let fl_off = push_rat(&mut cmt2_blob, &mut cmt2_data_off, 85, 1);
        let (lens_len, lens_off) =
            push_ascii(&mut cmt2_blob, &mut cmt2_data_off, b"RF85mm F1.2 L USM\0");
        cmt2.extend_from_slice(&6u16.to_le_bytes());
        cmt2.extend_from_slice(&entry(0x829A, 5, 1, exp_off));
        cmt2.extend_from_slice(&entry(0x829D, 5, 1, fnum_off));
        cmt2.extend_from_slice(&entry(0x8827, 3, 1, 400));
        cmt2.extend_from_slice(&entry(0x9003, 2, dt_len, dt_off));
        cmt2.extend_from_slice(&entry(0x920A, 5, 1, fl_off));
        cmt2.extend_from_slice(&entry(0xA434, 2, lens_len, lens_off));
        cmt2.extend_from_slice(&0u32.to_le_bytes());
        cmt2.extend_from_slice(&cmt2_blob);

        let mk_box = |fourcc: &[u8; 4], payload: &[u8]| -> Vec<u8> {
            let mut b = ((8 + payload.len()) as u32).to_be_bytes().to_vec();
            b.extend_from_slice(fourcc);
            b.extend_from_slice(payload);
            b
        };
        let ftyp = mk_box(b"ftyp", b"crx \0\0\0\0crx isom");
        let cmt1_box = mk_box(b"CMT1", &cmt1);
        let cmt2_box = mk_box(b"CMT2", &cmt2);
        let mut uuid_payload = vec![
            0x85, 0xC0, 0xB6, 0x87, 0x82, 0x0F, 0x11, 0xE0, 0x81, 0x11, 0xF4, 0xCE, 0x46, 0x2B,
            0x6A, 0x48,
        ];
        uuid_payload.extend_from_slice(&cmt1_box);
        uuid_payload.extend_from_slice(&cmt2_box);
        let moov = mk_box(b"moov", &mk_box(b"uuid", &uuid_payload));
        let mut cr3 = Vec::new();
        cr3.extend_from_slice(&ftyp);
        cr3.extend_from_slice(&moov);

        let cr3_exif = read_camera_exif_bytes(&cr3).expect("cr3 split CMT1+CMT2 exif");
        assert_eq!(cr3_exif.make.as_deref(), Some("Canon"));
        assert_eq!(cr3_exif.model.as_deref(), Some("Canon EOS R5"));
        assert_eq!(cr3_exif.camera_label().as_deref(), Some("Canon EOS R5"));
        assert_eq!(cr3_exif.lens_model.as_deref(), Some("RF85mm F1.2 L USM"));
        assert_eq!(cr3_exif.iso, Some(400));
        assert!((cr3_exif.aperture.unwrap() - 1.8).abs() < 0.001);
        assert_eq!(cr3_exif.exposure_display().as_deref(), Some("1/500 s"));
        assert_eq!(cr3_exif.focal_length_label().as_deref(), Some("85 mm"));
        assert_eq!(cr3_exif.taken_at.as_deref(), Some("2026-08-20 17:45:00"));
    }

    struct GpsSpec<'a> {
        lat_ref: Option<&'a [u8]>,
        lat_dms: Option<[(u32, u32); 3]>,
        lon_ref: Option<&'a [u8]>,
        lon_dms: Option<[(u32, u32); 3]>,
        alt_ref: Option<u8>,
        alt_m: Option<(u32, u32)>,
    }

    fn tiff_with_gps(spec: &GpsSpec<'_>) -> Vec<u8> {
        let entry = |tag: u16, ty: u16, count: u32, val: u32| -> [u8; 12] {
            let mut e = [0u8; 12];
            e[0..2].copy_from_slice(&tag.to_le_bytes());
            e[2..4].copy_from_slice(&ty.to_le_bytes());
            e[4..8].copy_from_slice(&count.to_le_bytes());
            e[8..12].copy_from_slice(&val.to_le_bytes());
            e
        };
        let inline_ascii = |bytes: &[u8]| -> u32 {
            let mut b = [0u8; 4];
            let n = bytes.len().min(4);
            b[..n].copy_from_slice(&bytes[..n]);
            u32::from_le_bytes(b)
        };

        struct GpsEntry {
            tag: u16,
            ty: u16,
            count: u32,
            inline: Option<u32>,
            ool: Option<Vec<u8>>,
        }
        let mut gps_entries: Vec<GpsEntry> = Vec::new();
        if let Some(r) = spec.lat_ref {
            gps_entries.push(GpsEntry {
                tag: 0x0001,
                ty: 2,
                count: r.len() as u32,
                inline: Some(inline_ascii(r)),
                ool: None,
            });
        }
        if let Some(dms) = spec.lat_dms {
            let mut blob = Vec::with_capacity(24);
            for (n, d) in dms {
                blob.extend_from_slice(&n.to_le_bytes());
                blob.extend_from_slice(&d.to_le_bytes());
            }
            gps_entries.push(GpsEntry {
                tag: 0x0002,
                ty: 5,
                count: 3,
                inline: None,
                ool: Some(blob),
            });
        }
        if let Some(r) = spec.lon_ref {
            gps_entries.push(GpsEntry {
                tag: 0x0003,
                ty: 2,
                count: r.len() as u32,
                inline: Some(inline_ascii(r)),
                ool: None,
            });
        }
        if let Some(dms) = spec.lon_dms {
            let mut blob = Vec::with_capacity(24);
            for (n, d) in dms {
                blob.extend_from_slice(&n.to_le_bytes());
                blob.extend_from_slice(&d.to_le_bytes());
            }
            gps_entries.push(GpsEntry {
                tag: 0x0004,
                ty: 5,
                count: 3,
                inline: None,
                ool: Some(blob),
            });
        }
        if let Some(alt_ref) = spec.alt_ref {
            gps_entries.push(GpsEntry {
                tag: 0x0005,
                ty: 1,
                count: 1,
                inline: Some(u32::from(alt_ref)),
                ool: None,
            });
        }
        if let Some((n, d)) = spec.alt_m {
            let mut blob = Vec::with_capacity(8);
            blob.extend_from_slice(&n.to_le_bytes());
            blob.extend_from_slice(&d.to_le_bytes());
            gps_entries.push(GpsEntry {
                tag: 0x0006,
                ty: 5,
                count: 1,
                inline: None,
                ool: Some(blob),
            });
        }

        let mut buf = Vec::new();
        buf.extend_from_slice(b"II");
        buf.extend_from_slice(&42u16.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());

        // IFD0 at 8: 2 entries (Make + GPSInfoIFDPointer) -> 2 + 24 + 4 = 30 -> GPS IFD at 38
        let gps_ifd_off: u32 = 38;
        let gps_ifd_len = 2 + (gps_entries.len() as u32) * 12 + 4;
        let mut data_off: u32 = gps_ifd_off + gps_ifd_len;
        let mut data_blob = Vec::new();

        let make_bytes = b"TestCam\0";
        let make_off = data_off;
        data_blob.extend_from_slice(make_bytes);
        data_off += make_bytes.len() as u32;

        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&entry(0x010F, 2, make_bytes.len() as u32, make_off));
        buf.extend_from_slice(&entry(0x8825, 4, 1, gps_ifd_off));
        buf.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(buf.len(), gps_ifd_off as usize);

        buf.extend_from_slice(&(gps_entries.len() as u16).to_le_bytes());
        for GpsEntry {
            tag,
            ty,
            count,
            inline,
            ool,
        } in gps_entries
        {
            let val = if let Some(v) = inline {
                v
            } else {
                let blob = ool.unwrap();
                let off = data_off;
                data_blob.extend_from_slice(&blob);
                data_off += blob.len() as u32;
                off
            };
            buf.extend_from_slice(&entry(tag, ty, count, val));
        }
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&data_blob);
        buf
    }

    #[test]
    fn extracts_gps_dms_hemispheres_and_altitude_across_containers() {
        // Tokyo: 35° 40' 34.32" N, 139° 39' 01.08" E, +42.5 m
        let tokyo_tiff = tiff_with_gps(&GpsSpec {
            lat_ref: Some(b"N\0"),
            lat_dms: Some([(35, 1), (40, 1), (3432, 100)]),
            lon_ref: Some(b"E\0"),
            lon_dms: Some([(139, 1), (39, 1), (108, 100)]),
            alt_ref: Some(0),
            alt_m: Some((425, 10)),
        });
        for (kind, bytes) in [
            ("jpeg", jpeg_with_exif(&tokyo_tiff)),
            ("webp", webp_with_exif(&tokyo_tiff)),
            ("tiff", tokyo_tiff),
        ] {
            let meta = read_camera_exif_bytes(&bytes)
                .unwrap_or_else(|| panic!("expected exif+gps for {kind}"));
            let (lat, lon) = meta.gps_coords().expect("gps coords");
            assert!(
                (lat - 35.6762).abs() < 1e-4,
                "unexpected latitude for {kind}"
            );
            assert!(
                (lon - 139.6503).abs() < 1e-4,
                "unexpected longitude for {kind}"
            );
            assert!((meta.gps_altitude_m.unwrap() - 42.5).abs() < 1e-4);
            assert_eq!(
                meta.gps_label().as_deref(),
                Some("35.6762° N, 139.6503° E · 43 m")
            );
            assert_eq!(
                meta.gps_copy_text().as_deref(),
                Some("35.676200, 139.650300")
            );
            assert_eq!(
                meta.gps_maps_url().as_deref(),
                Some(
                    "https://www.openstreetmap.org/?mlat=35.676200&mlon=139.650300#map=15/35.676200/139.650300"
                )
            );
        }

        // Buenos Aires (S/W) & Dead Sea negative altitude (GPSAltitudeRef = 1)
        let sw_tiff = tiff_with_gps(&GpsSpec {
            lat_ref: Some(b"S\0"),
            lat_dms: Some([(34, 1), (36, 1), (1332, 100)]),
            lon_ref: Some(b"W\0"),
            lon_dms: Some([(58, 1), (22, 1), (5376, 100)]),
            alt_ref: Some(1),
            alt_m: Some((4305, 10)),
        });
        let sw = read_camera_exif_bytes(&jpeg_with_exif(&sw_tiff)).expect("sw gps");
        let (lat, lon) = sw.gps_coords().expect("sw coords");
        assert!((lat - (-34.6037)).abs() < 1e-4, "unexpected S latitude");
        assert!((lon - (-58.3816)).abs() < 1e-4, "unexpected W longitude");
        assert!((sw.gps_altitude_m.unwrap() - (-430.5)).abs() < 1e-4);
        assert_eq!(
            sw.gps_label().as_deref(),
            Some("34.6037° S, 58.3816° W · -431 m")
        );

        // Near-zero negative altitude formats as "0 m", never "-0 m", and 0/0 seconds are accepted.
        let zero_sec_tiff = tiff_with_gps(&GpsSpec {
            lat_ref: Some(b"N\0"),
            lat_dms: Some([(35, 1), (4050, 100), (0, 0)]),
            lon_ref: Some(b"E\0"),
            lon_dms: Some([(139, 1), (3900, 100), (0, 0)]),
            alt_ref: Some(1),
            alt_m: Some((2, 10)),
        });
        let zsec = read_camera_exif_bytes(&jpeg_with_exif(&zero_sec_tiff)).expect("0/0 sec gps");
        let (lat, lon) = zsec.gps_coords().expect("0/0 sec coords");
        assert!((lat - 35.675).abs() < 1e-4);
        assert!((lon - 139.65).abs() < 1e-4);
        assert_eq!(
            zsec.gps_label().as_deref(),
            Some("35.6750° N, 139.6500° E · 0 m")
        );
    }

    #[test]
    fn rejects_invalid_gps_tags_and_missing_hemisphere_refs() {
        let cases = [
            // Missing latitude hemisphere ref
            GpsSpec {
                lat_ref: None,
                lat_dms: Some([(35, 1), (0, 1), (0, 1)]),
                lon_ref: Some(b"E\0"),
                lon_dms: Some([(139, 1), (0, 1), (0, 1)]),
                alt_ref: None,
                alt_m: None,
            },
            // Invalid hemisphere ref
            GpsSpec {
                lat_ref: Some(b"X\0"),
                lat_dms: Some([(35, 1), (0, 1), (0, 1)]),
                lon_ref: Some(b"E\0"),
                lon_dms: Some([(139, 1), (0, 1), (0, 1)]),
                alt_ref: None,
                alt_m: None,
            },
            // Latitude > 90
            GpsSpec {
                lat_ref: Some(b"N\0"),
                lat_dms: Some([(91, 1), (0, 1), (0, 1)]),
                lon_ref: Some(b"E\0"),
                lon_dms: Some([(139, 1), (0, 1), (0, 1)]),
                alt_ref: None,
                alt_m: None,
            },
            // Longitude > 180
            GpsSpec {
                lat_ref: Some(b"N\0"),
                lat_dms: Some([(35, 1), (0, 1), (0, 1)]),
                lon_ref: Some(b"W\0"),
                lon_dms: Some([(181, 1), (0, 1), (0, 1)]),
                alt_ref: None,
                alt_m: None,
            },
            // Zero denominator in degrees (NaN/inf)
            GpsSpec {
                lat_ref: Some(b"N\0"),
                lat_dms: Some([(35, 0), (0, 1), (0, 1)]),
                lon_ref: Some(b"E\0"),
                lon_dms: Some([(139, 1), (0, 1), (0, 1)]),
                alt_ref: None,
                alt_m: None,
            },
            // Non-zero numerator with zero denominator in seconds
            GpsSpec {
                lat_ref: Some(b"N\0"),
                lat_dms: Some([(35, 1), (0, 1), (5, 0)]),
                lon_ref: Some(b"E\0"),
                lon_dms: Some([(139, 1), (0, 1), (0, 1)]),
                alt_ref: None,
                alt_m: None,
            },
            // Null Island (0.0, 0.0) no-fix sentinel
            GpsSpec {
                lat_ref: Some(b"N\0"),
                lat_dms: Some([(0, 1), (0, 1), (0, 1)]),
                lon_ref: Some(b"E\0"),
                lon_dms: Some([(0, 1), (0, 1), (0, 1)]),
                alt_ref: None,
                alt_m: None,
            },
            // Partial coordinates (missing longitude)
            GpsSpec {
                lat_ref: Some(b"N\0"),
                lat_dms: Some([(35, 1), (0, 1), (0, 1)]),
                lon_ref: None,
                lon_dms: None,
                alt_ref: None,
                alt_m: None,
            },
        ];

        for (idx, spec) in cases.iter().enumerate() {
            let meta = read_camera_exif_bytes(&jpeg_with_exif(&tiff_with_gps(spec)))
                .expect("Make tag still present");
            assert!(
                meta.gps_coords().is_none(),
                "case {idx} should reject invalid GPS"
            );
            assert!(meta.gps_latitude.is_none());
            assert!(meta.gps_longitude.is_none());
            assert!(meta.gps_altitude_m.is_none());
        }
    }

    #[test]
    fn remove_location_export_strips_gps_while_keeping_camera_exif() {
        let tiff = tiff_with_gps(&GpsSpec {
            lat_ref: Some(b"N\0"),
            lat_dms: Some([(35, 1), (40, 1), (3432, 100)]),
            lon_ref: Some(b"E\0"),
            lon_dms: Some([(139, 1), (39, 1), (108, 100)]),
            alt_ref: Some(0),
            alt_m: Some((42, 1)),
        });
        let jpg = jpeg_with_exif(&tiff);
        let before = read_camera_exif_bytes(&jpg).expect("before");
        assert!(before.gps_coords().is_some());

        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            4,
            4,
            image::Rgb([100, 120, 140]),
        ));
        let copy = crate::image_copy::encode_copy(
            &img,
            crate::image_copy::CopyFormat::Jpeg,
            crate::image_copy::ImageMeta {
                icc: None,
                exif: Some(tiff),
            },
            crate::image_copy::EncodeOptions {
                remove_location: true,
            },
        )
        .expect("copy with remove_location");

        let after = read_camera_exif_bytes(&copy.bytes).expect("camera make retained");
        assert_eq!(after.make.as_deref(), Some("TestCam"));
        assert!(
            after.gps_coords().is_none(),
            "remove_location must strip GPS IFD from exported copy"
        );
    }
}
