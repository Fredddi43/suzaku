//! Bounded, pure-Rust 3D mesh parser and studio software turntable preview renderer for
//! `.glb`, `.gltf`, `.obj`, `.fbx`, and `.stl` assets.
//!
//! Zero C dependencies and zero extra Cargo crates:
//! - **STL (Binary & ASCII):** disambiguates binary headers starting with `"solid "` by byte
//!   length math, parses facets with strict bounds, deduplicates vertices cleanly.
//! - **OBJ (Wavefront ASCII):** parses `v` positions and `f` polygons (`v`, `v/vt`, `v//vn`,
//!   `v/vt/vn`, positive and negative relative indices) with convex fan triangulation.
//! - **GLB (Binary glTF 2.0):** validates the 12-byte header and JSON/BIN chunks, decodes
//!   `POSITION` (`f32x3`) and optional `indices` (`u8`/`u16`/`u32`) accessors across scene node
//!   transforms (matrix or TRS) with cycle and recursion-depth guards.
//! - **GLTF (JSON glTF 2.0):** supports embedded `data:...;base64,...` buffers and strictly
//!   validated plain-filename sibling `.bin` buffers (no `..`, no path separators, no symlinks
//!   via `phoenix_core::atomic_fs::require_plain`, bounded size).
//! - **FBX (Binary 7.x 32/64-bit & ASCII):** extracts `Objects -> Geometry` `Vertices` and
//!   `PolygonVertexIndex` (handling zlib-compressed binary arrays via bounded `flate2`
//!   decompression and negative bitwise-NOT polygon terminators `~idx`).
//!
//! Security & resource limits:
//! - Input file size capped at [`MAX_MODEL3D_FILE_BYTES`] (64 MiB via `File::take`).
//! - Decompressed FBX/base64/sibling-bin buffer budget capped at [`MAX_MODEL3D_DECOMPRESSED_BYTES`]
//!   (64 MiB total per model).
//! - Vertex and triangle counts capped at [`MAX_MODEL3D_VERTICES`] and [`MAX_MODEL3D_TRIANGLES`]
//!   (500,000 each); recursion depth capped at [`MAX_MODEL3D_RECURSION_DEPTH`] (64); render output
//!   capped at [`MAX_MODEL3D_DIMENSION`] (2048 px).
//! - Runs on a bounded worker thread pool with [`MODEL3D_TIME_LIMIT`] and `catch_unwind` so
//!   malformed or adversarial 3D files degrade cleanly to `None` without panicking or hanging.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use image::{DynamicImage, Rgb, RgbImage};
use phoenix_core::atomic_fs::{is_plain_file_name, require_plain};
pub use phoenix_core::ingest::{MODEL_3D_EXTENSIONS, is_3d_model_ext};

/// Maximum 3D model file size read from disk or memory (64 MiB).
pub const MAX_MODEL3D_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum total decompressed / decoded binary buffer bytes per model (64 MiB).
pub const MAX_MODEL3D_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
/// Maximum vertices accepted per model.
pub const MAX_MODEL3D_VERTICES: usize = 500_000;
/// Maximum triangles accepted per model.
pub const MAX_MODEL3D_TRIANGLES: usize = 500_000;
/// Maximum node/scene/FBX recursion depth.
pub const MAX_MODEL3D_RECURSION_DEPTH: usize = 64;
/// Maximum rendered output longest edge in pixels.
pub const MAX_MODEL3D_DIMENSION: u32 = 2048;
/// Default longest edge for interactive viewer previews.
pub const DEFAULT_MODEL3D_MAX_EDGE: u32 = 1024;
/// Default longest edge for ingest / grid / daemon thumbnails.
pub const MODEL3D_THUMB_MAX_EDGE: u32 = 512;

/// Maximum vertices allowed in a single polygon face before truncating its fan.
const MAX_FACE_VERTICES: usize = 256;
/// Maximum GLB chunks scanned in one file.
const MAX_GLB_CHUNKS: usize = 32;
/// Maximum glTF buffers/bufferViews/accessors/nodes/meshes walked.
const MAX_GLTF_ENTITIES: usize = 65_536;
/// Maximum binary FBX nodes walked.
const MAX_FBX_NODES: usize = 200_000;
/// Binary FBX header magic (`"Kaydara FBX Binary  \0"` + `0x1A 0x00`).
const FBX_BINARY_MAGIC: &[u8; 23] = b"Kaydara FBX Binary  \x00\x1A\x00";

/// Longest a caller waits for one 3D model parse + render.
const MODEL3D_TIME_LIMIT: Duration = Duration::from_secs(10);
/// Maximum concurrent 3D render threads (including any timed-out stragglers).
const MAX_MODEL3D_THREADS: usize = 8;
static MODEL3D_THREADS: AtomicUsize = AtomicUsize::new(0);
/// Digests of inputs that previously hit [`MODEL3D_TIME_LIMIT`].
static TIMED_OUT_MODELS: Mutex<Vec<[u8; 32]>> = Mutex::new(Vec::new());
const MAX_TIMED_OUT_MODELS: usize = 1024;

thread_local! {
    static MODEL3D_DEADLINE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

fn check_model3d_deadline() {
    if MODEL3D_DEADLINE
        .get()
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        std::panic::resume_unwind(Box::new("model3d time limit"));
    }
}

struct Model3dThreadSlot;

impl Model3dThreadSlot {
    fn acquire(limit: Duration) -> Option<Self> {
        let deadline = Instant::now() + limit;
        loop {
            if MODEL3D_THREADS.fetch_add(1, Ordering::AcqRel) < MAX_MODEL3D_THREADS {
                return Some(Self);
            }
            MODEL3D_THREADS.fetch_sub(1, Ordering::AcqRel);
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Model3dThreadSlot {
    fn drop(&mut self) {
        MODEL3D_THREADS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn run_with_time_limit<T: Send + 'static>(
    bytes: Vec<u8>,
    limit: Duration,
    work: impl FnOnce(&[u8]) -> Option<T> + Send + 'static,
) -> Option<T> {
    let digest = *blake3::hash(&bytes).as_bytes();
    let timed_out = || TIMED_OUT_MODELS.lock().unwrap_or_else(|e| e.into_inner());
    if timed_out().contains(&digest) {
        return None;
    }
    let slot = Model3dThreadSlot::acquire(limit)?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let started = Instant::now();
    std::thread::Builder::new()
        .name("model3d-preview".into())
        .spawn(move || {
            let _slot = slot;
            MODEL3D_DEADLINE.set(Some(started + limit));
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || work(&bytes)));
            let _ = tx.send(out.ok().flatten());
        })
        .ok()?;
    let out = rx
        .recv_timeout(limit + Duration::from_millis(250))
        .ok()
        .flatten();
    if out.is_none() && started.elapsed() >= limit {
        let mut models = timed_out();
        if models.len() >= MAX_TIMED_OUT_MODELS {
            models.remove(0);
        }
        models.push(digest);
    }
    out
}

/// Detected 3D model container format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Model3dFormat {
    Glb,
    Gltf,
    Obj,
    FbxBinary,
    FbxAscii,
    StlBinary,
    StlAscii,
}

impl Model3dFormat {
    /// Short display badge label for viewer metadata and stats.
    pub fn label(self) -> &'static str {
        match self {
            Self::Glb => "GLB",
            Self::Gltf => "glTF",
            Self::Obj => "OBJ",
            Self::FbxBinary | Self::FbxAscii => "FBX",
            Self::StlBinary | Self::StlAscii => "STL",
        }
    }
}

/// Extracted mesh geometry metadata for viewer HUD and inspector badges.
#[derive(Debug, Clone, PartialEq)]
pub struct Model3dMetadata {
    pub format: Model3dFormat,
    pub vertex_count: usize,
    pub triangle_count: usize,
    pub bounds_min: [f32; 3],
    pub bounds_max: [f32; 3],
    /// `true` when geometry exceeded [`MAX_MODEL3D_VERTICES`] or [`MAX_MODEL3D_TRIANGLES`] and was
    /// cleanly capped for preview rendering.
    pub truncated: bool,
}

/// Turntable camera configuration for [`render_model_preview_file`] / [`render_model_preview_bytes`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraView {
    /// Horizontal turntable orbit angle in degrees (0° = front +Z, 90° = right +X).
    pub azimuth_deg: f32,
    /// Vertical elevation angle in degrees (clamped to `-85°..=85°`).
    pub elevation_deg: f32,
    /// Overlay depth-tested wireframe edges over a dark studio silhouette.
    pub wireframe: bool,
    /// Draw a subtle perspective studio floor grid beneath the model.
    pub show_grid: bool,
}

impl Default for CameraView {
    fn default() -> Self {
        Self::iso()
    }
}

impl CameraView {
    /// Hero 3/4 isometric studio view used for thumbnails and initial viewer framing.
    pub const fn iso() -> Self {
        Self {
            azimuth_deg: 35.0,
            elevation_deg: 24.0,
            wireframe: false,
            show_grid: true,
        }
    }

    pub const fn front() -> Self {
        Self {
            azimuth_deg: 0.0,
            elevation_deg: 0.0,
            wireframe: false,
            show_grid: true,
        }
    }

    pub const fn side() -> Self {
        Self {
            azimuth_deg: 90.0,
            elevation_deg: 0.0,
            wireframe: false,
            show_grid: true,
        }
    }

    pub const fn top() -> Self {
        Self {
            azimuth_deg: 0.0,
            elevation_deg: 82.0,
            wireframe: false,
            show_grid: true,
        }
    }
}

/// A rendered 3D studio preview image paired with extracted mesh statistics.
#[derive(Debug, Clone)]
pub struct RenderedModel3d {
    pub image: DynamicImage,
    pub metadata: Model3dMetadata,
}

/// Returns `true` when `path` has a supported 3D model extension.
pub fn is_model3d_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_3d_model_ext)
}

/// Reads a bounded 3D model file from disk (rejecting non-files, empty files, and files over
/// [`MAX_MODEL3D_FILE_BYTES`]).
fn read_model3d_file(path: &Path) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() < 4 || meta.len() > MAX_MODEL3D_FILE_BYTES {
        return None;
    }
    let mut data = Vec::with_capacity((meta.len() as usize).min(4 * 1024 * 1024));
    file.take(MAX_MODEL3D_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .ok()?;
    if (data.len() as u64) > MAX_MODEL3D_FILE_BYTES || data.len() < 4 {
        return None;
    }
    Some(data)
}

/// Inspects a 3D model file on disk and returns its mesh metadata without rendering pixels.
pub fn inspect_model3d_file(path: &Path) -> Option<Model3dMetadata> {
    let bytes = read_model3d_file(path)?;
    let ext_hint = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let base_dir = path.parent().map(Path::to_path_buf);
    run_with_time_limit(bytes, MODEL3D_TIME_LIMIT, move |data| {
        let mesh = parse_model3d(
            data,
            ext_hint.as_deref(),
            base_dir.as_deref(),
            ParseLimits::DEFAULT,
        )?;
        mesh.metadata()
    })
}

/// Inspects raw 3D model bytes and returns extracted mesh metadata without rendering pixels.
pub fn inspect_model3d_bytes(bytes: &[u8], ext_hint: Option<&str>) -> Option<Model3dMetadata> {
    if bytes.len() < 4 || (bytes.len() as u64) > MAX_MODEL3D_FILE_BYTES {
        return None;
    }
    let ext_owned = ext_hint.map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase());
    run_with_time_limit(bytes.to_vec(), MODEL3D_TIME_LIMIT, move |data| {
        let mesh = parse_model3d(data, ext_owned.as_deref(), None, ParseLimits::DEFAULT)?;
        mesh.metadata()
    })
}

/// Renders a studio-lit 3D preview + mesh metadata from a file on disk.
pub fn render_model_preview_file(
    path: &Path,
    max_edge: u32,
    camera: CameraView,
) -> Option<RenderedModel3d> {
    let bytes = read_model3d_file(path)?;
    let ext_hint = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let base_dir = path.parent().map(Path::to_path_buf);
    run_with_time_limit(bytes, MODEL3D_TIME_LIMIT, move |data| {
        let mesh = parse_model3d(
            data,
            ext_hint.as_deref(),
            base_dir.as_deref(),
            ParseLimits::DEFAULT,
        )?;
        render_mesh_preview(&mesh, max_edge, camera)
    })
}

/// Renders a default hero 3/4 thumbnail image for a 3D model file on disk.
pub fn render_model_preview_image_file(path: &Path, max_edge: u32) -> Option<DynamicImage> {
    render_model_preview_file(path, max_edge, CameraView::default()).map(|r| r.image)
}

/// Renders a studio-lit 3D preview from a file on disk WITHOUT resolving external sibling files
/// (such as `.gltf` `.bin` URIs). Used for untrusted/shared staging paths (e.g. `uploads/staging/`
/// `.partial` files) where external relative reads must be completely disabled and the file's
/// logical extension is supplied via `ext_hint`.
pub fn render_model_preview_isolated_file(
    path: &Path,
    ext_hint: Option<&str>,
    max_edge: u32,
    camera: CameraView,
) -> Option<RenderedModel3d> {
    let bytes = read_model3d_file(path)?;
    let ext_owned = ext_hint
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .or_else(|| {
            path.extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
        });
    run_with_time_limit(bytes, MODEL3D_TIME_LIMIT, move |data| {
        let mesh = parse_model3d(data, ext_owned.as_deref(), None, ParseLimits::DEFAULT)?;
        render_mesh_preview(&mesh, max_edge, camera)
    })
}

/// Renders a studio-lit 3D preview + mesh metadata from in-memory bytes.
pub fn render_model_preview_bytes(
    bytes: &[u8],
    ext_hint: Option<&str>,
    max_edge: u32,
    camera: CameraView,
) -> Option<RenderedModel3d> {
    if bytes.len() < 4 || (bytes.len() as u64) > MAX_MODEL3D_FILE_BYTES {
        return None;
    }
    let ext_owned = ext_hint.map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase());
    run_with_time_limit(bytes.to_vec(), MODEL3D_TIME_LIMIT, move |data| {
        let mesh = parse_model3d(data, ext_owned.as_deref(), None, ParseLimits::DEFAULT)?;
        render_mesh_preview(&mesh, max_edge, camera)
    })
}

