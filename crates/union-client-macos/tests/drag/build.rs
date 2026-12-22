use std::path::Path;

pub(super) fn compile(source: &str, executable: &Path) {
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
        .arg(executable)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
}
