// Real CoreMedia ownership + Objective-C exceptions, but no decoder or UI.
// Fault doubles and interposition exist only in the standalone test executable.
#![cfg(target_os = "macos")]

use std::{path::Path, process::Command};

#[test]
fn native_exception_cleanup() {
    run_native(&[]);
}

#[test]
#[ignore = "explicit synthetic offscreen test on a Metal device"]
fn metal_sharper_fit() {
    run_native(&["--metal-only"]);
}

fn run_native(args: &[&str]) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("native-exception-cleanup");
    std::fs::create_dir_all(&output_dir).unwrap();
    let binary = output_dir.join(if args.is_empty() {
        "probe-exceptions"
    } else {
        "probe-metal"
    });
    let mut command = Command::new("xcrun");
    command.current_dir(root).args([
        "clang",
        "tests/native_exception_cleanup.m",
        "-fobjc-arc",
        "-fblocks",
        "-Wall",
        "-Wextra",
        "-Werror",
        "-mmacosx-version-min=14.4",
    ]);
    // Match the shipping bridge's ARC unwind setting: RED must also detect
    // transferred-owner leaks caused by a missing production compiler flag.
    let arc_exceptions = include_str!("../build.rs")
        .lines()
        .any(|line| line.trim() == "\"-fobjc-arc-exceptions\",");
    if arc_exceptions {
        command.arg("-fobjc-arc-exceptions");
    }
    for framework in [
        "AppKit",
        "AVFoundation",
        "QuartzCore",
        "CoreMedia",
        "CoreVideo",
        "CoreGraphics",
        "IOSurface",
        "Metal",
        "CoreFoundation",
        "VideoToolbox",
    ] {
        command.args(["-framework", framework]);
    }
    let compiled = command.arg("-o").arg(&binary).output().unwrap();
    assert!(
        compiled.status.success(),
        "test compilation failed:\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let result = Command::new(binary).args(args).output().unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    println!("{stdout}");
    assert!(
        result.status.success(),
        "native ownership/exception checks failed ({:?}):\n{stdout}\n{stderr}",
        result.status.code()
    );
    assert!(
        arc_exceptions,
        "production bridge requires ARC exception cleanup"
    );
}
