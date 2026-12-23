//! Cross-builds the Linux guest init the macOS CLI embeds.
//!
//! The init always comes from the CLI's own build. The CLI embeds the
//! `aarch64-unknown-linux-musl` init binary, so this script cross-builds it
//! into its own target and build directories: the outer build holds the lock
//! on both of its own (#354).

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let target = env::var("TARGET").unwrap_or_default();
    if !target.ends_with("-apple-darwin") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let embedded = out.join("pinfold-init");
    for path in [
        "src",
        "Cargo.toml",
        "../pinfold-init",
        "../../Cargo.toml",
        "../../Cargo.lock",
        "../../rust-toolchain.toml",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }

    let manifest = env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let target_dir = out.join("init-target");
    let status = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args([
            "build",
            "--locked",
            "--release",
            "--package",
            "pinfold-init",
            "--bin",
            "pinfold-init",
            "--target",
            "aarch64-unknown-linux-musl",
        ])
        .current_dir(&manifest)
        .env("CARGO_TARGET_DIR", &target_dir)
        .env("CARGO_BUILD_BUILD_DIR", &target_dir)
        // rustc ships rust-lld and puts its own copy first on the linker's PATH.
        .env("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER", "rust-lld")
        .env("CARGO_PROFILE_RELEASE_STRIP", "symbols")
        .status()
        .expect("run cargo for the embedded init");
    assert!(status.success(), "the embedded init did not build");

    let built = target_dir
        .join("aarch64-unknown-linux-musl")
        .join("release")
        .join("pinfold-init");
    fs::copy(&built, &embedded)
        .unwrap_or_else(|error| panic!("copy embedded init {}: {error}", built.display()));
    println!("cargo:rustc-env=PINFOLD_INIT={}", embedded.display());
}
