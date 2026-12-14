// Offline SDK bridge: no external C framework and no media runtime dependency.
// This is explicitly provisional until objc2 0.6/framework 0.3 are available.
use std::{env, path::PathBuf, process::Command};
fn main() {
    println!("cargo:rerun-if-changed=native/probe.m");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        _ => panic!("unsupported Mac architecture"),
    };
    let status = Command::new("xcrun")
        .args([
            "clang",
            "-c",
            "native/probe.m",
            "-fobjc-arc",
            "-fobjc-arc-exceptions",
            "-fblocks",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-mmacosx-version-min=14.4",
            "-arch",
            arch,
            "-o",
        ])
        .arg(out.join("probe.o"))
        .status()
        .expect("Xcode clang required");
    assert!(status.success(), "native SDK bridge compilation failed");
    let status = Command::new("xcrun")
        .args(["ar", "crs"])
        .arg(out.join("libunion_probe.a"))
        .arg(out.join("probe.o"))
        .status()
        .expect("Xcode ar required");
    assert!(status.success(), "native bridge archive failed");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=union_probe");
    // Rust otherwise advertises its default 11.0 despite the bridge's APIs.
    println!("cargo:rustc-link-arg=-mmacosx-version-min=14.4");
    for framework in [
        "AppKit",
        "AVFoundation",
        "QuartzCore",
        "CoreMedia",
        "CoreVideo",
        "CoreFoundation",
        "VideoToolbox",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
