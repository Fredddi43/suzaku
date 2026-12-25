use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/suzaku.rc");
    println!("cargo:rerun-if-changed=../phoenix-desktop/assets/suzaku.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let assets_dir = manifest_dir.join("assets");
    let rc_path = assets_dir.join("suzaku.rc");
    let res_path = out_dir.join("suzakud.res");

    // Compile the tray icon resource with llvm-rc (cross-compiling on Linux via cargo-xwin)
    // or rc.exe (native Windows MSVC builds). The .rc path is relative to `assets/`.
    let rc_candidates = [
        "llvm-rc",
        "/usr/lib/llvm-21/bin/llvm-rc",
        "/usr/lib/llvm-20/bin/llvm-rc",
        "rc.exe",
        "rc",
    ];
    let compiled = rc_candidates.iter().any(|tool| {
        let mut cmd = Command::new(tool);
        cmd.current_dir(&assets_dir);
        if tool.ends_with("llvm-rc") {
            cmd.arg("/I")
                .arg(&assets_dir)
                .arg("/FO")
                .arg(&res_path)
                .arg(&rc_path);
        } else {
            cmd.arg("/nologo")
                .arg("/i")
                .arg(&assets_dir)
                .arg("/fo")
                .arg(&res_path)
                .arg(&rc_path);
        }
        cmd.status().is_ok_and(|status| status.success())
    });

    if compiled && res_path.is_file() {
        println!("cargo:rustc-link-arg-bin=suzakud={}", res_path.display());
    } else {
        println!("cargo:warning=could not compile assets/suzaku.rc (no llvm-rc or rc.exe found)");
    }
}