// -----------------------------------------------------------------------------------------------
// Internal Mesh & Parse Limits
// -----------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct ParseLimits {
    max_vertices: usize,
    max_triangles: usize,
    max_decompressed_bytes: usize,
    max_recursion_depth: usize,
}

impl ParseLimits {
    const DEFAULT: Self = Self {
        max_vertices: MAX_MODEL3D_VERTICES,
        max_triangles: MAX_MODEL3D_TRIANGLES,
        max_decompressed_bytes: MAX_MODEL3D_DECOMPRESSED_BYTES,
        max_recursion_depth: MAX_MODEL3D_RECURSION_DEPTH,
    };
}

struct Mesh {
    format: Model3dFormat,
    vertices: Vec<[f32; 3]>,
    triangles: Vec<[u32; 3]>,
    truncated: bool,
}

impl Mesh {
    fn new(format: Model3dFormat) -> Self {
        Self {
            format,
            vertices: Vec::new(),
            triangles: Vec::new(),
            truncated: false,
        }
    }

    fn bounds(&self) -> Option<([f32; 3], [f32; 3])> {
        let mut min = [f32::INFINITY; 3];
        let mut max = [f32::NEG_INFINITY; 3];
        let mut any = false;
        for tri in &self.triangles {
            for &idx in tri {
                let Some(&v) = self.vertices.get(idx as usize) else {
                    continue;
                };
                if !is_finite_vec3(v) {
                    continue;
                }
                any = true;
                for k in 0..3 {
                    if v[k] < min[k] {
                        min[k] = v[k];
                    }
                    if v[k] > max[k] {
                        max[k] = v[k];
                    }
                }
            }
        }
        any.then_some((min, max))
    }

    fn metadata(&self) -> Option<Model3dMetadata> {
        if self.triangles.is_empty() || self.vertices.is_empty() {
            return None;
        }
        let (bounds_min, bounds_max) = self.bounds()?;
        let extent = [
            f64::from(bounds_max[0]) - f64::from(bounds_min[0]),
            f64::from(bounds_max[1]) - f64::from(bounds_min[1]),
            f64::from(bounds_max[2]) - f64::from(bounds_min[2]),
        ];
        let diag = (extent[0] * extent[0] + extent[1] * extent[1] + extent[2] * extent[2]).sqrt();
        if !diag.is_finite() || diag < 1e-9 {
            return None;
        }
        Some(Model3dMetadata {
            format: self.format,
            vertex_count: self.vertices.len(),
            triangle_count: self.triangles.len(),
            bounds_min,
            bounds_max,
            truncated: self.truncated,
        })
    }
}

#[inline]
fn is_finite_vec3(v: [f32; 3]) -> bool {
    v[0].is_finite() && v[1].is_finite() && v[2].is_finite()
}

fn parse_model3d(
    bytes: &[u8],
    ext_hint: Option<&str>,
    base_dir: Option<&Path>,
    limits: ParseLimits,
) -> Option<Mesh> {
    if bytes.len() < 4 || (bytes.len() as u64) > MAX_MODEL3D_FILE_BYTES {
        return None;
    }

    // Unambiguous binary signatures first.
    if bytes.len() >= 12 && &bytes[0..4] == b"glTF" {
        return parse_glb(bytes, limits);
    }
    if bytes.len() >= 27 && &bytes[0..23] == FBX_BINARY_MAGIC {
        return parse_fbx_binary(bytes, limits);
    }

    match ext_hint {
        Some("glb") => parse_glb(bytes, limits),
        Some("gltf") => parse_gltf_json(bytes, None, base_dir, limits),
        Some("obj") => parse_obj(bytes, limits),
        Some("stl") => parse_stl(bytes, limits),
        Some("fbx") => parse_fbx_ascii(bytes, limits),
        _ => {
            // Content sniff when no extension hint is provided.
            let trimmed = trim_ascii_start(bytes);
            if trimmed.starts_with(b"{")
                && let Some(m) = parse_gltf_json(bytes, None, base_dir, limits)
            {
                return Some(m);
            }
            if looks_like_fbx_ascii(bytes)
                && let Some(m) = parse_fbx_ascii(bytes, limits)
            {
                return Some(m);
            }
            if let Some(m) = parse_stl(bytes, limits) {
                return Some(m);
            }
            parse_obj(bytes, limits)
        }
    }
}

fn trim_ascii_start(mut bytes: &[u8]) -> &[u8] {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        bytes = &bytes[3..];
    }
    while let Some((&b, rest)) = bytes.split_first() {
        if b.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

// -----------------------------------------------------------------------------------------------
// 1. STL Parser (Binary & ASCII)
// -----------------------------------------------------------------------------------------------

fn parse_stl(bytes: &[u8], limits: ParseLimits) -> Option<Mesh> {
    // Binary STLs frequently start with `"solid "` in their 80-byte header. Disambiguate by
    // checking exact binary facet byte length first.
    if bytes.len() >= 84 {
        let facets = u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]) as u64;
        if facets > 0
            && let Some(expected) = facets.checked_mul(50).and_then(|n| n.checked_add(84))
            && expected == bytes.len() as u64
        {
            return parse_stl_binary(bytes, limits);
        }
    }

    let trimmed = trim_ascii_start(bytes);
    if trimmed.len() >= 5
        && trimmed[0..5].eq_ignore_ascii_case(b"solid")
        && let Some(mesh) = parse_stl_ascii(bytes, limits)
    {
        return Some(mesh);
    }

    // Fallback to binary STL if it fits within available bytes (allowing trailing padding).
    if bytes.len() >= 84 {
        let facets = u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]) as u64;
        if facets > 0
            && let Some(expected) = facets.checked_mul(50).and_then(|n| n.checked_add(84))
            && expected <= bytes.len() as u64
        {
            return parse_stl_binary(bytes, limits);
        }
    }
    None
}

fn parse_stl_binary(bytes: &[u8], limits: ParseLimits) -> Option<Mesh> {
    if bytes.len() < 84 {
        return None;
    }
    let declared_facets = u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]) as u64;
    if declared_facets == 0 {
        return None;
    }
    let required_bytes = declared_facets.checked_mul(50)?.checked_add(84)?;
    if required_bytes > bytes.len() as u64 {
        return None;
    }

    let mut mesh = Mesh::new(Model3dFormat::StlBinary);
    let cap_facets = (declared_facets as usize).min(limits.max_triangles);
    if (declared_facets as usize) > limits.max_triangles {
        mesh.truncated = true;
    }
    mesh.triangles.reserve(cap_facets.min(65_536));
    let mut vert_map: HashMap<[u32; 3], u32> = HashMap::with_capacity(cap_facets.min(65_536));

    for i in 0..cap_facets {
        if i.is_multiple_of(8192) {
            check_model3d_deadline();
        }
        let base = 84 + i * 50;
        // Skip 12-byte normal; read three f32x3 vertices.
        let v0 = read_f32x3_le(bytes, base + 12)?;
        let v1 = read_f32x3_le(bytes, base + 24)?;
        let v2 = read_f32x3_le(bytes, base + 36)?;
        if !is_finite_vec3(v0) || !is_finite_vec3(v1) || !is_finite_vec3(v2) {
            continue;
        }
        let Some(i0) = intern_vertex(&mut mesh, &mut vert_map, v0, limits.max_vertices) else {
            mesh.truncated = true;
            break;
        };
        let Some(i1) = intern_vertex(&mut mesh, &mut vert_map, v1, limits.max_vertices) else {
            mesh.truncated = true;
            break;
        };
        let Some(i2) = intern_vertex(&mut mesh, &mut vert_map, v2, limits.max_vertices) else {
            mesh.truncated = true;
            break;
        };
        mesh.triangles.push([i0, i1, i2]);
    }

    (!mesh.triangles.is_empty()).then_some(mesh)
}

fn parse_stl_ascii(bytes: &[u8], limits: ParseLimits) -> Option<Mesh> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut mesh = Mesh::new(Model3dFormat::StlAscii);
    let mut vert_map: HashMap<[u32; 3], u32> = HashMap::new();
    let mut loop_verts: Vec<[f32; 3]> = Vec::with_capacity(4);
    let mut in_loop = false;

    for (line_no, raw_line) in text.lines().enumerate() {
        if line_no.is_multiple_of(8192) {
            check_model3d_deadline();
        }
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(head) = parts.next() else {
            continue;
        };
        if head.eq_ignore_ascii_case("outer") {
            in_loop = true;
            loop_verts.clear();
        } else if head.eq_ignore_ascii_case("vertex") && in_loop {
            if loop_verts.len() < MAX_FACE_VERTICES {
                let (Some(xs), Some(ys), Some(zs)) = (parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                if let (Ok(x), Ok(y), Ok(z)) =
                    (xs.parse::<f32>(), ys.parse::<f32>(), zs.parse::<f32>())
                    && is_finite_vec3([x, y, z])
                {
                    loop_verts.push([x, y, z]);
                }
            }
        } else if head.eq_ignore_ascii_case("endloop") && in_loop {
            in_loop = false;
            if loop_verts.len() >= 3 {
                let mut indices = Vec::with_capacity(loop_verts.len());
                let mut hit_cap = false;
                for &v in &loop_verts {
                    if let Some(idx) =
                        intern_vertex(&mut mesh, &mut vert_map, v, limits.max_vertices)
                    {
                        indices.push(idx);
                    } else {
                        mesh.truncated = true;
                        hit_cap = true;
                        break;
                    }
                }
                if !hit_cap && indices.len() >= 3 {
                    for k in 1..(indices.len() - 1) {
                        if mesh.triangles.len() >= limits.max_triangles {
                            mesh.truncated = true;
                            break;
                        }
                        mesh.triangles
                            .push([indices[0], indices[k], indices[k + 1]]);
                    }
                }
            }
            loop_verts.clear();
            if mesh.truncated {
                break;
            }
        }
    }

    (!mesh.triangles.is_empty()).then_some(mesh)
}

fn intern_vertex(
    mesh: &mut Mesh,
    map: &mut HashMap<[u32; 3], u32>,
    v: [f32; 3],
    max_vertices: usize,
) -> Option<u32> {
    // Normalize -0.0 to +0.0 for deterministic deduplication.
    let key = [
        if v[0] == 0.0 { 0.0f32 } else { v[0] }.to_bits(),
        if v[1] == 0.0 { 0.0f32 } else { v[1] }.to_bits(),
        if v[2] == 0.0 { 0.0f32 } else { v[2] }.to_bits(),
    ];
    if let Some(&existing) = map.get(&key) {
        return Some(existing);
    }
    if mesh.vertices.len() >= max_vertices {
        return None;
    }
    let idx = u32::try_from(mesh.vertices.len()).ok()?;
    mesh.vertices.push(v);
    map.insert(key, idx);
    Some(idx)
}

#[inline]
fn read_f32x3_le(bytes: &[u8], offset: usize) -> Option<[f32; 3]> {
    let slice = bytes.get(offset..offset + 12)?;
    let x = f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
    let y = f32::from_le_bytes([slice[4], slice[5], slice[6], slice[7]]);
    let z = f32::from_le_bytes([slice[8], slice[9], slice[10], slice[11]]);
    Some([x, y, z])
}

// -----------------------------------------------------------------------------------------------
// 2. Wavefront OBJ Parser
// -----------------------------------------------------------------------------------------------

fn parse_obj(bytes: &[u8], limits: ParseLimits) -> Option<Mesh> {
    // Reject obvious binary files (NUL bytes).
    if bytes.iter().take(1024).any(|&b| b == 0) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut mesh = Mesh::new(Model3dFormat::Obj);
    let mut face_indices: Vec<u32> = Vec::with_capacity(8);

    for (line_no, raw_line) in text.lines().enumerate() {
        if line_no.is_multiple_of(8192) {
            check_model3d_deadline();
        }
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("v ").or_else(|| line.strip_prefix("v\t")) {
            if mesh.vertices.len() >= limits.max_vertices {
                mesh.truncated = true;
                continue;
            }
            let mut parts = rest.split_whitespace();
            let (Some(xs), Some(ys), Some(zs)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            if let (Ok(x), Ok(y), Ok(z)) = (xs.parse::<f32>(), ys.parse::<f32>(), zs.parse::<f32>())
            {
                if is_finite_vec3([x, y, z]) {
                    mesh.vertices.push([x, y, z]);
                } else {
                    // Push a NaN sentinel so subsequent 1-based vertex indices stay aligned;
                    // faces referencing it are rejected below.
                    mesh.vertices.push([f32::NAN, f32::NAN, f32::NAN]);
                }
            }
        } else if let Some(rest) = line.strip_prefix("f ").or_else(|| line.strip_prefix("f\t")) {
            if mesh.triangles.len() >= limits.max_triangles {
                mesh.truncated = true;
                continue;
            }
            face_indices.clear();
            let vert_count = mesh.vertices.len();
            let mut valid = true;
            for tok in rest.split_whitespace().take(MAX_FACE_VERTICES) {
                let idx_str = tok.split('/').next().unwrap_or("");
                let Ok(raw_idx) = idx_str.parse::<isize>() else {
                    valid = false;
                    break;
                };
                let resolved = if raw_idx > 0 {
                    (raw_idx - 1) as usize
                } else if raw_idx < 0 {
                    match vert_count.checked_sub(raw_idx.unsigned_abs()) {
                        Some(v) => v,
                        None => {
                            valid = false;
                            break;
                        }
                    }
                } else {
                    valid = false;
                    break;
                };
                let Some(&pos) = mesh.vertices.get(resolved) else {
                    valid = false;
                    break;
                };
                if !is_finite_vec3(pos) {
                    valid = false;
                    break;
                }
                let Ok(idx_u32) = u32::try_from(resolved) else {
                    valid = false;
                    break;
                };
                face_indices.push(idx_u32);
            }
            if valid && face_indices.len() >= 3 {
                for k in 1..(face_indices.len() - 1) {
                    if mesh.triangles.len() >= limits.max_triangles {
                        mesh.truncated = true;
                        break;
                    }
                    mesh.triangles
                        .push([face_indices[0], face_indices[k], face_indices[k + 1]]);
                }
            }
        }
    }

    (!mesh.triangles.is_empty()).then_some(mesh)
}

// -----------------------------------------------------------------------------------------------
// 3. GLB & GLTF 2.0 Parser
// -----------------------------------------------------------------------------------------------

fn parse_glb(bytes: &[u8], limits: ParseLimits) -> Option<Mesh> {
    if bytes.len() < 12 || &bytes[0..4] != b"glTF" {
        return None;
    }
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != 2 {
        return None;
    }
    let total_length = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    if total_length < 12 || total_length > bytes.len() {
        return None;
    }

    let mut json_chunk: Option<&[u8]> = None;
    let mut bin_chunk: Option<&[u8]> = None;
    let mut offset = 12usize;
    let mut chunks = 0usize;

    while offset + 8 <= total_length && chunks < MAX_GLB_CHUNKS {
        chunks += 1;
        let chunk_len = u32::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let chunk_type = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]);
        let data_start = offset + 8;
        let data_end = data_start.checked_add(chunk_len)?;
        if data_end > total_length {
            return None;
        }
        match chunk_type {
            0x4E4F_534A if json_chunk.is_none() => json_chunk = Some(&bytes[data_start..data_end]),
            0x004E_4942 if bin_chunk.is_none() => bin_chunk = Some(&bytes[data_start..data_end]),
            _ => {}
        }
        offset = data_end;
    }

    let json_bytes = json_chunk?;
    let mut mesh = parse_gltf_json(json_bytes, bin_chunk, None, limits)?;
    mesh.format = Model3dFormat::Glb;
    Some(mesh)
}

