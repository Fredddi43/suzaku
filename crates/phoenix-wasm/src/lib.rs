//! Sandboxed WebAssembly plugin runtime for Suzaku plugins.
//!
//! Plugins are plain `.wasm` modules (for example Rust built with
//! `cargo build --target wasm32-unknown-unknown --release`) executed by the
//! pure-Rust [`wasmi`] interpreter. The sandbox gives a plugin **no host
//! capabilities at all**: the linker is empty, so a module that imports
//! anything (filesystem, network, clock, env, WASI, ...) is rejected before
//! it runs.
//!
//! # Guest ABI (v1)
//!
//! A plugin module exports:
//!
//! | export | signature | meaning |
//! |---|---|---|
//! | `memory` | linear memory | the guest heap |
//! | `suzaku_alloc` | `(len: i32) -> i32` | allocate `len` bytes, return the pointer (`0` = failure) |
//! | `suzaku_run` | `(ptr: i32, len: i32) -> i64` | run on UTF-8 JSON input at `ptr..ptr+len`, return `(out_ptr << 32) \| out_len` |
//! | `suzaku_dealloc` (optional) | `(ptr: i32, len: i32)` | free a buffer; called on the output after the host copied it |
//!
//! Input JSON looks like `{"plugin_id": "...", "action_id": "...", "state": {...}}`,
//! output JSON like `{"toast": "...", "actions": [...]}`. The host only checks
//! that the output is well-formed JSON; the schema belongs to the caller.
//! A `suzaku_run` result of `0`, a negative value, or a range outside guest
//! memory is an error.
//!
//! # Limits
//!
//! Every call runs in a fresh [`wasmi::Store`] with the budgets in
//! [`WasmLimits`]: fuel (instruction budget, so infinite loops trap with
//! [`WasmPluginError::FuelExhausted`]), a linear-memory cap, a table-element
//! cap, input/output payload caps and a module file size cap.
//!
//! # Plugin template
//!
//! A minimal Rust plugin (`crate-type = ["cdylib"]`, built with
//! `cargo build --target wasm32-unknown-unknown --release`):
//!
//! ```rust,ignore
//! use std::alloc::{Layout, alloc, dealloc};
//!
//! #[unsafe(no_mangle)]
//! pub extern "C" fn suzaku_alloc(len: i32) -> i32 {
//!     match Layout::from_size_align(len.max(1) as usize, 1) {
//!         Ok(layout) => unsafe { alloc(layout) as i32 },
//!         Err(_) => 0,
//!     }
//! }
//!
//! #[unsafe(no_mangle)]
//! pub unsafe extern "C" fn suzaku_dealloc(ptr: i32, len: i32) {
//!     if let Ok(layout) = Layout::from_size_align(len.max(1) as usize, 1) {
//!         unsafe { dealloc(ptr as *mut u8, layout) }
//!     }
//! }
//!
//! #[unsafe(no_mangle)]
//! pub unsafe extern "C" fn suzaku_run(ptr: i32, len: i32) -> i64 {
//!     let input = unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) };
//!     let output = handle(input).to_string();
//!     let ptr = suzaku_alloc(output.len() as i32);
//!     if ptr == 0 {
//!         return 0;
//!     }
//!     unsafe { std::ptr::copy_nonoverlapping(output.as_ptr(), ptr as *mut u8, output.len()) };
//!     ((ptr as i64) << 32) | output.len() as i64
//! }
//!
//! fn handle(input: &[u8]) -> serde_json::Value {
//!     let req: serde_json::Value = serde_json::from_slice(input).unwrap_or_default();
//!     let action = req["action_id"].as_str().unwrap_or("?");
//!     serde_json::json!({ "toast": format!("ran {action}"), "actions": [] })
//! }
//! ```
//!
//! See `crates/phoenix-wasm/README.md` for the matching `Cargo.toml`.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use wasmi::errors::{LimiterError, MemoryError, TableError};
use wasmi::{
    CompilationMode, Config, EnforcedLimits, Engine, Linker, Memory, Module, ResourceLimiter,
    Store, StoreLimits, StoreLimitsBuilder, TrapCode, TypedFunc,
};

/// Name of the exported linear memory.
pub const EXPORT_MEMORY: &str = "memory";
/// Name of the exported allocator.
pub const EXPORT_ALLOC: &str = "suzaku_alloc";
/// Name of the exported entry point.
pub const EXPORT_RUN: &str = "suzaku_run";
/// Name of the optional exported deallocator.
pub const EXPORT_DEALLOC: &str = "suzaku_dealloc";

/// Default fuel budget per call.
pub const DEFAULT_FUEL: u64 = 50_000_000;
/// Default linear-memory cap (32 MiB).
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 32 * 1024 * 1024;
/// Default table-element cap.
pub const DEFAULT_MAX_TABLE_ELEMENTS: usize = 1024;
/// Default JSON input / output cap (4 MiB each).
pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
/// Default `.wasm` module size cap (8 MiB).
pub const DEFAULT_MAX_MODULE_BYTES: usize = 8 * 1024 * 1024;

