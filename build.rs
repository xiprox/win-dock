//! Embeds rust-dock.manifest in rust-dock.exe.
//!
//! rust-dock.exe is a console program, so `--quit`, `--list` and the other flags print to the
//! terminal you run them from. Windows gives a console program a console window of its own when
//! it starts from Explorer or a shortcut, so the manifest asks Windows 11 24H2 and later not to
//! (https://learn.microsoft.com/en-us/windows/console/console-allocation-policy). The linker
//! merges it with the manifest it writes itself and embeds the result.

fn main() {
    println!("cargo:rerun-if-changed=rust-dock.manifest");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR for build scripts");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{dir}\\rust-dock.manifest");
}
