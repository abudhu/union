#![cfg(target_os = "macos")]

fn compile(source: &str, binary: &str) -> std::path::PathBuf {
    let executable = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(binary);
    let build = std::process::Command::new("xcrun")
        .args([
            "clang",
            "-fobjc-arc",
            "-fobjc-arc-exceptions",
            "-fblocks",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-mmacosx-version-min=14.4",
            source,
            "-framework",
            "AppKit",
            "-o",
        ])
        .arg(&executable)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    executable
}

#[test]
fn drag_copy_offscreen_appkit_adapters() {
    let executable = compile("tests/drag/offscreen.m", "drag-copy-appkit");
    assert!(
        std::process::Command::new(executable)
            .arg(env!("CARGO_TARGET_TMPDIR"))
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn drag_gate_macos_build_and_check_map_without_window() {
    let executable = compile("tests/drag/live.m", "union-drag-gate-macos");
    assert!(
        std::process::Command::new(executable)
            .arg("--check-map")
            .status()
            .unwrap()
            .success()
    );
}
