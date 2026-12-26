//! Shared by the three Windows executables so their signing metadata stays in sync.
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

pub fn compile(binary: &str, description: &str) {
    println!("cargo:rerun-if-changed=../windows_resources.rs");
    println!("cargo:rerun-if-changed=../phoenix-desktop/assets/suzaku.ico");
    println!("cargo:rerun-if-changed=../phoenix-desktop/assets/suzaku.rc");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let assets = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../phoenix-desktop/assets");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let rc = out.join(format!("{binary}.rc"));
    let resource = out.join(format!("{binary}.res"));
    let version = format!("{}.0", env!("CARGO_PKG_VERSION"));
    let source = include_str!("phoenix-desktop/assets/suzaku.rc")
        .replace("@VERSION@", &version)
        .replace("@NUMERIC_VERSION@", &version.replace('.', ","))
        .replace("@BINARY@", binary)
        .replace("@DESCRIPTION@", description);
    fs::write(&rc, source).expect("write Windows version information");

    // LLVM also supports cross builds from Linux. Neither compiler requires Windows headers.
    let compiled = [
        "llvm-rc",
        "/usr/lib/llvm-21/bin/llvm-rc",
        "/usr/lib/llvm-20/bin/llvm-rc",
        "rc.exe",
        "rc",
    ]
    .iter()
    .any(|tool| {
        let mut command = Command::new(tool);
        command.current_dir(&assets);
        if !tool.ends_with("llvm-rc") {
            command.arg("/nologo");
        }
        command
            .arg("/I")
            .arg(&assets)
            .arg("/FO")
            .arg(&resource)
            .arg(&rc)
            .status()
            .is_ok_and(|status| status.success())
    });

    if compiled && resource.is_file() {
        println!("cargo:rustc-link-arg-bin={binary}={}", resource.display());
    } else {
        println!("cargo:warning=could not compile Windows resources for {binary}");
    }
}
