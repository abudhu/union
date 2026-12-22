// Offline SDK bridge: no external C framework and no media runtime dependency.
// This is explicitly provisional until objc2 0.6/framework 0.3 are available.
use std::{env, path::PathBuf, process::Command};
fn main() {
    println!("cargo:rerun-if-changed=native/probe.m");
    println!("cargo:rerun-if-changed=native/clipboard.m");
    println!("cargo:rerun-if-changed=native/keyboard.h");
    println!("cargo:rerun-if-changed=native/image_input.h");
    println!("cargo:rerun-if-changed=native/display.h");
    println!("cargo:rerun-if-changed=native/sharp_queue.h");
    println!("cargo:rerun-if-changed=native/sharp_pass.h");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        _ => panic!("unsupported Mac architecture"),
    };
    for unit in ["probe", "clipboard"] {
        let status = Command::new("xcrun")
            .args(["clang", "-c"])
            .arg(format!("native/{unit}.m"))
            .args([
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
            .arg(out.join(format!("{unit}.o")))
            .status()
            .expect("Xcode clang required");
        assert!(status.success(), "native SDK bridge compilation failed");
    }
    let status = Command::new("xcrun")
        .args(["ar", "crs"])
        .arg(out.join("libunion_probe.a"))
        .arg(out.join("probe.o"))
        .arg(out.join("clipboard.o"))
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
        "CoreGraphics",
        "Metal",
        "CoreFoundation",
        "VideoToolbox",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
