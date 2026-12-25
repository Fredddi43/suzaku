# phoenix-wasm

Sandboxed runtime for Suzaku `.wasm` plugins, built on the pure-Rust
[`wasmi`](https://crates.io/crates/wasmi) interpreter (no C dependencies, so it
cross-compiles to Linux, Windows MSVC and macOS unchanged).

## Sandbox

- **No host imports.** The linker is empty. A module that imports anything
  (filesystem, network, clock, env, WASI) is rejected with
  `WasmPluginError::ForbiddenImport` before it runs.
- **Fuel.** 50,000,000 units per call by default. An infinite loop ends with
  `WasmPluginError::FuelExhausted`.
- **Memory.** 32 MiB of linear memory and 1024 table elements by default.
  Growth past that fails, and the resulting trap is reported as
  `WasmPluginError::MemoryLimitExceeded`.
- **Sizes.** JSON input and output are capped at 4 MiB each, `.wasm` files at 8 MiB.
  Symlinks and non-regular files are refused.
- **Fresh store per call.** Plugin state never carries over between calls.

All budgets live in `WasmLimits` (`WasmLimits::default()` gives the values above).

## Host API

```rust,ignore
use phoenix_wasm::{WasmEngine, WasmLimits, run_wasm_file};

// One-off:
let out = run_wasm_file(path, input_json, WasmLimits::default())?;

// Long-lived, caches compiled modules per path (keyed by mtime + size,
// re-checked by content hash when the file changes):
let engine = WasmEngine::new();
let out = engine.run_file(path, input_json, WasmLimits::default())?;
```

Try a plugin from the command line:

```sh
cargo run -p phoenix-wasm --release --example run_plugin -- plugin.wasm \
  '{"plugin_id":"p","action_id":"hello","state":{}}'
```

## Guest ABI (v1)

| export | signature | meaning |
|---|---|---|
| `memory` | linear memory | guest heap |
| `suzaku_alloc` | `(len: i32) -> i32` | allocate `len` bytes, return pointer (`0` = failure) |
| `suzaku_run` | `(ptr: i32, len: i32) -> i64` | run on UTF-8 JSON at `ptr..ptr+len`, return `(out_ptr << 32) \| out_len` |
| `suzaku_dealloc` (optional) | `(ptr: i32, len: i32)` | free a buffer; the host calls it on the output after copying it |

Input: `{"plugin_id": "...", "action_id": "...", "state": {...}}`.
Output: `{"toast": "...", "actions": [...]}`. The host checks the output is
valid UTF-8 JSON; `0`, a negative value, or an out-of-bounds range is an error.

## Plugin template

`Cargo.toml`:

```toml
[package]
name = "hello-plugin"
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["cdylib"]

[dependencies]
serde_json = "1"

[profile.release]
opt-level = "s"
lto = true
panic = "abort"
```

`src/lib.rs`:

```rust,ignore
use std::alloc::{Layout, alloc, dealloc};

#[unsafe(no_mangle)]
pub extern "C" fn suzaku_alloc(len: i32) -> i32 {
    match Layout::from_size_align(len.max(1) as usize, 1) {
        Ok(layout) => unsafe { alloc(layout) as i32 },
        Err(_) => 0,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn suzaku_dealloc(ptr: i32, len: i32) {
    if let Ok(layout) = Layout::from_size_align(len.max(1) as usize, 1) {
        unsafe { dealloc(ptr as *mut u8, layout) }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn suzaku_run(ptr: i32, len: i32) -> i64 {
    let input = unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) };
    let output = handle(input).to_string();
    let ptr = suzaku_alloc(output.len() as i32);
    if ptr == 0 {
        return 0;
    }
    unsafe { std::ptr::copy_nonoverlapping(output.as_ptr(), ptr as *mut u8, output.len()) };
    ((ptr as i64) << 32) | output.len() as i64
}

fn handle(input: &[u8]) -> serde_json::Value {
    let req: serde_json::Value = serde_json::from_slice(input).unwrap_or_default();
    let action = req["action_id"].as_str().unwrap_or("?");
    serde_json::json!({ "toast": format!("ran {action}"), "actions": [] })
}
```

Build it:

```sh
rustup target add wasm32-unknown-unknown
cargo build --target wasm32-unknown-unknown --release
# -> target/wasm32-unknown-unknown/release/hello_plugin.wasm
```

Use plain `wasm32-unknown-unknown`, not WASI or `wasm-bindgen`: both add host
imports, which the sandbox rejects.