/// Maximum number of compiled modules kept by a [`WasmEngine`].
const MAX_CACHED_MODULES: usize = 64;

/// Per-call sandbox budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WasmLimits {
    /// Fuel units available to one call (instantiation + alloc + run).
    pub fuel: u64,
    /// Maximum size of each linear memory in bytes.
    pub max_memory_bytes: usize,
    /// Maximum number of elements in each table.
    pub max_table_elements: usize,
    /// Maximum JSON input size in bytes.
    pub max_input_bytes: usize,
    /// Maximum JSON output size in bytes.
    pub max_output_bytes: usize,
    /// Maximum `.wasm` module size in bytes.
    pub max_module_bytes: usize,
}

impl Default for WasmLimits {
    fn default() -> Self {
        Self {
            fuel: DEFAULT_FUEL,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_table_elements: DEFAULT_MAX_TABLE_ELEMENTS,
            max_input_bytes: DEFAULT_MAX_PAYLOAD_BYTES,
            max_output_bytes: DEFAULT_MAX_PAYLOAD_BYTES,
            max_module_bytes: DEFAULT_MAX_MODULE_BYTES,
        }
    }
}

/// Everything that can go wrong loading or running a plugin.
#[derive(Debug, thiserror::Error)]
pub enum WasmPluginError {
    #[error("i/o error reading {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("refusing to load {0}: symlinks are not allowed")]
    Symlink(PathBuf),
    #[error("refusing to load {0}: not a regular file")]
    NotAFile(PathBuf),
    #[error("module is {size} bytes, limit is {limit}")]
    ModuleTooLarge { size: u64, limit: usize },
    #[error("input is {size} bytes, limit is {limit}")]
    InputTooLarge { size: usize, limit: usize },
    #[error("output is {size} bytes, limit is {limit}")]
    OutputTooLarge { size: usize, limit: usize },
    #[error("invalid wasm module: {0}")]
    InvalidModule(String),
    #[error("module imports `{module}::{name}`; plugins get no host imports")]
    ForbiddenImport { module: String, name: String },
    #[error("missing or mistyped export `{0}`")]
    MissingExport(&'static str),
    #[error("instantiation failed: {0}")]
    Instantiation(String),
    #[error("fuel exhausted")]
    FuelExhausted,
    #[error("memory or table limit exceeded")]
    MemoryLimitExceeded,
    #[error("guest trapped: {0}")]
    Trap(String),
    #[error("suzaku_alloc({0}) failed")]
    AllocFailed(usize),
    #[error("guest pointer out of bounds: ptr={ptr} len={len} memory={memory_size}")]
    OutOfBounds {
        ptr: u64,
        len: u64,
        memory_size: usize,
    },
    #[error("suzaku_run returned error code {0}")]
    GuestError(i64),
    #[error("output is not valid UTF-8")]
    InvalidUtf8,
    #[error("output is not valid JSON: {0}")]
    InvalidJson(String),
}

impl WasmPluginError {
    fn io(path: &Path, source: std::io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

/// Wraps [`StoreLimits`] and remembers whether a limit was hit, so the
/// resulting trap can be reported as [`WasmPluginError::MemoryLimitExceeded`].
struct TrackingLimiter {
    inner: StoreLimits,
    limit_hit: bool,
}

impl ResourceLimiter for TrackingLimiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool, LimiterError> {
        let ok = self.inner.memory_growing(current, desired, maximum)?;
        self.limit_hit |= !ok;
        Ok(ok)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool, LimiterError> {
        let ok = self.inner.table_growing(current, desired, maximum)?;
        self.limit_hit |= !ok;
        Ok(ok)
    }

    fn memory_grow_failed(&mut self, error: &MemoryError) -> Result<(), LimiterError> {
        self.inner.memory_grow_failed(error)
    }

    fn table_grow_failed(&mut self, error: &TableError) -> Result<(), LimiterError> {
        self.inner.table_grow_failed(error)
    }

    fn instances(&self) -> usize {
        self.inner.instances()
    }

    fn tables(&self) -> usize {
        self.inner.tables()
    }

    fn memories(&self) -> usize {
        self.inner.memories()
    }
}

/// Upper bound on total raw module bytes kept in one [`WasmEngine`]'s cache.
const MAX_CACHED_BYTES: u64 = 64 * 1024 * 1024;

struct CachedModule {
    mtime: Option<SystemTime>,
    size: u64,
    hash: u64,
    last_used: u64,
    module: Module,
}

fn build_engine() -> Engine {
    let mut config = Config::default();
    config
        .consume_fuel(true)
        .compilation_mode(CompilationMode::Eager)
        .enforced_limits(EnforcedLimits::strict());
    Engine::new(&config)
}

/// Reusable, thread-safe plugin engine.
///
/// Each compiled module owns its own [`wasmi::Engine`] so evicting, replacing, or dropping a
/// module immediately reclaims its compiled `CodeMap` memory. Compiled modules are cached per
/// normalized path up to `MAX_CACHED_MODULES` entries and `MAX_CACHED_BYTES` total raw bytes,
/// with LRU eviction.
pub struct WasmEngine {
    cache: Mutex<HashMap<PathBuf, CachedModule>>,
    lru_clock: AtomicU64,
    compilations: AtomicU64,
    hasher: RandomState,
}

impl Default for WasmEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for WasmEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmEngine")
            .field("cached_modules", &self.cached_modules())
            .finish()
    }
}

impl WasmEngine {
    /// Creates an engine with fuel metering and strict module limits.
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
            lru_clock: AtomicU64::new(0),
            compilations: AtomicU64::new(0),
            hasher: RandomState::new(),
        }
    }

    /// Number of compiled modules currently cached.
    pub fn cached_modules(&self) -> usize {
        self.lock_cache().len()
    }

    /// Total number of modules compiled by this engine (cache misses).
    pub fn compilations(&self) -> u64 {
        self.compilations.load(Ordering::Relaxed)
    }

    /// Drops all cached modules.
    pub fn clear_cache(&self) {
        self.lock_cache().clear();
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, CachedModule>> {
        // A panic while holding the lock cannot leave the map inconsistent.
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Compiles `bytes` without caching and runs the plugin once.
    pub fn run_bytes(
        &self,
        bytes: &[u8],
        input_json: &str,
        limits: WasmLimits,
    ) -> Result<String, WasmPluginError> {
        check_module_size(bytes.len() as u64, &limits)?;
        let module = self.compile(bytes)?;
        self.run_module(&module, input_json, &limits)
    }

    /// Loads (or reuses a cached compile of) the plugin at `path` and runs it.
    pub fn run_file(
        &self,
        path: &Path,
        input_json: &str,
        limits: WasmLimits,
    ) -> Result<String, WasmPluginError> {
        let module = self.load_file(path, &limits)?;
        self.run_module(&module, input_json, &limits)
    }

    /// Returns the compiled module for `path`, compiling it if needed.
    pub fn load_file(&self, path: &Path, limits: &WasmLimits) -> Result<Module, WasmPluginError> {
        let meta = std::fs::symlink_metadata(path).map_err(|e| WasmPluginError::io(path, e))?;
        if meta.file_type().is_symlink() {
            return Err(WasmPluginError::Symlink(path.to_path_buf()));
        }
        if !meta.is_file() {
            return Err(WasmPluginError::NotAFile(path.to_path_buf()));
        }
        check_module_size(meta.len(), limits)?;
        let stat_mtime = meta.modified().ok();
        let stat_size = meta.len();

        let key = normalize_cache_key(path);
        if let Some(entry) = self.lock_cache().get_mut(&key)
            && entry.mtime.is_some()
            && entry.mtime == stat_mtime
            && entry.size == stat_size
        {
            entry.last_used = self.lru_clock.fetch_add(1, Ordering::Relaxed) + 1;
            return Ok(entry.module.clone());
        }

        // Open atomically without following symlinks and capture `mtime` from the opened fd so
        // `(mtime, size, bytes)` always refer to the exact same file.
        let (bytes, fd_mtime) = read_capped_no_follow(path, limits)?;
        let hash = self.hasher.hash_one(&bytes);
        let size = bytes.len() as u64;
        if let Some(entry) = self.lock_cache().get_mut(&key)
            && entry.hash == hash
        {
            entry.mtime = fd_mtime;
            entry.size = size;
            entry.last_used = self.lru_clock.fetch_add(1, Ordering::Relaxed) + 1;
            return Ok(entry.module.clone());
        }

        // Compile outside the lock into a dedicated Engine so eviction reclaims its CodeMap.
        let module = self.compile(&bytes)?;
        let tick = self.lru_clock.fetch_add(1, Ordering::Relaxed) + 1;
        let mut cache = self.lock_cache();
        cache.insert(
            key,
            CachedModule {
                mtime: fd_mtime,
                size,
                hash,
                last_used: tick,
                module: module.clone(),
            },
        );
        evict_cache_lru(&mut cache);
        Ok(module)
    }

    fn compile(&self, bytes: &[u8]) -> Result<Module, WasmPluginError> {
        self.compilations.fetch_add(1, Ordering::Relaxed);
        let engine = build_engine();
        let module = Module::new(&engine, bytes)
            .map_err(|e| WasmPluginError::InvalidModule(e.to_string()))?;
        if let Some(import) = module.imports().next() {
            return Err(WasmPluginError::ForbiddenImport {
                module: import.module().to_string(),
                name: import.name().to_string(),
            });
        }
        Ok(module)
    }

    fn run_module(
        &self,
        module: &Module,
        input_json: &str,
        limits: &WasmLimits,
    ) -> Result<String, WasmPluginError> {
        let input = input_json.as_bytes();
        if input.len() > limits.max_input_bytes {
            return Err(WasmPluginError::InputTooLarge {
                size: input.len(),
                limit: limits.max_input_bytes,
            });
        }
        let input_len = i32::try_from(input.len()).map_err(|_| WasmPluginError::InputTooLarge {
            size: input.len(),
            limit: i32::MAX as usize,
        })?;

        let engine = module.engine();
        let mut store = Store::new(
            engine,
            TrackingLimiter {
                inner: StoreLimitsBuilder::new()
                    .memory_size(limits.max_memory_bytes)
                    .table_elements(limits.max_table_elements)
                    .instances(1)
                    .memories(1)
                    .tables(1)
                    .build(),
                limit_hit: false,
            },
        );
        store.limiter(|state| state as &mut dyn ResourceLimiter);
        store
            .set_fuel(limits.fuel)
            .map_err(|e| WasmPluginError::Instantiation(e.to_string()))?;

        // Empty linker: the guest gets no host functions whatsoever.
        let linker = Linker::<TrackingLimiter>::new(engine);
        let instance =
            linker
                .instantiate_and_start(&mut store, module)
                .map_err(|e| match classify(&e, &store) {
                    WasmPluginError::Trap(msg) => WasmPluginError::Instantiation(msg),
                    other => other,
                })?;

        let memory = instance
            .get_memory(&store, EXPORT_MEMORY)
            .ok_or(WasmPluginError::MissingExport(EXPORT_MEMORY))?;
        let alloc: TypedFunc<i32, i32> = instance
            .get_typed_func(&store, EXPORT_ALLOC)
            .map_err(|_| WasmPluginError::MissingExport(EXPORT_ALLOC))?;
        let run: TypedFunc<(i32, i32), i64> = instance
            .get_typed_func(&store, EXPORT_RUN)
            .map_err(|_| WasmPluginError::MissingExport(EXPORT_RUN))?;
        let dealloc: Option<TypedFunc<(i32, i32), ()>> =
            match instance.get_export(&store, EXPORT_DEALLOC) {
                None => None,
                Some(_) => Some(
                    instance
                        .get_typed_func(&store, EXPORT_DEALLOC)
                        .map_err(|_| WasmPluginError::MissingExport(EXPORT_DEALLOC))?,
                ),
            };

        let in_ptr = alloc
            .call(&mut store, input_len)
            .map_err(|e| classify(&e, &store))?;
        if in_ptr == 0 {
            return Err(WasmPluginError::AllocFailed(input.len()));
        }
        let in_off = check_range(
            &memory,
            &store,
            u64::from(in_ptr as u32),
            input.len() as u64,
        )?;
        memory
            .write(&mut store, in_off, input)
            .map_err(|e| WasmPluginError::Trap(e.to_string()))?;

        let packed = run
            .call(&mut store, (in_ptr, input_len))
            .map_err(|e| classify(&e, &store))?;
        if packed <= 0 {
            return Err(WasmPluginError::GuestError(packed));
        }
        let out_ptr = (packed as u64) >> 32;
        let out_len = (packed as u64) & 0xFFFF_FFFF;
        if out_len > limits.max_output_bytes as u64 {
            return Err(WasmPluginError::OutputTooLarge {
                size: out_len as usize,
                limit: limits.max_output_bytes,
            });
        }
        let out_off = check_range(&memory, &store, out_ptr, out_len)?;
        let mut out = vec![0u8; out_len as usize];
        memory
            .read(&store, out_off, &mut out)
            .map_err(|e| WasmPluginError::Trap(e.to_string()))?;

        if let Some(dealloc) = dealloc {
            // Each call gets a fresh store, so a failing dealloc cannot leak
            // anything; the output is already copied out.
            let _ = dealloc.call(&mut store, (out_ptr as i32, out_len as i32));
        }

        let out = String::from_utf8(out).map_err(|_| WasmPluginError::InvalidUtf8)?;
        serde_json::from_str::<serde::de::IgnoredAny>(&out)
            .map_err(|e| WasmPluginError::InvalidJson(e.to_string()))?;
        Ok(out)
    }
}

fn check_module_size(size: u64, limits: &WasmLimits) -> Result<(), WasmPluginError> {
    if size > limits.max_module_bytes as u64 {
        return Err(WasmPluginError::ModuleTooLarge {
            size,
            limit: limits.max_module_bytes,
        });
    }
    Ok(())
}

fn normalize_cache_key(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if matches!(
                    out.components().next_back(),
                    Some(std::path::Component::Normal(_))
                ) {
                    out.pop();
                } else {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn evict_cache_lru(cache: &mut HashMap<PathBuf, CachedModule>) {
    loop {
        let total_bytes: u64 = cache.values().map(|e| e.size).sum();
        if cache.len() <= MAX_CACHED_MODULES
            && (cache.len() <= 1 || total_bytes <= MAX_CACHED_BYTES)
        {
            break;
        }
        let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        cache.remove(&oldest);
    }
}

/// Opens `path` without following a final symlink and reads at most `max_module_bytes + 1` bytes,
/// returning both the bytes and the `mtime` read from the opened file descriptor.
fn read_capped_no_follow(
    path: &Path,
    limits: &WasmLimits,
) -> Result<(Vec<u8>, Option<SystemTime>), WasmPluginError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        {
            if e.raw_os_error() == Some(libc::ELOOP) {
                return WasmPluginError::Symlink(path.to_path_buf());
            }
        }
        WasmPluginError::io(path, e)
    })?;
    let meta = file.metadata().map_err(|e| WasmPluginError::io(path, e))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(WasmPluginError::Symlink(path.to_path_buf()));
        }
    }
    if !meta.is_file() {
        return Err(WasmPluginError::NotAFile(path.to_path_buf()));
    }
    let fd_mtime = meta.modified().ok();
    let mut bytes = Vec::with_capacity(meta.len().min(limits.max_module_bytes as u64) as usize);
    file.take((limits.max_module_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| WasmPluginError::io(path, e))?;
    check_module_size(bytes.len() as u64, limits)?;
    Ok((bytes, fd_mtime))
}

