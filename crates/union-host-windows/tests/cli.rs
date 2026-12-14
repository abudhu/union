//! Executable CLI checks. These never opt into capture on Windows. The
//! non-Windows negative cases prove platform rejection, not Windows acceptance.
use std::io::{self, Write};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const WORKER_FLAG: &str = "--union-internal-worker-v1";
const PRELUDE: &[u8] = b"UNION-HOST-WORKER/1\n";

fn invoke(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_union-host"))
        .args(args)
        .env_remove("UNION_HOST_PROBE_CHILD")
        .output()
        .expect("run actual union-host test executable")
}

fn invoke_with_legacy_env(args: &[&str], stdin: Stdio) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_union-host"))
        .args(args)
        .env("UNION_HOST_PROBE_CHILD", "1")
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start actual union-host test executable");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().unwrap(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            result => {
                let killed = child.kill();
                let reaped = child.wait();
                panic!("worker fixture did not exit: {result:?}; kill={killed:?}; wait={reaped:?}");
            }
        }
    }
}

fn prefilled_pipe(bytes: &[u8]) -> Stdio {
    let (reader, mut writer) = io::pipe().unwrap();
    writer.write_all(bytes).unwrap();
    drop(writer);
    reader.into()
}

#[test]
fn worker_rejects_missing_wrong_truncated_and_extra_preludes() {
    for (name, stdin) in [
        ("null stdin", Stdio::null()),
        ("empty pipe", prefilled_pipe(b"")),
        ("wrong", prefilled_pipe(&[b'x'; PRELUDE.len()])),
        ("truncated", prefilled_pipe(&PRELUDE[..PRELUDE.len() - 1])),
        ("extra data", prefilled_pipe(&[PRELUDE, b"x"].concat())),
    ] {
        let output = invoke_with_legacy_env(&[WORKER_FLAG, "--inventory-only", "--json"], stdin);
        assert_eq!(output.status.code(), Some(2), "{name}: {output:?}");
        assert!(output.stdout.is_empty(), "{name}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("worker handoff rejected:"),
            "{name}: {output:?}"
        );
    }
}

#[cfg(not(windows))]
#[test]
fn worker_accepts_exact_prelude_from_pipe() {
    let output = invoke_with_legacy_env(
        &[WORKER_FLAG, "--inventory-only", "--json"],
        prefilled_pipe(PRELUDE),
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stderr.is_empty(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["mode"], "inventory_only");
    assert_eq!(report["architecture"]["status"], "unsupported");
    assert_eq!(report["capture"]["status"], "not_run");
}

#[test]
fn internal_flag_needs_first_position_and_explicit_mode() {
    for (args, reason) in [
        (
            &["--inventory-only", WORKER_FLAG, "--json"][..],
            "unknown, duplicate or misplaced argument",
        ),
        (
            &[WORKER_FLAG, "--json"],
            "explicit --probe or --inventory-only",
        ),
        (
            &[WORKER_FLAG, "--help"],
            "explicit --probe or --inventory-only",
        ),
    ] {
        let output = invoke_with_legacy_env(args, prefilled_pipe(PRELUDE));
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(reason),
            "{args:?}: {output:?}"
        );
    }
}

#[test]
fn no_mode_is_rejected_without_probing() {
    let output = invoke(&[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("explicit --probe or --inventory-only")
    );
}

#[test]
fn help_exposes_unverified_native_gate_and_cpu_conversion() {
    let output = invoke(&["--help"]);
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("native Windows execution NOT VERIFIED"));
    assert!(help.contains("PROBE ONLY: captured BGRA pixels are CPU-read back"));
}

#[test]
fn invalid_duration_fails_before_probing() {
    let output = invoke(&["--probe", "--seconds", "0", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
}

#[cfg(not(windows))]
#[test]
fn non_windows_probe_reports_actual_platform_and_exit_two() {
    let output = invoke(&["--probe", "--seconds", "1", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["os"], std::env::consts::OS);
    assert_eq!(report["process_arch"], std::env::consts::ARCH);
    assert_eq!(report["architecture"]["status"], "unsupported");
    assert_eq!(report["capture"]["status"], "not_run");
    assert_eq!(report["encoding"]["status"], "not_run");
    assert_eq!(report["capture_frames_copied"], 0);
    assert_eq!(report["encoded_samples"], 0);
    assert!(report["native_arch"].is_null());
    assert!(report["hardware_mfts"].as_array().unwrap().is_empty());
}

#[cfg(not(windows))]
#[test]
fn non_windows_inventory_with_legacy_env_is_not_a_fake_empty_success() {
    let output = invoke_with_legacy_env(&["--inventory-only", "--json"], Stdio::null());
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stderr.is_empty(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["mode"], "inventory_only");
    assert_eq!(report["architecture"]["status"], "unsupported");
    assert!(report["stop_reason"].is_null());
    assert_eq!(report["inventory"]["status"], "not_run");
    assert_eq!(report["encoding"]["status"], "not_run");
    assert_eq!(report["shutdown"]["status"], "not_run");
}