fn parse_gltf_json(
    json_bytes: &[u8],
    bin_chunk: Option<&[u8]>,
    base_dir: Option<&Path>,
    limits: ParseLimits,
) -> Option<Mesh> {
    let root: serde_json::Value = serde_json::from_slice(json_bytes).ok()?;
    let obj = root.as_object()?;
    // Verify basic glTF 2.0 structure.
    if let Some(ver) = obj
        .get("asset")
        .and_then(|a| a.get("version"))
        .and_then(|v| v.as_str())
        && !ver.starts_with("2.")
    {
        return None;
    }

    let buffers_val = obj.get("buffers")?.as_array()?;
    let buffer_views = obj.get("bufferViews")?.as_array()?;
    let accessors = obj.get("accessors")?.as_array()?;
    let meshes_val = obj.get("meshes")?.as_array()?;

    if buffers_val.len() > MAX_GLTF_ENTITIES
        || buffer_views.len() > MAX_GLTF_ENTITIES
        || accessors.len() > MAX_GLTF_ENTITIES
        || meshes_val.len() > MAX_GLTF_ENTITIES
    {
        return None;
    }

    let mut remaining_budget = limits.max_decompressed_bytes;
    let mut buffers: Vec<Option<Vec<u8>>> = Vec::with_capacity(buffers_val.len());

    for (idx, buf_entry) in buffers_val.iter().enumerate() {
        check_model3d_deadline();
        let uri = buf_entry.get("uri").and_then(|u| u.as_str());
        let data = match uri {
            None if idx == 0 => bin_chunk.map(|b| b.to_vec()),
            None => None,
            Some(u) if u.starts_with("data:") => decode_data_uri_base64(u, &mut remaining_budget),
            Some(u) => load_safe_sibling_bin(base_dir, u, &mut remaining_budget),
        };
        buffers.push(data);
    }

    let mut mesh = Mesh::new(Model3dFormat::Gltf);
    let nodes = obj.get("nodes").and_then(|n| n.as_array());
    let mut drew_any_node_mesh = false;

    if let Some(nodes_arr) = nodes
        && nodes_arr.len() <= MAX_GLTF_ENTITIES
    {
        let root_indices: Vec<usize> = obj
            .get("scenes")
            .and_then(|s| s.as_array())
            .and_then(|scenes| {
                let active = obj
                    .get("scene")
                    .and_then(|i| i.as_u64())
                    .map(|i| i as usize)
                    .unwrap_or(0);
                scenes.get(active).or_else(|| scenes.first())
            })
            .and_then(|scene| scene.get("nodes"))
            .and_then(|n| n.as_array())
            .map(|arr| {
                if arr.len() > MAX_GLTF_ENTITIES {
                    mesh.truncated = true;
                }
                arr.iter()
                    .take(MAX_GLTF_ENTITIES)
                    .filter_map(|v| v.as_u64().map(|u| u as usize))
                    .collect()
            })
            .unwrap_or_default();

        let mut stack_visited = HashSet::new();
        let mut nodes_visited = 0usize;
        for root_idx in root_indices {
            walk_gltf_node(
                root_idx,
                nodes_arr,
                meshes_val,
                accessors,
                buffer_views,
                &buffers,
                Mat4::IDENTITY,
                0,
                limits,
                &mut stack_visited,
                &mut nodes_visited,
                &mut drew_any_node_mesh,
                &mut mesh,
            );
            if mesh.truncated {
                break;
            }
        }
    }

    // Fallback: if no scene/node tree attached meshes, render all declared meshes at identity.
    if !drew_any_node_mesh && !mesh.truncated {
        for mesh_val in meshes_val {
            append_gltf_mesh(
                mesh_val,
                accessors,
                buffer_views,
                &buffers,
                Mat4::IDENTITY,
                limits,
                &mut mesh,
            );
            if mesh.truncated {
                break;
            }
        }
    }

    (!mesh.triangles.is_empty()).then_some(mesh)
}

#[allow(clippy::too_many_arguments)]
fn walk_gltf_node(
    node_idx: usize,
    nodes: &[serde_json::Value],
    meshes: &[serde_json::Value],
    accessors: &[serde_json::Value],
    buffer_views: &[serde_json::Value],
    buffers: &[Option<Vec<u8>>],
    parent_mat: Mat4,
    depth: usize,
    limits: ParseLimits,
    stack_visited: &mut HashSet<usize>,
    nodes_visited: &mut usize,
    drew_any: &mut bool,
    out: &mut Mesh,
) {
    if depth > limits.max_recursion_depth || out.truncated {
        return;
    }
    if *nodes_visited >= MAX_GLTF_ENTITIES {
        out.truncated = true;
        return;
    }
    *nodes_visited += 1;
    if (*nodes_visited).is_multiple_of(64) {
        check_model3d_deadline();
    }
    let Some(node) = nodes.get(node_idx) else {
        return;
    };
    if !stack_visited.insert(node_idx) {
        return;
    }
    let local = gltf_node_matrix(node);
    let world = parent_mat.mul(&local);

    if let Some(mesh_idx) = node.get("mesh").and_then(|m| m.as_u64())
        && let Some(mesh_val) = meshes.get(mesh_idx as usize)
    {
        *drew_any = true;
        append_gltf_mesh(
            mesh_val,
            accessors,
            buffer_views,
            buffers,
            world,
            limits,
            out,
        );
    }

    if !out.truncated
        && let Some(children) = node.get("children").and_then(|c| c.as_array())
    {
        for child in children {
            if out.truncated {
                break;
            }
            if let Some(child_idx) = child.as_u64() {
                walk_gltf_node(
                    child_idx as usize,
                    nodes,
                    meshes,
                    accessors,
                    buffer_views,
                    buffers,
                    world,
                    depth + 1,
                    limits,
                    stack_visited,
                    nodes_visited,
                    drew_any,
                    out,
                );
            }
        }
    }

    stack_visited.remove(&node_idx);
}