fn check_range(
    memory: &Memory,
    store: &Store<TrackingLimiter>,
    ptr: u64,
    len: u64,
) -> Result<usize, WasmPluginError> {
    let memory_size = memory.data_size(store);
    match ptr.checked_add(len) {
        Some(end) if end <= memory_size as u64 => Ok(ptr as usize),
        _ => Err(WasmPluginError::OutOfBounds {
            ptr,
            len,
            memory_size,
        }),
    }
}

fn classify(error: &wasmi::Error, store: &Store<TrackingLimiter>) -> WasmPluginError {
    if error.as_trap_code() == Some(TrapCode::OutOfFuel) {
        return WasmPluginError::FuelExhausted;
    }
    if store.data().limit_hit {
        return WasmPluginError::MemoryLimitExceeded;
    }
    WasmPluginError::Trap(error.to_string())
}

/// Runs a plugin file once with a throwaway engine.
///
/// Prefer a long-lived [`WasmEngine`] when the same plugin runs repeatedly.
pub fn run_wasm_file(
    path: &Path,
    input_json: &str,
    limits: WasmLimits,
) -> Result<String, WasmPluginError> {
    WasmEngine::new().run_file(path, input_json, limits)
}

/// Runs plugin bytes once with a throwaway engine.
pub fn run_wasm_bytes(
    bytes: &[u8],
    input_json: &str,
    limits: WasmLimits,
) -> Result<String, WasmPluginError> {
    WasmEngine::new().run_bytes(bytes, input_json, limits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const INPUT: &str = r#"{"plugin_id":"demo","action_id":"hello","state":{"n":1}}"#;

    fn wasm(src: &str) -> Vec<u8> {
        wat::parse_str(src).expect("test WAT must parse")
    }

    /// Bump allocator + `suzaku_run` whose body is supplied by the test.
    /// Heap starts at 1024; page 0 holds static data.
    fn guest(run_body: &str, extra: &str) -> Vec<u8> {
        wasm(&format!(
            r#"(module
                (memory (export "memory") 1)
                (global $heap (mut i32) (i32.const 1024))
                (func $alloc (export "suzaku_alloc") (param $len i32) (result i32)
                    (local $p i32)
                    (local.set $p (global.get $heap))
                    (global.set $heap (i32.add (global.get $heap) (local.get $len)))
                    (local.get $p))
                (func (export "suzaku_run") (param $ptr i32) (param $len i32) (result i64)
                    {run_body})
                {extra})"#
        ))
    }

    /// Echo plugin: wraps the input as `{"toast":"echo","input":<input>}`.
    fn echo_guest() -> Vec<u8> {
        guest(
            r#"(local $out i32) (local $total i32)
               (local.set $total (i32.add (local.get $len) (i32.const 25)))
               (local.set $out (call $alloc (local.get $total)))
               ;; prefix: {"toast":"echo","input":  (24 bytes at offset 0)
               (memory.copy (local.get $out) (i32.const 0) (i32.const 24))
               (memory.copy (i32.add (local.get $out) (i32.const 24)) (local.get $ptr) (local.get $len))
               (i32.store8 (i32.add (local.get $out) (i32.sub (local.get $total) (i32.const 1))) (i32.const 125))
               (i64.or (i64.shl (i64.extend_i32_u (local.get $out)) (i64.const 32))
                       (i64.extend_i32_u (local.get $total)))"#,
            r#"(data (i32.const 0) "{\"toast\":\"echo\",\"input\":")
               (func (export "suzaku_dealloc") (param i32 i32))"#,
        )
    }

    /// Plugin returning a fixed static byte range `(ptr, len)`.
    fn fixed_return_guest(ret: i64, data: &str) -> Vec<u8> {
        guest(
            &format!("(i64.const {ret})"),
            &format!(r#"(data (i32.const 16) "{data}")"#),
        )
    }

    #[test]
    fn echo_plugin_round_trips_json() {
        let out = run_wasm_bytes(&echo_guest(), INPUT, WasmLimits::default()).unwrap();
        assert_eq!(out, format!(r#"{{"toast":"echo","input":{INPUT}}}"#));
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["input"]["action_id"], "hello");
    }

    #[test]
    fn plugin_without_dealloc_works() {
        // Returns `{"toast":"hi"}` (14 bytes) stored at offset 16.
        let bytes = fixed_return_guest((16 << 32) | 14, r#"{\"toast\":\"hi\"}"#);
        let out = run_wasm_bytes(&bytes, INPUT, WasmLimits::default()).unwrap();
        assert_eq!(out, r#"{"toast":"hi"}"#);
    }

    #[test]
    fn infinite_loop_exhausts_fuel_quickly() {
        // Small budget keeps debug-build tests fast; the default budget
        // behaves the same, just takes longer in unoptimised builds.
        let limits = WasmLimits {
            fuel: 1_000_000,
            ..WasmLimits::default()
        };
        let bytes = guest("(loop $l (br $l)) (i64.const 0)", "");
        let start = Instant::now();
        let err = run_wasm_bytes(&bytes, INPUT, limits).unwrap_err();
        assert!(matches!(err, WasmPluginError::FuelExhausted), "{err:?}");
        assert!(start.elapsed() < Duration::from_secs(5));

        // Fuel is per call: a normal plugin still runs on the same budget.
        assert!(run_wasm_bytes(&echo_guest(), INPUT, limits).is_ok());
    }

    /// Default 50M budget. Slow in debug builds (~8 s), so run with
    /// `cargo test --release -p phoenix-wasm -- --ignored`.
    #[test]
    #[ignore = "slow in debug builds; run with --release"]
    fn infinite_loop_exhausts_default_fuel_budget() {
        let bytes = guest("(loop $l (br $l)) (i64.const 0)", "");
        let start = Instant::now();
        let err = run_wasm_bytes(&bytes, INPUT, WasmLimits::default()).unwrap_err();
        assert!(matches!(err, WasmPluginError::FuelExhausted), "{err:?}");
        eprintln!("default fuel budget exhausted in {:?}", start.elapsed());
    }

    #[test]
    fn infinite_loop_in_start_function_exhausts_fuel() {
        let bytes = wasm(r#"(module (func $s (loop $l (br $l))) (start $s))"#);
        let limits = WasmLimits {
            fuel: 1_000_000,
            ..WasmLimits::default()
        };
        let err = run_wasm_bytes(&bytes, INPUT, limits).unwrap_err();
        assert!(matches!(err, WasmPluginError::FuelExhausted), "{err:?}");
    }

    #[test]
    fn memory_bomb_is_blocked() {
        // 1000 pages = 62.5 MiB > 32 MiB cap; trap if the grow fails.
        let bytes = guest(
            r#"(if (i32.eq (memory.grow (i32.const 1000)) (i32.const -1)) (then unreachable))
               (i64.const 0)"#,
            "",
        );
        let err = run_wasm_bytes(&bytes, INPUT, WasmLimits::default()).unwrap_err();
        assert!(
            matches!(err, WasmPluginError::MemoryLimitExceeded),
            "{err:?}"
        );

        // The same plugin is fine when the cap allows it (fails later for other reasons).
        let limits = WasmLimits {
            max_memory_bytes: 128 * 1024 * 1024,
            ..WasmLimits::default()
        };
        let err = run_wasm_bytes(&bytes, INPUT, limits).unwrap_err();
        assert!(matches!(err, WasmPluginError::GuestError(0)), "{err:?}");
    }

    #[test]
    fn oversized_initial_memory_is_blocked() {
        let bytes = wasm(r#"(module (memory (export "memory") 1000))"#);
        let err = run_wasm_bytes(&bytes, INPUT, WasmLimits::default()).unwrap_err();
        assert!(
            matches!(err, WasmPluginError::MemoryLimitExceeded),
            "{err:?}"
        );
    }

    #[test]
    fn table_growth_is_capped() {
        let bytes = guest(
            r#"(if (i32.eq (table.grow $t (ref.null func) (i32.const 5000)) (i32.const -1))
                   (then unreachable))
               (i64.const 0)"#,
            "(table $t 1 funcref)",
        );
        let err = run_wasm_bytes(&bytes, INPUT, WasmLimits::default()).unwrap_err();
        assert!(
            matches!(err, WasmPluginError::MemoryLimitExceeded),
            "{err:?}"
        );
    }

    #[test]
    fn host_imports_are_rejected() {
        for src in [
            r#"(module (import "env" "read_file" (func (param i32))))"#,
            r#"(module (import "wasi_snapshot_preview1" "fd_write"
                   (func (param i32 i32 i32 i32) (result i32))))"#,
            r#"(module (import "env" "memory" (memory 1)))"#,
        ] {
            let err = run_wasm_bytes(&wasm(src), INPUT, WasmLimits::default()).unwrap_err();
            assert!(
                matches!(err, WasmPluginError::ForbiddenImport { .. }),
                "{err:?}"
            );
        }
    }

    #[test]
    fn out_of_bounds_output_is_rejected() {
        // ptr = 65530, len = 100 runs past the single 64 KiB page.
        let bytes = fixed_return_guest((65_530 << 32) | 100, "");
        let err = run_wasm_bytes(&bytes, INPUT, WasmLimits::default()).unwrap_err();
        assert!(
            matches!(err, WasmPluginError::OutOfBounds { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn zero_and_negative_results_are_errors() {
        for ret in [0i64, -1, i64::MIN] {
            let bytes = fixed_return_guest(ret, "");
            let err = run_wasm_bytes(&bytes, INPUT, WasmLimits::default()).unwrap_err();
            assert!(
                matches!(err, WasmPluginError::GuestError(r) if r == ret),
                "{err:?}"
            );
        }
    }

    #[test]
    fn invalid_utf8_output_is_rejected() {
        let bytes = fixed_return_guest((16 << 32) | 2, r"\ff\fe");
        let err = run_wasm_bytes(&bytes, INPUT, WasmLimits::default()).unwrap_err();
        assert!(matches!(err, WasmPluginError::InvalidUtf8), "{err:?}");
    }

    #[test]
    fn non_json_output_is_rejected() {
        let bytes = fixed_return_guest((16 << 32) | 5, "hello");
        let err = run_wasm_bytes(&bytes, INPUT, WasmLimits::default()).unwrap_err();
        assert!(matches!(err, WasmPluginError::InvalidJson(_)), "{err:?}");
    }

    #[test]
    fn malformed_wasm_is_rejected() {
        for bytes in [
            &b""[..],
            &b"not wasm at all"[..],
            &b"\0asm\x01\0\0\0\xff\xff\xff"[..],
            &b"\0asm\x02\0\0\0"[..],
        ] {
            let err = run_wasm_bytes(bytes, INPUT, WasmLimits::default()).unwrap_err();
            assert!(matches!(err, WasmPluginError::InvalidModule(_)), "{err:?}");
        }
    }

    #[test]
    fn missing_exports_are_reported() {
        let err = run_wasm_bytes(&wasm("(module)"), INPUT, WasmLimits::default()).unwrap_err();
        assert!(
            matches!(err, WasmPluginError::MissingExport(EXPORT_MEMORY)),
            "{err:?}"
        );

        // suzaku_run with the wrong signature.
        let bytes = wasm(
            r#"(module (memory (export "memory") 1)
                 (func (export "suzaku_alloc") (param i32) (result i32) (i32.const 8))
                 (func (export "suzaku_run") (param i32 i32) (result i32) (i32.const 0)))"#,
        );
        let err = run_wasm_bytes(&bytes, INPUT, WasmLimits::default()).unwrap_err();
        assert!(
            matches!(err, WasmPluginError::MissingExport(EXPORT_RUN)),
            "{err:?}"
        );
    }

    #[test]
    fn alloc_failure_and_bad_alloc_pointer_are_errors() {
        let zero = wasm(
            r#"(module (memory (export "memory") 1)
                 (func (export "suzaku_alloc") (param i32) (result i32) (i32.const 0))
                 (func (export "suzaku_run") (param i32 i32) (result i64) (i64.const 0)))"#,
        );
        let err = run_wasm_bytes(&zero, INPUT, WasmLimits::default()).unwrap_err();
        assert!(matches!(err, WasmPluginError::AllocFailed(_)), "{err:?}");

        let oob = wasm(
            r#"(module (memory (export "memory") 1)
                 (func (export "suzaku_alloc") (param i32) (result i32) (i32.const -16))
                 (func (export "suzaku_run") (param i32 i32) (result i64) (i64.const 0)))"#,
        );
        let err = run_wasm_bytes(&oob, INPUT, WasmLimits::default()).unwrap_err();
        assert!(
            matches!(err, WasmPluginError::OutOfBounds { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn guest_trap_is_reported() {
        let bytes = guest("unreachable", "");
        let err = run_wasm_bytes(&bytes, INPUT, WasmLimits::default()).unwrap_err();
        assert!(matches!(err, WasmPluginError::Trap(_)), "{err:?}");
    }

    #[test]
    fn payload_and_module_size_caps() {
        let limits = WasmLimits {
            max_input_bytes: 8,
            ..WasmLimits::default()
        };
        let err = run_wasm_bytes(&echo_guest(), INPUT, limits).unwrap_err();
        assert!(
            matches!(err, WasmPluginError::InputTooLarge { .. }),
            "{err:?}"
        );

        let limits = WasmLimits {
            max_output_bytes: 8,
            ..WasmLimits::default()
        };
        let err = run_wasm_bytes(&echo_guest(), INPUT, limits).unwrap_err();
        assert!(
            matches!(err, WasmPluginError::OutputTooLarge { .. }),
            "{err:?}"
        );

        let limits = WasmLimits {
            max_module_bytes: 16,
            ..WasmLimits::default()
        };
        let err = run_wasm_bytes(&echo_guest(), INPUT, limits).unwrap_err();
        assert!(
            matches!(err, WasmPluginError::ModuleTooLarge { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn file_loading_rejects_symlinks_dirs_and_big_files() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("plugin.wasm");
        std::fs::write(&real, echo_guest()).unwrap();
        assert!(run_wasm_file(&real, INPUT, WasmLimits::default()).is_ok());

        #[cfg(unix)]
        {
            let link = dir.path().join("link.wasm");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let err = run_wasm_file(&link, INPUT, WasmLimits::default()).unwrap_err();
            assert!(matches!(err, WasmPluginError::Symlink(_)), "{err:?}");
        }

        let err = run_wasm_file(dir.path(), INPUT, WasmLimits::default()).unwrap_err();
        assert!(matches!(err, WasmPluginError::NotAFile(_)), "{err:?}");

        let missing = dir.path().join("missing.wasm");
        let err = run_wasm_file(&missing, INPUT, WasmLimits::default()).unwrap_err();
        assert!(matches!(err, WasmPluginError::Io { .. }), "{err:?}");

        let limits = WasmLimits {
            max_module_bytes: 16,
            ..WasmLimits::default()
        };
        let err = run_wasm_file(&real, INPUT, limits).unwrap_err();
        assert!(
            matches!(err, WasmPluginError::ModuleTooLarge { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn engine_caches_modules_and_reloads_on_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin.wasm");
        let engine = WasmEngine::new();
        let limits = WasmLimits::default();

        std::fs::write(&path, echo_guest()).unwrap();
        let first = engine.load_file(&path, &limits).unwrap();
        let again = engine.load_file(&path, &limits).unwrap();
        assert_eq!(engine.cached_modules(), 1);
        assert_eq!(engine.compilations(), 1, "second load must hit the cache");
        assert_eq!(first.exports().count(), again.exports().count());
        let out = engine.run_file(&path, INPUT, limits).unwrap();
        assert!(out.starts_with(r#"{"toast":"echo""#));

        // Swap in a different plugin; the engine must pick it up.
        let hi = fixed_return_guest((16 << 32) | 14, r#"{\"toast\":\"hi\"}"#);
        std::fs::write(&path, &hi).unwrap();
        let out = engine.run_file(&path, INPUT, limits).unwrap();
        assert_eq!(out, r#"{"toast":"hi"}"#);
        assert_eq!(engine.cached_modules(), 1);
        assert_eq!(engine.compilations(), 2);

        // Repeated runs reuse the compiled module.
        for _ in 0..100 {
            assert_eq!(
                engine.run_file(&path, INPUT, limits).unwrap(),
                r#"{"toast":"hi"}"#
            );
        }
        assert_eq!(engine.compilations(), 2);

        // A broken replacement fails cleanly and does not poison the cache.
        std::fs::write(&path, b"garbage").unwrap();
        let err = engine.run_file(&path, INPUT, limits).unwrap_err();
        assert!(matches!(err, WasmPluginError::InvalidModule(_)), "{err:?}");
        std::fs::write(&path, &hi).unwrap();
        assert_eq!(
            engine.run_file(&path, INPUT, limits).unwrap(),
            r#"{"toast":"hi"}"#
        );
        // Bytes match the cached hash, so no recompilation even though mtime/size changed.
        assert_eq!(
            engine.compilations(),
            3,
            "only the garbage file was compiled"
        );

        engine.clear_cache();
        assert_eq!(engine.cached_modules(), 0);
    }

    #[test]
    fn engine_is_shareable_across_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<WasmEngine>();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin.wasm");
        std::fs::write(&path, echo_guest()).unwrap();
        let engine = std::sync::Arc::new(WasmEngine::new());
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let engine = engine.clone();
                let path = path.clone();
                std::thread::spawn(move || engine.run_file(&path, INPUT, WasmLimits::default()))
            })
            .collect();
        for h in handles {
            assert!(h.join().unwrap().is_ok());
        }
    }

    #[test]
    fn fresh_store_per_call_isolates_state() {
        // The bump allocator never frees, but each call starts from scratch.
        let engine = WasmEngine::new();
        let bytes = echo_guest();
        for _ in 0..50 {
            engine
                .run_bytes(&bytes, INPUT, WasmLimits::default())
                .unwrap();
        }
    }
}
