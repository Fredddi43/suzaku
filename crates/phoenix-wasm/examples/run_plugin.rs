//! Runs a Suzaku `.wasm` plugin once with default limits.
//!
//! ```text
//! cargo run -p phoenix-wasm --example run_plugin -- plugin.wasm '{"plugin_id":"p","action_id":"a","state":{}}'
//! ```

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use phoenix_wasm::{WasmEngine, WasmLimits};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (Some(path), Some(input)) = (args.next(), args.next()) else {
        eprintln!("usage: run_plugin <plugin.wasm> <input-json>");
        return ExitCode::from(2);
    };
    let path = PathBuf::from(path);
    let engine = WasmEngine::new();
    for label in ["cold", "warm"] {
        let start = Instant::now();
        match engine.run_file(&path, &input, WasmLimits::default()) {
            Ok(out) => println!("[{label} {:?}] {out}", start.elapsed()),
            Err(err) => {
                eprintln!("[{label}] error: {err}");
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}