fn append_gltf_mesh(
    mesh_val: &serde_json::Value,
    accessors: &[serde_json::Value],
    buffer_views: &[serde_json::Value],
    buffers: &[Option<Vec<u8>>],
    transform: Mat4,
    limits: ParseLimits,
    out: &mut Mesh,
) {
    let Some(primitives) = mesh_val.get("primitives").and_then(|p| p.as_array()) else {
        return;
    };
    for prim in primitives {
        check_model3d_deadline();
        if out.truncated {
            break;
        }
        let mode = prim.get("mode").and_then(|m| m.as_u64()).unwrap_or(4);
        // Only TRIANGLES (4), TRIANGLE_STRIP (5), TRIANGLE_FAN (6).
        if !matches!(mode, 4..=6) {
            continue;
        }
        let Some(pos_idx) = prim
            .get("attributes")
            .and_then(|a| a.get("POSITION"))
            .and_then(|v| v.as_u64())
        else {
            continue;
        };
        let Some((positions, pos_truncated)) = read_gltf_positions(
            pos_idx as usize,
            accessors,
            buffer_views,
            buffers,
            limits.max_vertices.saturating_sub(out.vertices.len()),
        ) else {
            continue;
        };
        if pos_truncated {
            out.truncated = true;
        }
        if positions.is_empty() {
            continue;
        }
        let base_vertex = out.vertices.len();
        if base_vertex + positions.len() > limits.max_vertices {
            out.truncated = true;
            break;
        }
        for p in &positions {
            let tp = transform.transform_point(*p);
            out.vertices.push(tp);
        }

        let pos_count = positions.len();
        let indices: Vec<u32> = if let Some(idx_acc) = prim.get("indices").and_then(|v| v.as_u64())
        {
            let Some((raw, idx_truncated)) = read_gltf_indices(
                idx_acc as usize,
                accessors,
                buffer_views,
                buffers,
                limits.max_triangles.saturating_mul(3),
            ) else {
                continue;
            };
            if idx_truncated {
                out.truncated = true;
            }
            raw
        } else {
            (0..pos_count as u32).collect()
        };

        let mut push_tri = |a: u32, b: u32, c: u32| -> bool {
            if out.triangles.len() >= limits.max_triangles {
                out.truncated = true;
                return false;
            }
            if (a as usize) >= pos_count || (b as usize) >= pos_count || (c as usize) >= pos_count {
                return true;
            }
            let va = out.vertices[base_vertex + a as usize];
            let vb = out.vertices[base_vertex + b as usize];
            let vc = out.vertices[base_vertex + c as usize];
            if !is_finite_vec3(va) || !is_finite_vec3(vb) || !is_finite_vec3(vc) {
                return true;
            }
            if let (Ok(ia), Ok(ib), Ok(ic)) = (
                u32::try_from(base_vertex + a as usize),
                u32::try_from(base_vertex + b as usize),
                u32::try_from(base_vertex + c as usize),
            ) {
                out.triangles.push([ia, ib, ic]);
            }
            true
        };

        match mode {
            4 => {
                for tri in indices.as_chunks::<3>().0 {
                    if !push_tri(tri[0], tri[1], tri[2]) {
                        break;
                    }
                }
            }
            5 if indices.len() >= 3 => {
                for i in 0..(indices.len() - 2) {
                    let keep_going = if i % 2 == 0 {
                        push_tri(indices[i], indices[i + 1], indices[i + 2])
                    } else {
                        push_tri(indices[i + 1], indices[i], indices[i + 2])
                    };
                    if !keep_going {
                        break;
                    }
                }
            }
            6 if indices.len() >= 3 => {
                for i in 1..(indices.len() - 1) {
                    if !push_tri(indices[0], indices[i], indices[i + 1]) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
}

fn gltf_accessor_slice<'a>(
    accessor_idx: usize,
    accessors: &[serde_json::Value],
    buffer_views: &[serde_json::Value],
    buffers: &'a [Option<Vec<u8>>],
    elem_bytes: usize,
) -> Option<(&'a [u8], usize, usize)> {
    let acc = accessors.get(accessor_idx)?;
    let bv_idx = acc.get("bufferView")?.as_u64()? as usize;
    let count = acc.get("count")?.as_u64()? as usize;
    let acc_offset = acc.get("byteOffset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;

    let bv = buffer_views.get(bv_idx)?;
    let buf_idx = bv.get("buffer")?.as_u64()? as usize;
    let bv_offset = bv.get("byteOffset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let bv_len = bv.get("byteLength")?.as_u64()? as usize;
    let stride = bv
        .get("byteStride")
        .and_then(|v| v.as_u64())
        .map(|s| s as usize)
        .unwrap_or(elem_bytes);
    if stride < elem_bytes {
        return None;
    }

    let buf = buffers.get(buf_idx)?.as_deref()?;
    let view_end = bv_offset.checked_add(bv_len)?;
    if view_end > buf.len() {
        return None;
    }
    let start = bv_offset.checked_add(acc_offset)?;
    if count == 0 {
        return Some((&buf[start.min(view_end)..view_end], 0, stride));
    }
    let span = count
        .checked_sub(1)?
        .checked_mul(stride)?
        .checked_add(elem_bytes)?;
    let end = start.checked_add(span)?;
    if end > view_end {
        return None;
    }
    Some((&buf[start..end], count, stride))
}

fn read_gltf_positions(
    accessor_idx: usize,
    accessors: &[serde_json::Value],
    buffer_views: &[serde_json::Value],
    buffers: &[Option<Vec<u8>>],
    max_count: usize,
) -> Option<(Vec<[f32; 3]>, bool)> {
    let acc = accessors.get(accessor_idx)?;
    if acc.get("componentType")?.as_u64()? != 5126 || acc.get("type")?.as_str()? != "VEC3" {
        return None;
    }
    let (slice, count, stride) =
        gltf_accessor_slice(accessor_idx, accessors, buffer_views, buffers, 12)?;
    let truncated = count > max_count;
    let take_count = count.min(max_count);
    let mut out = Vec::with_capacity(take_count.min(65_536));
    for i in 0..take_count {
        let base = i * stride;
        let v = read_f32x3_le(slice, base)?;
        out.push(v);
    }
    Some((out, truncated))
}

fn read_gltf_indices(
    accessor_idx: usize,
    accessors: &[serde_json::Value],
    buffer_views: &[serde_json::Value],
    buffers: &[Option<Vec<u8>>],
    max_count: usize,
) -> Option<(Vec<u32>, bool)> {
    let acc = accessors.get(accessor_idx)?;
    if acc.get("type")?.as_str()? != "SCALAR" {
        return None;
    }
    let comp = acc.get("componentType")?.as_u64()?;
    let elem_bytes = match comp {
        5121 => 1usize,
        5123 => 2usize,
        5125 => 4usize,
        _ => return None,
    };
    let (slice, count, stride) =
        gltf_accessor_slice(accessor_idx, accessors, buffer_views, buffers, elem_bytes)?;
    let truncated = count > max_count;
    let take_count = count.min(max_count);
    let mut out = Vec::with_capacity(take_count.min(65_536));
    for i in 0..take_count {
        let base = i * stride;
        let idx = match comp {
            5121 => u32::from(*slice.get(base)?),
            5123 => u32::from(u16::from_le_bytes([
                *slice.get(base)?,
                *slice.get(base + 1)?,
            ])),
            5125 => u32::from_le_bytes([
                *slice.get(base)?,
                *slice.get(base + 1)?,
                *slice.get(base + 2)?,
                *slice.get(base + 3)?,
            ]),
            _ => return None,
        };
        out.push(idx);
    }
    Some((out, truncated))
}

/// Loads a sibling `.bin` buffer for a `.gltf` file on disk ONLY when `uri` is a strictly
/// validated plain filename in `base_dir` (no path traversal, no absolute paths, no URLs,
/// no symlinks via `require_plain`, TOCTOU file-identity verification, bounded by
/// `remaining_budget`).
fn load_safe_sibling_bin(
    base_dir: Option<&Path>,
    uri: &str,
    remaining_budget: &mut usize,
) -> Option<Vec<u8>> {
    let dir = base_dir?;
    if uri.is_empty()
        || uri.contains(':')
        || uri.contains('%')
        || !is_plain_file_name(uri)
        || require_plain(dir).is_err()
    {
        return None;
    }
    let candidate = dir.join(uri);
    if require_plain(&candidate).is_err() {
        return None;
    }
    let meta = std::fs::symlink_metadata(&candidate).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    let cap = *remaining_budget;
    if meta.len() > cap as u64 {
        return None;
    }
    let file = File::open(&candidate).ok()?;
    let fmeta = file.metadata().ok()?;
    if !fmeta.is_file() || fmeta.len() > cap as u64 {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if fmeta.dev() != meta.dev() || fmeta.ino() != meta.ino() {
            return None;
        }
    }
    #[cfg(not(unix))]
    {
        let post_meta = std::fs::symlink_metadata(&candidate).ok()?;
        if !post_meta.is_file() || post_meta.file_type().is_symlink() {
            return None;
        }
    }
    let mut buf = Vec::with_capacity((fmeta.len() as usize).min(4 * 1024 * 1024));
    file.take(cap as u64 + 1).read_to_end(&mut buf).ok()?;
    if buf.len() > cap {
        return None;
    }
    *remaining_budget = remaining_budget.saturating_sub(buf.len());
    Some(buf)
}

/// Clean-room bounded RFC 4648 base64 decoder for embedded glTF `data:...;base64,...` URIs.
fn decode_data_uri_base64(uri: &str, remaining_budget: &mut usize) -> Option<Vec<u8>> {
    let (_, payload) = uri.split_once(";base64,")?;
    let cap = *remaining_budget;
    // Quick upper-bound check before allocating.
    let non_ws_est = payload.len();
    if non_ws_est > (cap / 3).saturating_mul(4).saturating_add(16) {
        // Count exact non-whitespace chars in case whitespace inflates payload length.
        let exact_chars = payload.bytes().filter(|b| !b.is_ascii_whitespace()).count();
        if exact_chars > (cap / 3).saturating_mul(4).saturating_add(4) {
            return None;
        }
    }

    let mut out = Vec::with_capacity((payload.len() / 4 * 3).min(cap).min(4 * 1024 * 1024));
    let mut quad = [0u8; 4];
    let mut qlen = 0usize;
    let mut pad = 0usize;

    for b in payload.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if pad > 0 && b != b'=' {
            return None;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                pad += 1;
                0
            }
            _ => return None,
        };
        quad[qlen] = val;
        qlen += 1;
        if qlen == 4 {
            let emit = match pad {
                0 => 3,
                1 => 2,
                2 => 1,
                _ => return None,
            };
            if out.len().saturating_add(emit) > cap {
                return None;
            }
            let n = (u32::from(quad[0]) << 18)
                | (u32::from(quad[1]) << 12)
                | (u32::from(quad[2]) << 6)
                | u32::from(quad[3]);
            out.push(((n >> 16) & 0xFF) as u8);
            if emit >= 2 {
                out.push(((n >> 8) & 0xFF) as u8);
            }
            if emit == 3 {
                out.push((n & 0xFF) as u8);
            }
            qlen = 0;
        }
    }
    if qlen != 0 {
        return None;
    }
    *remaining_budget = remaining_budget.saturating_sub(out.len());
    Some(out)
}

#[derive(Debug, Clone, Copy)]
struct Mat4([f32; 16]); // Column-major (glTF convention).

impl Mat4 {
    const IDENTITY: Self = Self([
        1.0, 0.0, 0.0, 0.0, //
        0.0, 1.0, 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        0.0, 0.0, 0.0, 1.0,
    ]);

    fn mul(&self, rhs: &Self) -> Self {
        let mut out = [0.0f32; 16];
        for col in 0..4 {
            for row in 0..4 {
                let mut sum = 0.0f32;
                for k in 0..4 {
                    sum += self.0[k * 4 + row] * rhs.0[col * 4 + k];
                }
                out[col * 4 + row] = sum;
            }
        }
        Self(out)
    }

    fn transform_point(&self, p: [f32; 3]) -> [f32; 3] {
        let m = &self.0;
        [
            m[0] * p[0] + m[4] * p[1] + m[8] * p[2] + m[12],
            m[1] * p[0] + m[5] * p[1] + m[9] * p[2] + m[13],
            m[2] * p[0] + m[6] * p[1] + m[10] * p[2] + m[14],
        ]
    }
}

fn gltf_node_matrix(node: &serde_json::Value) -> Mat4 {
    if let Some(arr) = node.get("matrix").and_then(|v| v.as_array())
        && arr.len() == 16
    {
        let mut m = [0.0f32; 16];
        let mut ok = true;
        for (i, val) in arr.iter().enumerate() {
            if let Some(f) = val.as_f64().map(|v| v as f32)
                && f.is_finite()
            {
                m[i] = f;
            } else {
                ok = false;
                break;
            }
        }
        if ok {
            return Mat4(m);
        }
    }

    let t = read_json_vec3(node.get("translation")).unwrap_or([0.0, 0.0, 0.0]);
    let s = read_json_vec3(node.get("scale")).unwrap_or([1.0, 1.0, 1.0]);
    let q = read_json_vec4(node.get("rotation")).unwrap_or([0.0, 0.0, 0.0, 1.0]);
    let qlen = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    let (x, y, z, w) = if qlen > 1e-6 {
        (q[0] / qlen, q[1] / qlen, q[2] / qlen, q[3] / qlen)
    } else {
        (0.0, 0.0, 0.0, 1.0)
    };
    let xx = x * x;
    let yy = y * y;
    let zz = z * z;
    let xy = x * y;
    let xz = x * z;
    let yz = y * z;
    let wx = w * x;
    let wy = w * y;
    let wz = w * z;

    Mat4([
        (1.0 - 2.0 * (yy + zz)) * s[0],
        (2.0 * (xy + wz)) * s[0],
        (2.0 * (xz - wy)) * s[0],
        0.0,
        (2.0 * (xy - wz)) * s[1],
        (1.0 - 2.0 * (xx + zz)) * s[1],
        (2.0 * (yz + wx)) * s[1],
        0.0,
        (2.0 * (xz + wy)) * s[2],
        (2.0 * (yz - wx)) * s[2],
        (1.0 - 2.0 * (xx + yy)) * s[2],
        0.0,
        t[0],
        t[1],
        t[2],
        1.0,
    ])
}

fn read_json_vec3(val: Option<&serde_json::Value>) -> Option<[f32; 3]> {
    let arr = val?.as_array()?;
    if arr.len() != 3 {
        return None;
    }
    let out = [
        arr[0].as_f64()? as f32,
        arr[1].as_f64()? as f32,
        arr[2].as_f64()? as f32,
    ];
    is_finite_vec3(out).then_some(out)
}

fn read_json_vec4(val: Option<&serde_json::Value>) -> Option<[f32; 4]> {
    let arr = val?.as_array()?;
    if arr.len() != 4 {
        return None;
    }
    let out = [
        arr[0].as_f64()? as f32,
        arr[1].as_f64()? as f32,
        arr[2].as_f64()? as f32,
        arr[3].as_f64()? as f32,
    ];
    out.iter().all(|v| v.is_finite()).then_some(out)
}

// -----------------------------------------------------------------------------------------------
// 4. FBX Parser (Binary 7.x & ASCII)
// -----------------------------------------------------------------------------------------------

fn parse_fbx_binary(bytes: &[u8], limits: ParseLimits) -> Option<Mesh> {
    if bytes.len() < 27 || &bytes[0..23] != FBX_BINARY_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes([bytes[23], bytes[24], bytes[25], bytes[26]]);
    let is_64bit = version >= 7500;
    let mut ctx = FbxBinaryCtx {
        bytes,
        is_64bit,
        limits,
        remaining_budget: limits.max_decompressed_bytes,
        nodes_visited: 0,
        mesh: Mesh::new(Model3dFormat::FbxBinary),
    };
    let mut offset = 27usize;
    let end = bytes.len();
    while offset < end && !ctx.mesh.truncated {
        let Some(next) = ctx.walk_node(offset, end, 0, FbxSection::Root, None) else {
            break;
        };
        if next <= offset {
            break;
        }
        offset = next;
    }
    (!ctx.mesh.triangles.is_empty()).then_some(ctx.mesh)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FbxSection {
    Root,
    Objects,
    Geometry,
}

#[derive(Default)]
struct FbxGeometryAcc {
    vertices: Vec<[f32; 3]>,
    poly_indices: Vec<i32>,
}

struct FbxBinaryCtx<'a> {
    bytes: &'a [u8],
    is_64bit: bool,
    limits: ParseLimits,
    remaining_budget: usize,
    nodes_visited: usize,
    mesh: Mesh,
}

impl<'a> FbxBinaryCtx<'a> {
    fn read_u32(&self, off: usize) -> Option<u32> {
        let s = self.bytes.get(off..off + 4)?;
        Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn read_u64(&self, off: usize) -> Option<u64> {
        let s = self.bytes.get(off..off + 8)?;
        Some(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }

    fn walk_node(
        &mut self,
        offset: usize,
        parent_end: usize,
        depth: usize,
        section: FbxSection,
        geom: Option<&mut FbxGeometryAcc>,
    ) -> Option<usize> {
        if depth > self.limits.max_recursion_depth
            || self.nodes_visited >= MAX_FBX_NODES
            || self.mesh.truncated
        {
            return None;
        }
        self.nodes_visited += 1;
        if self.nodes_visited.is_multiple_of(4096) {
            check_model3d_deadline();
        }

        let (end_offset, num_props, prop_list_len, header_len) = if self.is_64bit {
            if offset + 25 > parent_end {
                return None;
            }
            let e = usize::try_from(self.read_u64(offset)?).ok()?;
            let np = usize::try_from(self.read_u64(offset + 8)?).ok()?;
            let pl = usize::try_from(self.read_u64(offset + 16)?).ok()?;
            (e, np, pl, 25usize)
        } else {
            if offset + 13 > parent_end {
                return None;
            }
            let e = self.read_u32(offset)? as usize;
            let np = self.read_u32(offset + 4)? as usize;
            let pl = self.read_u32(offset + 8)? as usize;
            (e, np, pl, 13usize)
        };

        let name_len = *self.bytes.get(offset + header_len - 1)? as usize;
        // Null sentinel record ends a sibling list.
        if end_offset == 0 && num_props == 0 && prop_list_len == 0 && name_len == 0 {
            return None;
        }
        let name_start = offset + header_len;
        let name_end = name_start.checked_add(name_len)?;
        let props_end = name_end.checked_add(prop_list_len)?;
        if end_offset > parent_end || props_end > end_offset || end_offset <= offset {
            return None;
        }
        let name = std::str::from_utf8(&self.bytes[name_start..name_end]).ok()?;

        match (section, name) {
            (FbxSection::Root, "Objects") => {
                let mut child_off = props_end;
                while child_off < end_offset && !self.mesh.truncated {
                    let Some(next) =
                        self.walk_node(child_off, end_offset, depth + 1, FbxSection::Objects, None)
                    else {
                        break;
                    };
                    if next <= child_off {
                        break;
                    }
                    child_off = next;
                }
            }
            (FbxSection::Objects, "Geometry") => {
                let mut local_geom = FbxGeometryAcc::default();
                let mut child_off = props_end;
                while child_off < end_offset && !self.mesh.truncated {
                    let Some(next) = self.walk_node(
                        child_off,
                        end_offset,
                        depth + 1,
                        FbxSection::Geometry,
                        Some(&mut local_geom),
                    ) else {
                        break;
                    };
                    if next <= child_off {
                        break;
                    }
                    child_off = next;
                }
                append_fbx_geometry(&mut self.mesh, &local_geom, self.limits);
            }
            (FbxSection::Geometry, "Vertices") if num_props >= 1 => {
                if let Some(g) = geom
                    && let Some(verts) =
                        self.decode_fbx_vertices_prop(&self.bytes[name_end..props_end])
                {
                    g.vertices = verts;
                }
            }
            (FbxSection::Geometry, "PolygonVertexIndex") if num_props >= 1 => {
                if let Some(g) = geom
                    && let Some(indices) =
                        self.decode_fbx_indices_prop(&self.bytes[name_end..props_end])
                {
                    g.poly_indices = indices;
                }
            }
            _ => {}
        }

        Some(end_offset)
    }

    fn decode_fbx_array(&mut self, props: &[u8]) -> Option<(u8, Vec<u8>)> {
        if props.len() < 13 {
            return None;
        }
        let type_code = props[0];
        let elem_size = match type_code {
            b'd' | b'l' => 8usize,
            b'f' | b'i' => 4usize,
            _ => return None,
        };
        let array_len = u32::from_le_bytes([props[1], props[2], props[3], props[4]]) as usize;
        let encoding = u32::from_le_bytes([props[5], props[6], props[7], props[8]]);
        let comp_len = u32::from_le_bytes([props[9], props[10], props[11], props[12]]) as usize;
        let expected_bytes = array_len.checked_mul(elem_size)?;
        if expected_bytes > self.remaining_budget {
            return None;
        }
        let payload = props.get(13..13usize.checked_add(comp_len)?)?;
        let raw = match encoding {
            0 => {
                if payload.len() != expected_bytes {
                    return None;
                }
                self.remaining_budget = self.remaining_budget.saturating_sub(payload.len());
                payload.to_vec()
            }
            1 => {
                // Bounded zlib decompression (zip-bomb safe): charge produced bytes
                // unconditionally even when decompression errors or mismatches `expected_bytes`
                // so repeated malformed arrays cannot bypass `remaining_budget`.
                check_model3d_deadline();
                let mut out = Vec::with_capacity(expected_bytes.min(4 * 1024 * 1024));
                let read_res = flate2::read::ZlibDecoder::new(payload)
                    .take(expected_bytes as u64 + 1)
                    .read_to_end(&mut out);
                self.remaining_budget = self.remaining_budget.saturating_sub(out.len());
                check_model3d_deadline();
                read_res.ok()?;
                if out.len() != expected_bytes {
                    return None;
                }
                out
            }
            _ => return None,
        };
        Some((type_code, raw))
    }

    fn decode_fbx_vertices_prop(&mut self, props: &[u8]) -> Option<Vec<[f32; 3]>> {
        let (code, raw) = self.decode_fbx_array(props)?;
        let cap_verts = self
            .limits
            .max_vertices
            .saturating_sub(self.mesh.vertices.len());
        match code {
            b'd' => {
                let count = (raw.len() / 24).min(cap_verts + 1);
                let mut out = Vec::with_capacity(count.min(65_536));
                for chunk in raw.as_chunks::<24>().0.iter().take(cap_verts) {
                    let x = f64::from_le_bytes(chunk[0..8].try_into().ok()?) as f32;
                    let y = f64::from_le_bytes(chunk[8..16].try_into().ok()?) as f32;
                    let z = f64::from_le_bytes(chunk[16..24].try_into().ok()?) as f32;
                    out.push([x, y, z]);
                }
                if raw.len() / 24 > cap_verts {
                    self.mesh.truncated = true;
                }
                Some(out)
            }
            b'f' => {
                let count = (raw.len() / 12).min(cap_verts + 1);
                let mut out = Vec::with_capacity(count.min(65_536));
                for chunk in raw.as_chunks::<12>().0.iter().take(cap_verts) {
                    let x = f32::from_le_bytes(chunk[0..4].try_into().ok()?);
                    let y = f32::from_le_bytes(chunk[4..8].try_into().ok()?);
                    let z = f32::from_le_bytes(chunk[8..12].try_into().ok()?);
                    out.push([x, y, z]);
                }
                if raw.len() / 12 > cap_verts {
                    self.mesh.truncated = true;
                }
                Some(out)
            }
            _ => None,
        }
    }

    fn decode_fbx_indices_prop(&mut self, props: &[u8]) -> Option<Vec<i32>> {
        let (code, raw) = self.decode_fbx_array(props)?;
        let max_idx_entries = self.limits.max_triangles.saturating_mul(4);
        match code {
            b'i' => {
                let count = (raw.len() / 4).min(max_idx_entries);
                let mut out = Vec::with_capacity(count.min(65_536));
                for chunk in raw.as_chunks::<4>().0.iter().take(max_idx_entries) {
                    out.push(i32::from_le_bytes(*chunk));
                }
                Some(out)
            }
            b'l' => {
                let count = (raw.len() / 8).min(max_idx_entries);
                let mut out = Vec::with_capacity(count.min(65_536));
                for chunk in raw.as_chunks::<8>().0.iter().take(max_idx_entries) {
                    let v = i64::from_le_bytes(*chunk);
                    out.push(i32::try_from(v).ok()?);
                }
                Some(out)
            }
            _ => None,
        }
    }
}

fn looks_like_fbx_ascii(bytes: &[u8]) -> bool {
    let prefix = &bytes[..bytes.len().min(4096)];
    let Ok(s) = std::str::from_utf8(prefix) else {
        return false;
    };
    s.contains("FBXHeaderExtension:") || s.contains("; FBX") || s.contains("Geometry:")
}

fn parse_fbx_ascii(bytes: &[u8], limits: ParseLimits) -> Option<Mesh> {
    if bytes.iter().take(1024).any(|&b| b == 0) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut mesh = Mesh::new(Model3dFormat::FbxAscii);

    let mut pos = 0usize;
    let total = text.len();
    let mut blocks_checked = 0usize;

    while pos < total && !mesh.truncated {
        blocks_checked += 1;
        if blocks_checked.is_multiple_of(256) {
            check_model3d_deadline();
        }
        let Some(rel) = text[pos..].find("Geometry:") else {
            break;
        };
        let geom_header = pos + rel;
        let Some(open_rel) = text[geom_header..].find('{') else {
            break;
        };
        let body_start = geom_header + open_rel + 1;
        let Some(body_end) = find_matching_brace(text, body_start, limits.max_recursion_depth)
        else {
            break;
        };
        let block = &text[body_start..body_end];
        let mut geom = FbxGeometryAcc::default();

        if let Some(v_body) = extract_fbx_ascii_array(block, "Vertices:") {
            let cap_verts = limits.max_vertices.saturating_sub(mesh.vertices.len());
            let mut floats = Vec::new();
            for tok in v_body.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
                if tok.is_empty() {
                    continue;
                }
                if let Ok(v) = tok.parse::<f64>() {
                    floats.push(v as f32);
                    if floats.len() >= cap_verts.saturating_mul(3) {
                        mesh.truncated = true;
                        break;
                    }
                }
            }
            for tri in floats.as_chunks::<3>().0 {
                geom.vertices.push([tri[0], tri[1], tri[2]]);
            }
        }

        if let Some(i_body) = extract_fbx_ascii_array(block, "PolygonVertexIndex:") {
            let max_entries = limits.max_triangles.saturating_mul(4);
            for tok in i_body.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
                if tok.is_empty() {
                    continue;
                }
                if let Ok(v) = tok.parse::<i32>() {
                    geom.poly_indices.push(v);
                    if geom.poly_indices.len() >= max_entries {
                        mesh.truncated = true;
                        break;
                    }
                }
            }
        }

        append_fbx_geometry(&mut mesh, &geom, limits);
        pos = body_end + 1;
    }

    (!mesh.triangles.is_empty()).then_some(mesh)
}

fn find_matching_brace(text: &str, after_open: usize, max_depth: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut in_string = false;
    let bytes = text.as_bytes();
    let mut i = after_open;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            in_string = !in_string;
        } else if !in_string {
            if b == b'{' {
                depth += 1;
                if depth > max_depth {
                    return None;
                }
            } else if b == b'}' {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

fn extract_fbx_ascii_array<'a>(block: &'a str, key: &str) -> Option<&'a str> {
    let start = block.find(key)? + key.len();
    let open = block[start..].find('{')? + start + 1;
    let close = block[open..].find('}')? + open;
    let inner = &block[open..close];
    if let Some(a_pos) = inner.find("a:") {
        Some(&inner[a_pos + 2..])
    } else {
        Some(inner)
    }
}

fn append_fbx_geometry(mesh: &mut Mesh, geom: &FbxGeometryAcc, limits: ParseLimits) {
    if geom.vertices.is_empty() || geom.poly_indices.is_empty() {
        return;
    }
    let base_vertex = mesh.vertices.len();
    let remaining_verts = limits.max_vertices.saturating_sub(base_vertex);
    let take_verts = geom.vertices.len().min(remaining_verts);
    if take_verts < geom.vertices.len() {
        mesh.truncated = true;
    }
    if take_verts == 0 {
        mesh.truncated = true;
        return;
    }
    mesh.vertices
        .extend_from_slice(&geom.vertices[..take_verts]);

    let mut poly: Vec<usize> = Vec::with_capacity(8);
    for &raw_idx in &geom.poly_indices {
        let end_of_poly = raw_idx < 0;
        let actual = if end_of_poly { !raw_idx } else { raw_idx };
        if actual >= 0 && poly.len() < MAX_FACE_VERTICES {
            poly.push(actual as usize);
        }
        if end_of_poly {
            if poly.len() >= 3 {
                let valid = poly
                    .iter()
                    .all(|&i| i < take_verts && is_finite_vec3(mesh.vertices[base_vertex + i]));
                if valid {
                    for k in 1..(poly.len() - 1) {
                        if mesh.triangles.len() >= limits.max_triangles {
                            mesh.truncated = true;
                            break;
                        }
                        if let (Ok(a), Ok(b), Ok(c)) = (
                            u32::try_from(base_vertex + poly[0]),
                            u32::try_from(base_vertex + poly[k]),
                            u32::try_from(base_vertex + poly[k + 1]),
                        ) {
                            mesh.triangles.push([a, b, c]);
                        }
                    }
                }
            }
            poly.clear();
            if mesh.truncated {
                break;
            }
        }
    }
}

// -----------------------------------------------------------------------------------------------
// 5. Studio Software Turntable Rasterizer (Z-Buffer + 3-Point Lighting + Grid + Wireframe)
// -----------------------------------------------------------------------------------------------

fn render_mesh_preview(mesh: &Mesh, max_edge: u32, camera: CameraView) -> Option<RenderedModel3d> {
    let metadata = mesh.metadata()?;
    let width = max_edge.clamp(64, MAX_MODEL3D_DIMENSION);
    let height = ((u64::from(width) * 3) / 4).max(48) as u32;

    let center = [
        (f64::from(metadata.bounds_min[0]) + f64::from(metadata.bounds_max[0])) * 0.5,
        (f64::from(metadata.bounds_min[1]) + f64::from(metadata.bounds_max[1])) * 0.5,
        (f64::from(metadata.bounds_min[2]) + f64::from(metadata.bounds_max[2])) * 0.5,
    ];
    let mut radius_sq = 0.0f64;
    for tri in &mesh.triangles {
        for &idx in tri {
            if let Some(&v) = mesh.vertices.get(idx as usize)
                && is_finite_vec3(v)
            {
                let dx = f64::from(v[0]) - center[0];
                let dy = f64::from(v[1]) - center[1];
                let dz = f64::from(v[2]) - center[2];
                let d2 = dx * dx + dy * dy + dz * dz;
                if d2 > radius_sq {
                    radius_sq = d2;
                }
            }
        }
    }
    let radius = radius_sq.sqrt();
    if !radius.is_finite() || radius < 1e-9 {
        return None;
    }
    let inv_r = 1.0 / radius;

    let az_deg = if camera.azimuth_deg.is_finite() {
        camera.azimuth_deg
    } else {
        0.0
    };
    let el_deg = if camera.elevation_deg.is_finite() {
        camera.elevation_deg
    } else {
        0.0
    };
    let az = az_deg.to_radians();
    let el = el_deg.clamp(-85.0, 85.0).to_radians();
    let (sin_az, cos_az) = az.sin_cos();
    let (sin_el, cos_el) = el.sin_cos();

    let cam_dist = 2.85f32;
    let focal = (height as f32) * 0.96;
    let cx = (width as f32) * 0.5;
    let cy = (height as f32) * 0.52;

    let world_to_cam = |p: [f32; 3]| -> [f32; 3] {
        // Orbit around Y by -az, then tilt around X by +el.
        let x1 = p[0] * cos_az - p[2] * sin_az;
        let y1 = p[1];
        let z1 = p[0] * sin_az + p[2] * cos_az;

        let x2 = x1;
        let y2 = y1 * cos_el - z1 * sin_el;
        let z2 = y1 * sin_el + z1 * cos_el;
        // Camera looks along -Z from +cam_dist; convert to positive depth `cam_dist - z2`.
        [x2, y2, cam_dist - z2]
    };

    let project = |cam: [f32; 3]| -> Option<[f32; 3]> {
        if !cam[0].is_finite() || !cam[1].is_finite() || !cam[2].is_finite() || cam[2] <= 0.15 {
            return None;
        }
        let inv_z = 1.0 / cam[2];
        let sx = cx + cam[0] * focal * inv_z;
        let sy = cy - cam[1] * focal * inv_z;
        if !sx.is_finite() || !sy.is_finite() {
            return None;
        }
        Some([sx, sy, cam[2]])
    };

    // Paint obsidian studio backdrop gradient with subtle center radial spotlight.
    let mut canvas = RgbImage::new(width, height);
    let w_f = width as f32;
    let h_f = height as f32;
    for y in 0..height {
        let v = y as f32 / h_f;
        let base_r = 16.0 + 13.0 * v;
        let base_g = 18.0 + 14.0 * v;
        let base_b = 24.0 + 17.0 * v;
        let dy = (y as f32 - cy) / h_f;
        for x in 0..width {
            let dx = (x as f32 - cx) / w_f;
            let glow = (1.0 - (dx * dx * 2.2 + dy * dy * 2.6).sqrt()).max(0.0);
            let boost = glow * glow * 22.0;
            canvas.put_pixel(
                x,
                y,
                Rgb([
                    (base_r + boost * 0.85).clamp(0.0, 255.0) as u8,
                    (base_g + boost * 0.92).clamp(0.0, 255.0) as u8,
                    (base_b + boost * 1.12).clamp(0.0, 255.0) as u8,
                ]),
            );
        }
    }

    let mut zbuf = vec![f32::INFINITY; (width as usize) * (height as usize)];

    // Draw subtle studio floor grid beneath the model's resting Y plane.
    if camera.show_grid {
        let y_floor = (((f64::from(metadata.bounds_min[1]) - center[1]) * inv_r) as f32 - 0.02)
            .clamp(-1.05, 0.2);
        let grid_extent = 1.4f32;
        let steps = 8i32;
        let step_sz = (grid_extent * 2.0) / (steps as f32);
        for i in -steps / 2..=steps / 2 {
            let coord = (i as f32) * step_sz;
            let is_axis = i == 0;
            let color = if is_axis {
                [76u8, 86, 108]
            } else {
                [46u8, 52, 66]
            };
            // Line along Z
            draw_3d_line(
                &mut canvas,
                &mut zbuf,
                world_to_cam([coord, y_floor, -grid_extent]),
                world_to_cam([coord, y_floor, grid_extent]),
                &project,
                color,
                0.0,
            );
            // Line along X
            draw_3d_line(
                &mut canvas,
                &mut zbuf,
                world_to_cam([-grid_extent, y_floor, coord]),
                world_to_cam([grid_extent, y_floor, coord]),
                &project,
                color,
                0.0,
            );
        }
    }

    // Pre-transform vertices into camera space once so shared vertices aren't re-projected.
    let mut cam_verts: Vec<[f32; 3]> = Vec::with_capacity(mesh.vertices.len());
    let mut proj_verts: Vec<Option<[f32; 3]>> = Vec::with_capacity(mesh.vertices.len());
    for &v in &mesh.vertices {
        if is_finite_vec3(v) {
            let n = [
                ((f64::from(v[0]) - center[0]) * inv_r) as f32,
                ((f64::from(v[1]) - center[1]) * inv_r) as f32,
                ((f64::from(v[2]) - center[2]) * inv_r) as f32,
            ];
            let cv = world_to_cam(n);
            proj_verts.push(project(cv));
            cam_verts.push(cv);
        } else {
            cam_verts.push([0.0, 0.0, -1.0]);
            proj_verts.push(None);
        }
    }

    // Studio 3-point lights in camera space (camera sits at origin looking down +Z depth).
    let key_dir = normalize3([0.52, 0.72, -0.46]);
    let fill_dir = normalize3([-0.68, 0.24, -0.69]);
    let rim_dir = normalize3([0.0, 0.56, 0.83]);
    let view_dir = [0.0f32, 0.0, -1.0];
    let half_key = normalize3([
        key_dir[0] + view_dir[0],
        key_dir[1] + view_dir[1],
        key_dir[2] + view_dir[2],
    ]);

    let w_i = width as i32;
    let h_i = height as i32;
    let mut pixel_work_budget: u64 = 0;

    for (tri_idx, &[ia, ib, ic]) in mesh.triangles.iter().enumerate() {
        if tri_idx.is_multiple_of(128) {
            check_model3d_deadline();
        }
        let (Some(pa), Some(pb), Some(pc)) = (
            proj_verts.get(ia as usize).copied().flatten(),
            proj_verts.get(ib as usize).copied().flatten(),
            proj_verts.get(ic as usize).copied().flatten(),
        ) else {
            continue;
        };

        let ca = cam_verts[ia as usize];
        let cb = cam_verts[ib as usize];
        let cc = cam_verts[ic as usize];
        let e1 = [cb[0] - ca[0], cb[1] - ca[1], cb[2] - ca[2]];
        let e2 = [cc[0] - ca[0], cc[1] - ca[1], cc[2] - ca[2]];
        let mut n = cross3(e1, e2);
        let nlen = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        if nlen < 1e-12 {
            continue;
        }
        n = [n[0] / nlen, n[1] / nlen, n[2] / nlen];
        // Two-sided shading: orient normal toward camera (-Z in our depth-positive cam frame).
        if n[2] > 0.0 {
            n = [-n[0], -n[1], -n[2]];
        }

        let color = if camera.wireframe {
            // Subtle dark slate silhouette beneath the crisp cyan wireframe overlay.
            let key = dot3(n, key_dir).max(0.0);
            let shade = 0.14 + key * 0.22;
            [
                (shade * 145.0).clamp(0.0, 255.0) as u8,
                (shade * 165.0).clamp(0.0, 255.0) as u8,
                (shade * 195.0).clamp(0.0, 255.0) as u8,
            ]
        } else {
            let key = dot3(n, key_dir).max(0.0);
            let fill = dot3(n, fill_dir).max(0.0);
            let rim =
                (1.0 - (-n[2]).clamp(0.0, 1.0)).powi(2) * (0.45 + 0.55 * dot3(n, rim_dir).max(0.0));
            let spec = dot3(n, half_key).max(0.0).powi(20) * 0.24;

            let r = 0.16 * 0.80 + key * 0.78 * 0.88 + fill * 0.26 * 0.68 + rim * 0.30 + spec;
            let g = 0.16 * 0.83 + key * 0.78 * 0.86 + fill * 0.26 * 0.78 + rim * 0.36 + spec;
            let b = 0.16 * 0.90 + key * 0.78 * 0.84 + fill * 0.26 * 0.94 + rim * 0.48 + spec;
            [
                (r * 238.0).clamp(0.0, 255.0) as u8,
                (g * 238.0).clamp(0.0, 255.0) as u8,
                (b * 242.0).clamp(0.0, 255.0) as u8,
            ]
        };

        rasterize_triangle(
            &mut canvas,
            &mut zbuf,
            w_i,
            h_i,
            pa,
            pb,
            pc,
            color,
            &mut pixel_work_budget,
        );
    }

    if camera.wireframe {
        let wire_color = [110u8, 204, 255];
        for (tri_idx, &[ia, ib, ic]) in mesh.triangles.iter().enumerate() {
            if tri_idx.is_multiple_of(128) {
                check_model3d_deadline();
            }
            let (Some(ca), Some(cb), Some(cc)) = (
                cam_verts.get(ia as usize).copied(),
                cam_verts.get(ib as usize).copied(),
                cam_verts.get(ic as usize).copied(),
            ) else {
                continue;
            };
            draw_3d_line(&mut canvas, &mut zbuf, ca, cb, &project, wire_color, 0.008);
            draw_3d_line(&mut canvas, &mut zbuf, cb, cc, &project, wire_color, 0.008);
            draw_3d_line(&mut canvas, &mut zbuf, cc, ca, &project, wire_color, 0.008);
        }
    }

    Some(RenderedModel3d {
        image: DynamicImage::ImageRgb8(canvas),
        metadata,
    })
}

/// Check the per-model render deadline roughly every 256K tested raster pixels so high-overdraw
/// full-screen triangle stacks abort promptly.
const RASTER_DEADLINE_PIXEL_STEP: u64 = 262_144;

#[allow(clippy::too_many_arguments)]
fn rasterize_triangle(
    canvas: &mut RgbImage,
    zbuf: &mut [f32],
    width: i32,
    height: i32,
    a: [f32; 3],
    b: [f32; 3],
    c: [f32; 3],
    color: [u8; 3],
    pixel_work_budget: &mut u64,
) {
    let min_x = a[0].min(b[0]).min(c[0]).floor().max(0.0) as i32;
    let max_x = a[0].max(b[0]).max(c[0]).ceil().min((width - 1) as f32) as i32;
    let min_y = a[1].min(b[1]).min(c[1]).floor().max(0.0) as i32;
    let max_y = a[1].max(b[1]).max(c[1]).ceil().min((height - 1) as f32) as i32;
    if min_x > max_x || min_y > max_y {
        return;
    }

    let area = edge_fn(a, b, c[0], c[1]);
    if area.abs() < 1e-4 {
        return;
    }
    let inv_area = 1.0 / area;
    let sign = if area > 0.0 { 1.0f32 } else { -1.0f32 };
    let w_usize = width as usize;
    let row_span = (max_x - min_x + 1) as u64;

    for y in min_y..=max_y {
        *pixel_work_budget = pixel_work_budget.saturating_add(row_span);
        if *pixel_work_budget >= RASTER_DEADLINE_PIXEL_STEP {
            *pixel_work_budget = 0;
            check_model3d_deadline();
        }
        let py = y as f32 + 0.5;
        let row_off = (y as usize) * w_usize;
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let w0 = edge_fn(b, c, px, py) * sign;
            if w0 < 0.0 {
                continue;
            }
            let w1 = edge_fn(c, a, px, py) * sign;
            if w1 < 0.0 {
                continue;
            }
            let w2 = edge_fn(a, b, px, py) * sign;
            if w2 < 0.0 {
                continue;
            }
            let l0 = w0 * sign * inv_area;
            let l1 = w1 * sign * inv_area;
            let l2 = w2 * sign * inv_area;
            let z = l0 * a[2] + l1 * b[2] + l2 * c[2];
            let idx = row_off + (x as usize);
            if z < zbuf[idx] {
                zbuf[idx] = z;
                canvas.put_pixel(x as u32, y as u32, Rgb(color));
            }
        }
    }
}

fn draw_3d_line(
    canvas: &mut RgbImage,
    zbuf: &mut [f32],
    a_cam: [f32; 3],
    b_cam: [f32; 3],
    project: &impl Fn([f32; 3]) -> Option<[f32; 3]>,
    color: [u8; 3],
    z_bias: f32,
) {
    let (Some(pa), Some(pb)) = (project(a_cam), project(b_cam)) else {
        return;
    };
    let dx = pb[0] - pa[0];
    let dy = pb[1] - pa[1];
    let steps = dx.abs().max(dy.abs()).ceil() as i32;
    let (w, h) = (canvas.width() as i32, canvas.height() as i32);
    if steps <= 0 || steps > (w + h) * 2 {
        return;
    }
    let w_usize = w as usize;
    let inv_steps = 1.0 / (steps as f32);
    for s in 0..=steps {
        let t = (s as f32) * inv_steps;
        let x = (pa[0] + dx * t).round() as i32;
        let y = (pa[1] + dy * t).round() as i32;
        if x < 0 || y < 0 || x >= w || y >= h {
            continue;
        }
        let z = pa[2] + (pb[2] - pa[2]) * t - z_bias;
        let idx = (y as usize) * w_usize + (x as usize);
        if z < zbuf[idx] {
            zbuf[idx] = z;
            canvas.put_pixel(x as u32, y as u32, Rgb(color));
        }
    }
}

#[inline]
fn edge_fn(a: [f32; 3], b: [f32; 3], px: f32, py: f32) -> f32 {
    (px - a[0]) * (b[1] - a[1]) - (py - a[1]) * (b[0] - a[0])
}

#[inline]
fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn normalize3(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > 1e-9 {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        [0.0, 0.0, 1.0]
    }
}

// -----------------------------------------------------------------------------------------------
// Unit Tests (All 5 Formats + Security / Bounds Guards)
// -----------------------------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write as _;

    /// Minimal valid unit cube (8 vertices, 12 triangles) as Wavefront OBJ.
    pub(crate) fn synthetic_obj_cube() -> Vec<u8> {
        b"# Suzaku synthetic test cube
v -1 -1 -1
v  1 -1 -1
v  1  1 -1
v -1  1 -1
v -1 -1  1
v  1 -1  1
v  1  1  1
v -1  1  1
f 1/1/1 2/2/1 3/3/1 4/4/1
f 5//2 6//2 7//2 8//2
f -8 -7 -3 -4
f 2 6 7 3
f 4 3 7 8
f 1 5 8 4
"
        .to_vec()
    }

    /// Minimal valid binary STL (tetrahedron, 4 facets; header intentionally begins with `"solid "`
    /// to verify binary-vs-ASCII disambiguation).
    pub(crate) fn synthetic_stl_binary() -> Vec<u8> {
        let tris: [[[f32; 3]; 3]; 4] = [
            [[0.0, 1.0, 0.0], [-1.0, -1.0, 1.0], [1.0, -1.0, 1.0]],
            [[0.0, 1.0, 0.0], [1.0, -1.0, 1.0], [0.0, -1.0, -1.0]],
            [[0.0, 1.0, 0.0], [0.0, -1.0, -1.0], [-1.0, -1.0, 1.0]],
            [[-1.0, -1.0, 1.0], [0.0, -1.0, -1.0], [1.0, -1.0, 1.0]],
        ];
        let mut out = vec![0u8; 80];
        out[0..11].copy_from_slice(b"solid trick");
        out.extend_from_slice(&(tris.len() as u32).to_le_bytes());
        for tri in tris {
            out.extend_from_slice(&[0u8; 12]); // normal
            for v in tri {
                for f in v {
                    out.extend_from_slice(&f.to_le_bytes());
                }
            }
            out.extend_from_slice(&0u16.to_le_bytes());
        }
        out
    }

    /// Minimal valid ASCII STL tetrahedron.
    pub(crate) fn synthetic_stl_ascii() -> Vec<u8> {
        b"solid tetra
  facet normal 0 0 1
    outer loop
      vertex 0 1 0
      vertex -1 -1 1
      vertex 1 -1 1
    endloop
  endfacet
  facet normal 1 0 0
    outer loop
      vertex 0 1 0
      vertex 1 -1 1
      vertex 0 -1 -1
    endloop
  endfacet
  facet normal -1 0 0
    outer loop
      vertex 0 1 0
      vertex 0 -1 -1
      vertex -1 -1 1
    endloop
  endfacet
  facet normal 0 -1 0
    outer loop
      vertex -1 -1 1
      vertex 0 -1 -1
      vertex 1 -1 1
    endloop
  endfacet
endsolid tetra
"
        .to_vec()
    }

    fn build_gltf_bin_payload() -> Vec<u8> {
        let positions: [[f32; 3]; 4] = [
            [0.0, 1.0, 0.0],
            [-1.0, -1.0, 1.0],
            [1.0, -1.0, 1.0],
            [0.0, -1.0, -1.0],
        ];
        let indices: [u16; 12] = [0, 1, 2, 0, 2, 3, 0, 3, 1, 1, 3, 2];
        let mut bin = Vec::new();
        for p in positions {
            for f in p {
                bin.extend_from_slice(&f.to_le_bytes());
            }
        }
        for idx in indices {
            bin.extend_from_slice(&idx.to_le_bytes());
        }
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        bin
    }

    /// Minimal valid GLB 2.0 (JSON + BIN chunks with node TRS transform).
    pub(crate) fn synthetic_glb() -> Vec<u8> {
        let bin = build_gltf_bin_payload();
        let json = serde_json::json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": [{ "mesh": 0, "translation": [0.0, 0.25, 0.0], "scale": [1.2, 1.2, 1.2] }],
            "meshes": [{
                "primitives": [{
                    "attributes": { "POSITION": 0 },
                    "indices": 1
                }]
            }],
            "buffers": [{ "byteLength": bin.len() }],
            "bufferViews": [
                { "buffer": 0, "byteOffset": 0, "byteLength": 48 },
                { "buffer": 0, "byteOffset": 48, "byteLength": 24 }
            ],
            "accessors": [
                { "bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3" },
                { "bufferView": 1, "componentType": 5123, "count": 12, "type": "SCALAR" }
            ]
        });
        let mut json_bytes = serde_json::to_vec(&json).expect("json");
        while !json_bytes.len().is_multiple_of(4) {
            json_bytes.push(b' ');
        }
        let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(b"glTF");
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&(total_len as u32).to_le_bytes());
        out.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
        out.extend_from_slice(&json_bytes);
        out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        out.extend_from_slice(&0x004E_4942u32.to_le_bytes());
        out.extend_from_slice(&bin);
        out
    }

    fn encode_base64_test(data: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in data.chunks(3) {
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

    /// Minimal valid JSON glTF 2.0 with embedded base64 data URI buffer.
    pub(crate) fn synthetic_gltf_embedded() -> Vec<u8> {
        let bin = build_gltf_bin_payload();
        let uri = format!(
            "data:application/octet-stream;base64,{}",
            encode_base64_test(&bin)
        );
        let json = serde_json::json!({
            "asset": { "version": "2.0" },
            "meshes": [{
                "primitives": [{
                    "attributes": { "POSITION": 0 },
                    "indices": 1
                }]
            }],
            "buffers": [{ "uri": uri, "byteLength": bin.len() }],
            "bufferViews": [
                { "buffer": 0, "byteOffset": 0, "byteLength": 48 },
                { "buffer": 0, "byteOffset": 48, "byteLength": 24 }
            ],
            "accessors": [
                { "bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3" },
                { "bufferView": 1, "componentType": 5123, "count": 12, "type": "SCALAR" }
            ]
        });
        serde_json::to_vec(&json).expect("gltf json")
    }

    fn build_fbx_node(
        name: &str,
        props: &[u8],
        num_props: u32,
        children: &[u8],
        base_offset: usize,
        is_64bit: bool,
    ) -> Vec<u8> {
        let header_len = if is_64bit { 25 } else { 13 };
        let null_len = if is_64bit { 25 } else { 13 };
        let has_children = !children.is_empty();
        let end_offset = base_offset
            + header_len
            + name.len()
            + props.len()
            + children.len()
            + if has_children { null_len } else { 0 };
        let mut out = Vec::new();
        if is_64bit {
            out.extend_from_slice(&(end_offset as u64).to_le_bytes());
            out.extend_from_slice(&(num_props as u64).to_le_bytes());
            out.extend_from_slice(&(props.len() as u64).to_le_bytes());
        } else {
            out.extend_from_slice(&(end_offset as u32).to_le_bytes());
            out.extend_from_slice(&num_props.to_le_bytes());
            out.extend_from_slice(&(props.len() as u32).to_le_bytes());
        }
        out.push(name.len() as u8);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(props);
        out.extend_from_slice(children);
        if has_children {
            out.extend_from_slice(&vec![0u8; null_len]);
        }
        out
    }

    fn build_fbx_array_prop(
        type_code: u8,
        array_len: u32,
        raw: &[u8],
        compressed: bool,
    ) -> Vec<u8> {
        let payload = if compressed {
            let mut enc =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(raw).expect("zlib");
            enc.finish().expect("zlib finish")
        } else {
            raw.to_vec()
        };
        let mut out = Vec::with_capacity(13 + payload.len());
        out.push(type_code);
        out.extend_from_slice(&array_len.to_le_bytes());
        out.extend_from_slice(&(if compressed { 1u32 } else { 0u32 }).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    /// Minimal valid Binary FBX 7.4 (32-bit) or 7.5 (64-bit) with optional zlib compression.
    pub(crate) fn synthetic_fbx_binary(version: u32, compressed: bool) -> Vec<u8> {
        let is_64bit = version >= 7500;
        let header_len = if is_64bit { 25 } else { 13 };
        let null_len = if is_64bit { 25 } else { 13 };

        let verts: [f64; 12] = [
            0.0, 1.0, 0.0, //
            -1.0, -1.0, 1.0, //
            1.0, -1.0, 1.0, //
            0.0, -1.0, -1.0,
        ];
        let mut verts_raw = Vec::new();
        for f in verts {
            verts_raw.extend_from_slice(&f.to_le_bytes());
        }
        // Negative bitwise-NOT terminates each polygon (`!2 == -3`, `!3 == -4`, `!1 == -2`).
        let poly_idx: [i32; 12] = [0, 1, !2, 0, 2, !3, 0, 3, !1, 1, 3, !2];
        let mut idx_raw = Vec::new();
        for i in poly_idx {
            idx_raw.extend_from_slice(&i.to_le_bytes());
        }

        let verts_prop = build_fbx_array_prop(b'd', verts.len() as u32, &verts_raw, compressed);
        let idx_prop = build_fbx_array_prop(b'i', poly_idx.len() as u32, &idx_raw, compressed);

        let objects_off = 27usize;
        let geom_off = objects_off + header_len + "Objects".len();
        let verts_off = geom_off + header_len + "Geometry".len();
        let verts_node = build_fbx_node("Vertices", &verts_prop, 1, &[], verts_off, is_64bit);
        let idx_off = verts_off + verts_node.len();
        let idx_node = build_fbx_node("PolygonVertexIndex", &idx_prop, 1, &[], idx_off, is_64bit);
        let mut geom_children = Vec::new();
        geom_children.extend_from_slice(&verts_node);
        geom_children.extend_from_slice(&idx_node);
        let geom_node = build_fbx_node("Geometry", &[], 0, &geom_children, geom_off, is_64bit);
        let objects_node = build_fbx_node("Objects", &[], 0, &geom_node, objects_off, is_64bit);

        let mut out = Vec::new();
        out.extend_from_slice(FBX_BINARY_MAGIC);
        out.extend_from_slice(&version.to_le_bytes());
        out.extend_from_slice(&objects_node);
        out.extend_from_slice(&vec![0u8; null_len]);
        out
    }

    /// Minimal valid ASCII FBX.
    pub(crate) fn synthetic_fbx_ascii() -> Vec<u8> {
        b"; FBX 7.4.0 project file
FBXHeaderExtension:  {
    FBXHeaderVersion: 1003
}
Objects:  {
    Geometry: 1001, \"Geometry::Tetra\", \"Mesh\" {
        Vertices: *12 {
            a: 0,1,0,-1,-1,1,1,-1,1,0,-1,-1
        }
        PolygonVertexIndex: *12 {
            a: 0,1,-3,0,2,-4,0,3,-2,1,3,-3
        }
    }
}
"
        .to_vec()
    }

    #[test]
    fn parses_and_renders_all_five_3d_formats() {
        let cases: [(&str, Vec<u8>, Model3dFormat, usize, usize); 7] = [
            ("cube.obj", synthetic_obj_cube(), Model3dFormat::Obj, 8, 12),
            (
                "tetra_bin.stl",
                synthetic_stl_binary(),
                Model3dFormat::StlBinary,
                4,
                4,
            ),
            (
                "tetra_ascii.stl",
                synthetic_stl_ascii(),
                Model3dFormat::StlAscii,
                4,
                4,
            ),
            ("tetra.glb", synthetic_glb(), Model3dFormat::Glb, 4, 4),
            (
                "tetra.gltf",
                synthetic_gltf_embedded(),
                Model3dFormat::Gltf,
                4,
                4,
            ),
            (
                "tetra_7400.fbx",
                synthetic_fbx_binary(7400, true),
                Model3dFormat::FbxBinary,
                4,
                4,
            ),
            (
                "tetra_ascii.fbx",
                synthetic_fbx_ascii(),
                Model3dFormat::FbxAscii,
                4,
                4,
            ),
        ];

        for (name, bytes, expected_fmt, expected_verts, expected_tris) in cases {
            let ext = name.rsplit('.').next();
            let rendered = render_model_preview_bytes(&bytes, ext, 256, CameraView::default())
                .unwrap_or_else(|| panic!("render {name}"));
            assert_eq!(rendered.metadata.format, expected_fmt, "{name}");
            assert_eq!(rendered.metadata.vertex_count, expected_verts, "{name}");
            assert_eq!(rendered.metadata.triangle_count, expected_tris, "{name}");
            assert_eq!(rendered.image.width(), 256, "{name}");
            assert_eq!(rendered.image.height(), 192, "{name}");
            // Verify the rendered image is non-uniform (model actually rasterized over studio bg).
            let rgb = rendered.image.to_rgb8();
            let bright_pixels = rgb
                .pixels()
                .filter(|p| p[0] > 120 || p[1] > 120 || p[2] > 120)
                .count();
            assert!(
                bright_pixels > 400,
                "{name} should draw shaded model pixels, got {bright_pixels}"
            );
        }

        // Also test 64-bit FBX v7500 uncompressed.
        let fbx75 = synthetic_fbx_binary(7500, false);
        let meta = inspect_model3d_bytes(&fbx75, Some("fbx")).expect("fbx 7500");
        assert_eq!(meta.format, Model3dFormat::FbxBinary);
        assert_eq!((meta.vertex_count, meta.triangle_count), (4, 4));
    }

    #[test]
    fn camera_angles_and_wireframe_produce_distinct_renders() {
        let obj = synthetic_obj_cube();
        let iso = render_model_preview_bytes(&obj, Some("obj"), 160, CameraView::iso())
            .expect("iso")
            .image
            .to_rgb8();
        let side = render_model_preview_bytes(&obj, Some("obj"), 160, CameraView::side())
            .expect("side")
            .image
            .to_rgb8();
        let mut wire_cam = CameraView::iso();
        wire_cam.wireframe = true;
        let wire = render_model_preview_bytes(&obj, Some("obj"), 160, wire_cam)
            .expect("wire")
            .image
            .to_rgb8();
        assert_ne!(
            iso.as_raw(),
            side.as_raw(),
            "different camera angles differ"
        );
        assert_ne!(
            iso.as_raw(),
            wire.as_raw(),
            "wireframe mode differs from shaded mode"
        );
    }

    #[test]
    fn gltf_sibling_bin_loads_plain_filename_and_rejects_traversal_and_symlinks() {
        let dir = tempfile::tempdir().expect("dir");
        let bin = build_gltf_bin_payload();
        std::fs::write(dir.path().join("mesh.bin"), &bin).expect("write mesh.bin");

        let make_gltf = |uri: &str| {
            serde_json::to_vec(&serde_json::json!({
                "asset": { "version": "2.0" },
                "meshes": [{
                    "primitives": [{ "attributes": { "POSITION": 0 }, "indices": 1 }]
                }],
                "buffers": [{ "uri": uri, "byteLength": bin.len() }],
                "bufferViews": [
                    { "buffer": 0, "byteOffset": 0, "byteLength": 48 },
                    { "buffer": 0, "byteOffset": 48, "byteLength": 24 }
                ],
                "accessors": [
                    { "bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3" },
                    { "bufferView": 1, "componentType": 5123, "count": 12, "type": "SCALAR" }
                ]
            }))
            .expect("json")
        };

        // 1. Valid sibling plain filename succeeds.
        let ok_gltf = dir.path().join("ok.gltf");
        std::fs::write(&ok_gltf, make_gltf("mesh.bin")).expect("write ok.gltf");
        let ok = render_model_preview_file(&ok_gltf, 128, CameraView::default()).expect("ok gltf");
        assert_eq!(ok.metadata.triangle_count, 4);

        // 2. Path traversal and absolute paths are strictly rejected.
        let parent_bin = dir.path().join("secret.bin");
        std::fs::write(&parent_bin, &bin).expect("write secret");
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).expect("sub");
        for bad_uri in [
            "../secret.bin",
            "..\\secret.bin",
            "/etc/passwd",
            &parent_bin.to_string_lossy(),
            "sub/mesh.bin",
            "file:///tmp/mesh.bin",
            "mesh%2Ebin",
        ] {
            let bad_path = sub.join("bad.gltf");
            std::fs::write(&bad_path, make_gltf(bad_uri)).expect("write bad");
            assert!(
                render_model_preview_file(&bad_path, 128, CameraView::default()).is_none(),
                "must reject unsafe glTF URI `{bad_uri}`"
            );
        }

        // 3. Symlinked sibling .bin is rejected via require_plain.
        #[cfg(unix)]
        {
            let link_bin = sub.join("linked.bin");
            std::os::unix::fs::symlink(&parent_bin, &link_bin).expect("symlink");
            let link_gltf = sub.join("linked.gltf");
            std::fs::write(&link_gltf, make_gltf("linked.bin")).expect("write linked");
            assert!(
                render_model_preview_file(&link_gltf, 128, CameraView::default()).is_none(),
                "must reject symlinked sibling .bin"
            );
        }
    }

    #[test]
    fn rejects_malformed_truncated_nan_and_fbx_zip_bomb_inputs() {
        // Empty / garbage / truncated inputs.
        for bad in [
            b"".as_slice(),
            b"not a 3d model",
            b"glTF\x02\x00\x00\x00\xff\xff\xff\x7f",
            b"Kaydara FBX Binary  \x00\x1A\x00\xE8\x1C\x00\x00\xff\xff",
        ] {
            assert!(render_model_preview_bytes(bad, None, 128, CameraView::default()).is_none());
        }

        // Binary STL claiming 10,000,000 facets in an 84-byte buffer -> rejected.
        let mut fake_stl = vec![0u8; 84];
        fake_stl[80..84].copy_from_slice(&10_000_000u32.to_le_bytes());
        assert!(
            render_model_preview_bytes(&fake_stl, Some("stl"), 128, CameraView::default())
                .is_none()
        );

        // NaN / Inf vertices only -> rejected cleanly without panicking.
        let nan_obj = b"v NaN 0 0\nv inf 1 0\nv 0 -inf 1\nf 1 2 3\n";
        assert!(
            render_model_preview_bytes(nan_obj, Some("obj"), 128, CameraView::default()).is_none()
        );

        // FBX zlib bomb: claim 100 MiB decompressed payload (> 64 MiB cap) -> rejected before alloc!
        let mut bomb_raw = Vec::new();
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        enc.write_all(&vec![0u8; 1024 * 1024]).expect("compress");
        let zdata = enc.finish().expect("finish");
        let mut prop = Vec::new();
        prop.push(b'd');
        prop.extend_from_slice(&(14_000_000u32).to_le_bytes()); // 14M * 8 = 112 MiB > 64 MiB
        prop.extend_from_slice(&1u32.to_le_bytes()); // zlib
        prop.extend_from_slice(&(zdata.len() as u32).to_le_bytes());
        prop.extend_from_slice(&zdata);
        let obj_off = 27usize;
        let geom_off = obj_off + 13 + "Objects".len();
        let verts_off = geom_off + 13 + "Geometry".len();
        let verts_node = build_fbx_node("Vertices", &prop, 1, &[], verts_off, false);
        let geom_node = build_fbx_node("Geometry", &[], 0, &verts_node, geom_off, false);
        let objects_node = build_fbx_node("Objects", &[], 0, &geom_node, obj_off, false);
        bomb_raw.extend_from_slice(FBX_BINARY_MAGIC);
        bomb_raw.extend_from_slice(&7400u32.to_le_bytes());
        bomb_raw.extend_from_slice(&objects_node);
        bomb_raw.extend_from_slice(&[0u8; 13]);
        assert!(
            render_model_preview_bytes(&bomb_raw, Some("fbx"), 128, CameraView::default())
                .is_none(),
            "FBX zlib bomb exceeding 64 MiB budget must be rejected"
        );

        // High triangle count cap enforcement via tight ParseLimits.
        let tight = ParseLimits {
            max_vertices: 500,
            max_triangles: 3,
            max_decompressed_bytes: 1024 * 1024,
            max_recursion_depth: 16,
        };
        let cube =
            parse_model3d(&synthetic_obj_cube(), Some("obj"), None, tight).expect("capped cube");
        assert_eq!(cube.triangles.len(), 3);
        assert!(cube.truncated);

        // Cyclic glTF node graph must not infinite-loop or overflow the stack.
        let bin = build_gltf_bin_payload();
        let uri = format!(
            "data:application/octet-stream;base64,{}",
            encode_base64_test(&bin)
        );
        let cyclic_gltf = serde_json::to_vec(&serde_json::json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": [
                { "children": [1], "mesh": 0 },
                { "children": [0] }
            ],
            "meshes": [{
                "primitives": [{ "attributes": { "POSITION": 0 }, "indices": 1 }]
            }],
            "buffers": [{ "uri": uri, "byteLength": bin.len() }],
            "bufferViews": [
                { "buffer": 0, "byteOffset": 0, "byteLength": 48 },
                { "buffer": 0, "byteOffset": 48, "byteLength": 24 }
            ],
            "accessors": [
                { "bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3" },
                { "bufferView": 1, "componentType": 5123, "count": 12, "type": "SCALAR" }
            ]
        }))
        .expect("cyclic");
        let rendered =
            render_model_preview_bytes(&cyclic_gltf, Some("gltf"), 128, CameraView::default())
                .expect("cyclic gltf breaks cycle cleanly");
        assert_eq!(rendered.metadata.triangle_count, 4);
    }

    #[test]
    fn gltf_diamond_dag_terminates_quickly_and_marks_truncated() {
        // 64-level diamond DAG: each node i has children [i+1, i+1] (2^63 paths if unguarded).
        let bin = build_gltf_bin_payload();
        let uri = format!(
            "data:application/octet-stream;base64,{}",
            encode_base64_test(&bin)
        );
        let mut nodes: Vec<serde_json::Value> = Vec::with_capacity(65);
        // Node 0 carries a real mesh so the returned mesh is non-empty after truncation.
        nodes.push(serde_json::json!({ "mesh": 0, "children": [1, 1] }));
        for i in 1..63usize {
            nodes.push(serde_json::json!({ "children": [i + 1, i + 1] }));
        }
        nodes.push(serde_json::json!({})); // Leaf 63 (no mesh, so triangle cap does not fire).

        let dag_gltf = serde_json::to_vec(&serde_json::json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": nodes,
            "meshes": [{
                "primitives": [{ "attributes": { "POSITION": 0 }, "indices": 1 }]
            }],
            "buffers": [{ "uri": uri, "byteLength": bin.len() }],
            "bufferViews": [
                { "buffer": 0, "byteOffset": 0, "byteLength": 48 },
                { "buffer": 0, "byteOffset": 48, "byteLength": 24 }
            ],
            "accessors": [
                { "bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3" },
                { "bufferView": 1, "componentType": 5123, "count": 12, "type": "SCALAR" }
            ]
        }))
        .expect("dag gltf");

        let started = Instant::now();
        let mesh = parse_model3d(&dag_gltf, Some("gltf"), None, ParseLimits::DEFAULT)
            .expect("diamond DAG terminates cleanly");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "64-level diamond DAG must terminate rapidly, took {:?}",
            started.elapsed()
        );
        assert!(
            mesh.truncated,
            "exceeding MAX_GLTF_ENTITIES node visits must mark mesh truncated"
        );
    }

    #[test]
    fn fbx_failed_zlib_arrays_still_charge_decompressed_budget() {
        // Each compressed array inflates to 4096 bytes while declaring array_len = 500 f64s
        // (expected_bytes = 4000), so every array fails `out.len() != expected_bytes`.
        // Verify failed arrays still decrement `remaining_budget` so repeated bombs are halted.
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        enc.write_all(&vec![0u8; 4096]).expect("compress");
        let zdata = enc.finish().expect("finish");
        let mut bad_prop = Vec::with_capacity(13 + zdata.len());
        bad_prop.push(b'd');
        bad_prop.extend_from_slice(&500u32.to_le_bytes()); // expected = 4000 bytes
        bad_prop.extend_from_slice(&1u32.to_le_bytes()); // encoding = zlib
        bad_prop.extend_from_slice(&(zdata.len() as u32).to_le_bytes());
        bad_prop.extend_from_slice(&zdata);

        let mut ctx = FbxBinaryCtx {
            bytes: &[],
            is_64bit: false,
            limits: ParseLimits {
                max_vertices: 500,
                max_triangles: 500,
                max_decompressed_bytes: 8_500,
                max_recursion_depth: 16,
            },
            remaining_budget: 8_500,
            nodes_visited: 0,
            mesh: Mesh::new(Model3dFormat::FbxBinary),
        };

        // Call 1: inflates 4001 bytes -> fails length check, charges 4001 -> remaining = 4499.
        assert!(ctx.decode_fbx_array(&bad_prop).is_none());
        assert_eq!(ctx.remaining_budget, 8_500 - 4_001);
        // Call 2: inflates 4001 bytes -> fails length check, charges 4001 -> remaining = 498.
        assert!(ctx.decode_fbx_array(&bad_prop).is_none());
        assert_eq!(ctx.remaining_budget, 8_500 - 8_002);
        // Call 3: expected_bytes (4000) > remaining_budget (498) -> rejected before decompression!
        assert!(ctx.decode_fbx_array(&bad_prop).is_none());
        assert_eq!(ctx.remaining_budget, 8_500 - 8_002);

        // Also test full multi-node Binary FBX containing 4 failed zlib Geometry blocks followed by
        // a valid Geometry block; once budget is drained, the later valid Geometry cannot decode.
        let mut fbx = Vec::new();
        fbx.extend_from_slice(FBX_BINARY_MAGIC);
        fbx.extend_from_slice(&7400u32.to_le_bytes());
        let obj_off = 27usize;
        let mut children = Vec::new();
        let mut cur_off = obj_off + 13 + "Objects".len();
        for _ in 0..4 {
            let verts_off = cur_off + 13 + "Geometry".len();
            let verts_node = build_fbx_node("Vertices", &bad_prop, 1, &[], verts_off, false);
            let geom_node = build_fbx_node("Geometry", &[], 0, &verts_node, cur_off, false);
            cur_off += geom_node.len();
            children.extend_from_slice(&geom_node);
        }
        let objects_node = build_fbx_node("Objects", &[], 0, &children, obj_off, false);
        fbx.extend_from_slice(&objects_node);
        fbx.extend_from_slice(&[0u8; 13]);
        let tight = ParseLimits {
            max_vertices: 500,
            max_triangles: 500,
            max_decompressed_bytes: 8_500,
            max_recursion_depth: 16,
        };
        assert!(parse_model3d(&fbx, Some("fbx"), None, tight).is_none());
    }

    #[test]
    fn isolated_file_probe_refuses_sibling_bin_even_when_plain() {
        let dir = tempfile::tempdir().expect("dir");
        let bin = build_gltf_bin_payload();
        std::fs::write(dir.path().join("mesh.bin"), &bin).expect("write mesh.bin");
        let sibling_gltf = serde_json::to_vec(&serde_json::json!({
            "asset": { "version": "2.0" },
            "meshes": [{
                "primitives": [{ "attributes": { "POSITION": 0 }, "indices": 1 }]
            }],
            "buffers": [{ "uri": "mesh.bin", "byteLength": bin.len() }],
            "bufferViews": [
                { "buffer": 0, "byteOffset": 0, "byteLength": 48 },
                { "buffer": 0, "byteOffset": 48, "byteLength": 24 }
            ],
            "accessors": [
                { "bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3" },
                { "bufferView": 1, "componentType": 5123, "count": 12, "type": "SCALAR" }
            ]
        }))
        .expect("json");
        let staged_sibling = dir.path().join("upload.partial");
        std::fs::write(&staged_sibling, &sibling_gltf).expect("write partial");
        assert!(
            render_model_preview_isolated_file(
                &staged_sibling,
                Some("gltf"),
                128,
                CameraView::default()
            )
            .is_none(),
            "isolated staged upload probe must never read sibling .bin files"
        );

        // Embedded data URI `.gltf` staged as `.partial` still renders when ext_hint is provided.
        let staged_embedded = dir.path().join("embedded.partial");
        std::fs::write(&staged_embedded, synthetic_gltf_embedded()).expect("write embedded");
        let ok = render_model_preview_isolated_file(
            &staged_embedded,
            Some("gltf"),
            128,
            CameraView::default(),
        )
        .expect("embedded staged gltf renders");
        assert_eq!(ok.metadata.triangle_count, 4);
    }

    #[test]
    fn camera_nan_inf_large_coords_truncation_and_raster_deadline_are_bounded() {
        let obj = synthetic_obj_cube();
        // 1. Non-finite CameraView angles sanitize to 0.0 and render cleanly without panics.
        for cam in [
            CameraView {
                azimuth_deg: f32::NAN,
                elevation_deg: f32::INFINITY,
                wireframe: false,
                show_grid: true,
            },
            CameraView {
                azimuth_deg: f32::NEG_INFINITY,
                elevation_deg: f32::NAN,
                wireframe: true,
                show_grid: true,
            },
        ] {
            let rendered =
                render_model_preview_bytes(&obj, Some("obj"), 128, cam).expect("non-finite cam");
            assert_eq!((rendered.image.width(), rendered.image.height()), (128, 96));
        }

        // 2. Large-coordinate mesh (>= 1e20) computes f64 bounds/radius consistently.
        let huge_obj = b"v 1e20 1e20 1e20\nv 2e20 1e20 1e20\nv 1e20 2e20 1e20\nv 1e20 1e20 2e20\n\
f 1 2 3\nf 1 3 4\nf 1 4 2\nf 2 4 3\n";
        let huge = render_model_preview_bytes(huge_obj, Some("obj"), 128, CameraView::default())
            .expect("1e20 coordinates must render via f64 bounds/radius");
        assert_eq!(huge.metadata.triangle_count, 4);

        // 3. glTF accessor clamping propagates `truncated = true`.
        let glb = synthetic_glb();
        let tight_verts = ParseLimits {
            max_vertices: 2,
            max_triangles: 100,
            max_decompressed_bytes: 1024 * 1024,
            max_recursion_depth: 16,
        };
        // With 2 vertices clamped out of 4, triangles referencing idx 2/3 are skipped, so
        // test with max_triangles = 1 (3 indices < 12) which still yields 1 triangle + truncated.
        let tight_tris = ParseLimits {
            max_vertices: 100,
            max_triangles: 1,
            max_decompressed_bytes: 1024 * 1024,
            max_recursion_depth: 16,
        };
        let clamped_tris = parse_model3d(&glb, Some("glb"), None, tight_tris).expect("clamped");
        assert_eq!(clamped_tris.triangles.len(), 1);
        assert!(clamped_tris.truncated);
        assert!(parse_model3d(&glb, Some("glb"), None, tight_verts).is_none());

        // 4. Expired deadline inside heavy overdraw rasterization unwinds promptly.
        let mut heavy = Mesh::new(Model3dFormat::Obj);
        heavy.vertices = vec![[-1.0, -1.0, 0.0], [1.0, -1.0, 0.0], [0.0, 1.0, 0.0]];
        heavy.triangles = vec![[0, 1, 2]; 512];
        let started = Instant::now();
        MODEL3D_DEADLINE.set(Some(Instant::now()));
        let aborted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            render_mesh_preview(&heavy, 512, CameraView::default())
        }));
        MODEL3D_DEADLINE.set(None);
        assert!(
            aborted.is_err(),
            "expired deadline must unwind out of rasterizer"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "rasterizer deadline abort must be fast"
        );
    }
}
