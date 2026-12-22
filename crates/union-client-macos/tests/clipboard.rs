// Run the same Rust FFI and ARC code on a standalone process's main thread,
// substituting only the board provider. Never touch the general pasteboard.
#![cfg(target_os = "macos")]

use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
};
use union_core::wire::MAX_CLIPBOARD_TEXT_BYTES;

static UNIQUE: LazyLock<PathBuf> = LazyLock::new(|| build(true));

#[test]
fn synthetic_pasteboard() {
    // Also compile-check the native-only branch, never execute it here.
    LazyLock::force(&UNIQUE);
    run(&build(false), false);
}

#[test]
#[ignore = "requires a disposable desktop and UNION_DISPOSABLE_MAC_PASTEBOARD=1"]
fn unicode_clipboard_roundtrip() {
    assert!(env::var("UNION_DISPOSABLE_MAC_PASTEBOARD").as_deref() == Ok("1"));
    run(&UNIQUE, true);
}

#[test]
#[ignore = "requires a local pasteboard server; uses only a new private pasteboard"]
fn image_clipboard_unique_pasteboard() {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR")).join("image-clipboard-unique");
    std::fs::create_dir_all(&output).unwrap();
    let binary = output.join("roundtrip");
    compile(
        Command::new("xcrun")
            .args([
                "clang",
                "-fobjc-arc",
                "-fobjc-arc-exceptions",
                "-fblocks",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-mmacosx-version-min=14.4",
                "tests/clipboard/image.m",
                "-framework",
                "AppKit",
                "-framework",
                "CoreGraphics",
                "-framework",
                "ImageIO",
                "-framework",
                "Foundation",
                "-o",
            ])
            .arg(&binary),
    );
    let result = Command::new(binary).output().unwrap();
    assert!(
        result.status.success(),
        "private image clipboard check: {}\n{}",
        result.status,
        String::from_utf8_lossy(&result.stderr)
    );
}

fn compile(command: &mut Command) {
    let result = command.output().unwrap();
    assert!(
        result.status.success(),
        "clipboard test compilation failed:\n{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn build(disposable: bool) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = Path::new(env!("CARGO_TARGET_TMPDIR")).join(if disposable {
        "clipboard-unique"
    } else {
        "clipboard-synthetic"
    });
    std::fs::create_dir_all(&output).unwrap();
    let object = output.join("bridge.o");
    let binary = output.join("roundtrip");
    let mut clang = Command::new("xcrun");
    clang.current_dir(root).args([
        "clang",
        "-fobjc-arc",
        "-fobjc-arc-exceptions",
        "-fblocks",
        "-Wall",
        "-Wextra",
        "-Werror",
        "-mmacosx-version-min=14.4",
    ]);
    if disposable {
        clang.arg("-DDISPOSABLE_PASTEBOARD");
    }
    compile(
        clang
            .args(["-c", "tests/clipboard/bridge.m", "-o"])
            .arg(&object),
    );
    let mut rustc = Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()));
    rustc.current_dir(root).args([
        "--edition=2024",
        "-Dwarnings",
        "-Dunsafe-op-in-unsafe-fn",
        "tests/clipboard/roundtrip.rs",
        "-lframework=AppKit",
        "-lframework=Foundation",
        "-lframework=CoreGraphics",
        "-lframework=ImageIO",
        "-C",
    ]);
    rustc.arg(format!("link-arg={}", object.display()));
    if disposable {
        rustc.args(["--cfg", "disposable_pasteboard"]);
    }
    compile(rustc.arg("-o").arg(&binary));
    binary
}

fn run(binary: &Path, disposable: bool) {
    let result = Command::new(binary)
        .arg(MAX_CLIPBOARD_TEXT_BYTES.to_string())
        .output()
        .unwrap();
    // Don't forward arbitrary framework diagnostics from a native run.
    if !disposable && !result.status.success() {
        panic!(
            "synthetic clipboard checks: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    assert!(
        result.status.success(),
        "clipboard checks: {}",
        result.status
    );
}
