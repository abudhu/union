#![cfg(target_os = "macos")]

#[test]
fn file_clipboard_native_panel_and_isolated_pasteboard() {
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("file-clipboard-native");
    let compile = std::process::Command::new("xcrun")
        .args([
            "clang",
            "-fobjc-arc",
            "-fobjc-arc-exceptions",
            "-fblocks",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-mmacosx-version-min=14.4",
            "tests/file_clipboard/isolated.m",
            "-framework",
            "AppKit",
            "-o",
        ])
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        compile.status.success(),
        "{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let run = std::process::Command::new(path)
        .arg(env!("CARGO_TARGET_TMPDIR"))
        .status()
        .unwrap();
    assert!(run.success());
}
