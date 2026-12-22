#![cfg(target_os = "macos")]

#[path = "drag/build.rs"]
mod native_probe;

fn compile(source: &str, binary: &str) -> std::path::PathBuf {
    let executable = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(binary);
    native_probe::compile(source, &executable);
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
fn drag_gate_macos_build_and_check_map_and_fixture_paths_without_window() {
    let executable = compile("tests/drag/live.m", "union-drag-gate-macos");
    assert!(
        std::process::Command::new(&executable)
            .arg("--check-map")
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new(executable)
            .arg("--check-fixture-paths")
            .arg(std::env::temp_dir())
            .status()
            .unwrap()
            .success()
    );
}
