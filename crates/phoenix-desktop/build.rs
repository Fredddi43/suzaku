#[path = "../windows_resources.rs"]
mod windows_resources;

use std::fmt::Write as _;
use std::path::PathBuf;

fn main() {
    windows_resources::compile("suzaku", "Suzaku");
    emit_builtin_handy_application_id();
}

/// Embeds an optional compile-time Handy API v3 Application ID (provided via the
/// `SUZAKU_HANDY_APPLICATION_ID` release build secret) in XOR-masked byte form so it is never
/// committed in git and does not sit verbatim as plaintext in binary `.rodata`.
fn emit_builtin_handy_application_id() {
    println!("cargo:rerun-if-env-changed=SUZAKU_HANDY_APPLICATION_ID");

    let raw = match std::env::var("SUZAKU_HANDY_APPLICATION_ID") {
        Ok(val) => val,
        Err(std::env::VarError::NotPresent) => String::new(),
        Err(std::env::VarError::NotUnicode(_)) => {
            panic!(
                "SUZAKU_HANDY_APPLICATION_ID must contain only printable non-whitespace ASCII characters"
            );
        }
    };
    let trimmed = raw.trim();
    if !trimmed.is_empty() && !trimmed.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        panic!(
            "SUZAKU_HANDY_APPLICATION_ID must contain only printable non-whitespace ASCII characters"
        );
    }

    let (data, mask) = if trimmed.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let bytes = trimmed.as_bytes();
        // Deterministic per-build SplitMix64 stream seeded from package version + input hash
        // so release builds remain reproducible while avoiding a literal ASCII copy in `.rodata`.
        let mut seed: u64 = 0xcbf2_9ce4_8422_2325;
        for chunk in [
            b"suzaku-handy-app-id-v1".as_slice(),
            env!("CARGO_PKG_VERSION").as_bytes(),
            bytes,
        ] {
            for &b in chunk {
                seed ^= u64::from(b);
                seed = seed.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        let mut mask = Vec::with_capacity(bytes.len());
        let mut data = Vec::with_capacity(bytes.len());
        let mut state = seed;
        for &b in bytes {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            let m = ((z ^ (z >> 31)) & 0xff) as u8;
            mask.push(m);
            data.push(b ^ m);
        }
        (data, mask)
    };

    let mut out = String::new();
    let _ = writeln!(out, "const BUILTIN_APP_ID_DATA: &[u8] = &{data:?};");
    let _ = writeln!(out, "const BUILTIN_APP_ID_MASK: &[u8] = &{mask:?};");

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR must be set"));
    std::fs::write(out_dir.join("handy_builtin.rs"), out)
        .expect("failed to write handy_builtin.rs");
}
