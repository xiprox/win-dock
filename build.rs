//! Embeds win-dock.manifest in win-dock.exe, and builds the explorer hook DLL it embeds.
//!
//! win-dock.exe is a console program, so `--quit`, `--list` and the other flags print to the
//! terminal you run them from. Windows gives a console program a console window of its own when
//! it starts from Explorer or a shortcut, so the manifest asks Windows 11 24H2 and later not to
//! (https://learn.microsoft.com/en-us/windows/console/console-allocation-policy). The linker
//! merges it with the manifest it writes itself and embeds the result.
//!
//! hook/lib.rs becomes win_dock_hook.dll in OUT_DIR, compiled with the same rustc. It has no
//! dependencies, so one rustc call builds it; the static CRT keeps it from needing anything
//! explorer may not have loaded.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=win-dock.manifest");
    println!("cargo:rerun-if-changed=hook/lib.rs");
    build_hook();
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR for build scripts");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{dir}\\win-dock.manifest");
}

fn build_hook() {
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("cargo sets {k} for build scripts"));
    let out = PathBuf::from(var("OUT_DIR"));
    let src = PathBuf::from(var("CARGO_MANIFEST_DIR")).join("hook").join("lib.rs");
    let status = Command::new(var("RUSTC"))
        .args(["--edition", "2024", "--crate-type", "cdylib", "--crate-name", "win_dock_hook", "--target"])
        .arg(var("TARGET"))
        .args(["-C", "opt-level=s", "-C", "panic=abort", "-C", "target-feature=+crt-static", "-C", "debuginfo=0", "-C", "strip=symbols"])
        .arg("--out-dir")
        .arg(&out)
        .arg(&src)
        .status()
        .expect("couldn't run rustc for hook/lib.rs");
    assert!(status.success(), "building hook/lib.rs failed");
}
