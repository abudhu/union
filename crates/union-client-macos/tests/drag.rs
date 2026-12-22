#![cfg(target_os = "macos")]

#[test]
fn drag_copy_offscreen_appkit_adapters() {
    let executable = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("drag-copy-appkit");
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
            "tests/drag/offscreen.m",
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
    assert!(
        std::process::Command::new(executable)
            .arg(env!("CARGO_TARGET_TMPDIR"))
            .status()
            .unwrap()
            .success()
    );
}
