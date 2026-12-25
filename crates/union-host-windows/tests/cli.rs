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
    invoke_with_legacy_env_and_stdout(args, stdin, Stdio::piped())
}

fn invoke_with_legacy_env_and_stdout(args: &[&str], stdin: Stdio, stdout: Stdio) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_union-host"))
        .args(args)
        .env("UNION_HOST_PROBE_CHILD", "1")
        .stdin(stdin)
        .stdout(stdout)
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
fn window_owner_cannot_launch_other_modes_or_use_an_unframed_pipe() {
    for flag in ["--union-desktop-owner-v1", "--union-desktop-while-open-v1"] {
        check_owner_handoff(flag);
    }
}

fn check_owner_handoff(flag: &str) {
    for tail in [
        vec!["--inventory-only", "--json"],
        vec!["--help"],
        vec![WORKER_FLAG, "--inventory-only", "--json"],
    ] {
        let mut args = vec![flag];
        args.extend(tail);
        let result = invoke_with_legacy_env(&args, prefilled_pipe(b"UNION-DESKTOP/1\n"));
        assert_eq!(result.status.code(), Some(2));
        assert!(result.stdout.is_empty());
    }
    for frame in [b"" as &[u8], b"UNION-DESKTOP/1", PRELUDE] {
        let output = invoke_with_legacy_env(
            &[
                flag,
                "--serve-control",
                "192.168.1.3:44243",
                "192.168.1.4",
                "test.cert",
                &"aa".repeat(32),
                "--monitor-index",
                "0",
                "--until-disconnect",
                "--json",
            ],
            prefilled_pipe(frame),
        );
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
    }
}

#[cfg(not(windows))]
#[test]
fn desktop_owner_relay_returns_the_real_worker_platform_refusal() {
    for flag in ["--union-desktop-owner-v1", "--union-desktop-while-open-v1"] {
        check_owner_relay(flag);
    }
}

#[cfg(not(windows))]
fn check_owner_relay(flag: &str) {
    let output = invoke_with_legacy_env(
        &[
            flag,
            "--serve-control",
            "192.168.1.3:44243",
            "192.168.1.4",
            "test.cert",
            &"aa".repeat(32),
            "--monitor-index",
            "0",
            "--until-disconnect",
            "--json",
        ],
        prefilled_pipe(b"UNION-DESKTOP/1\n"),
    );
    assert_eq!(output.status.code(), Some(2));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["architecture"]["status"], "unsupported");
    assert_eq!(report["live_view"]["until_disconnect"], true);
    assert_eq!(report["capture"]["status"], "not_run");
}

#[test]
fn synthetic_comparison_cannot_be_combined_with_capture_or_launch_a_worker_by_accident() {
    let flag = "--codec-benchmark";
    let gop = "--h264-gop-benchmark";
    for args in [
        &[gop, "--probe"][..],
        &["--video-capabilities", gop],
        &[gop, flag, "results"],
        &["--union-desktop-owner-v1", gop],
        &[flag][..],
        &[flag, "--probe"],
        &[flag, "--monitor-index", "0"],
        &["--probe", flag, "results"],
        &["--video-capabilities", flag, "--json"],
        &[WORKER_FLAG, flag, "h264-24"],
        &["--union-desktop-owner-v1", flag, "results"],
    ] {
        let result = invoke(args);
        assert!(!result.status.success(), "{args:?}");
        assert!(result.stdout.is_empty());
    }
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

#[cfg(unix)]
#[test]
fn synthetic_worker_rejects_non_pipe_stdout_with_valid_handoff() {
    // Run the real CLI only where even a regression cannot invoke native encoding.
    let path =
        std::env::temp_dir().join(format!("union-host-worker-{}.stdout", std::process::id()));
    let file = std::fs::File::create_new(&path).unwrap();
    // Unlink only our scratch file; the child still gets an open regular file.
    std::fs::remove_file(path).unwrap();
    for (name, stdout) in [
        ("regular file", Stdio::from(file.try_clone().unwrap())),
        ("null device", Stdio::null()),
    ] {
        let output = invoke_with_legacy_env_and_stdout(
            &[WORKER_FLAG, "--synthetic-fixture", "new.h264", "--json"],
            prefilled_pipe(PRELUDE),
            stdout,
        );
        assert_eq!(output.status.code(), Some(2), "{name}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).trim_end(),
            "worker handoff rejected: stdout must be a pipe for a synthetic fixture",
            "{name}: {output:?}"
        );
    }
    assert_eq!(file.metadata().unwrap().len(), 0, "worker wrote to stdout");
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

#[test]
fn synthetic_output_syntax_is_separate_from_capture_and_inventory() {
    let output = invoke(&["--help"]);
    assert!(String::from_utf8_lossy(&output.stdout).contains("--synthetic-fixture"));
    for args in [
        vec!["--probe", "--synthetic-fixture", "new.h264", "--json"],
        vec![
            "--inventory-only",
            "--synthetic-fixture",
            "new.h264",
            "--json",
        ],
        vec!["--synthetic-fixture", "--json"],
        vec!["--synthetic-fixture", "", "--json"],
        vec![
            "--synthetic-fixture",
            "new.h264",
            "--monitor-index",
            "0",
            "--json",
        ],
        vec![
            "--synthetic-fixture",
            "new.h264",
            "--seconds",
            "1",
            "--json",
        ],
    ] {
        let output = invoke(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
    }
}

#[cfg(not(windows))]
#[test]
fn synthetic_mode_uses_the_worker_but_cannot_export_on_mac() {
    let output = invoke(&["--synthetic-fixture", "new test card.h264", "--json"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["mode"], "synthetic_fixture");
    assert_eq!(report["encode_input_source"], "WINDOWS_SYNTHETIC_TEXT_CARD");
    assert_eq!(report["architecture"]["status"], "unsupported");
    assert_eq!(report["capture"]["status"], "not_run");
    assert_eq!(report["capture_frames_received"], 0);
    assert_eq!(report["capture_frames_copied"], 0);
    assert_eq!(report["capture_frames_released"], 0);
    assert_eq!(report["synthetic_fixture"]["status"], "not_run");
    assert_eq!(report["synthetic_fixture"]["bytes"], 0);
}

#[test]
fn synthetic_stream_rejects_capture_and_file_arguments() {
    for args in [
        &["--synthetic-stream"][..],
        &["--synthetic-stream", "--probe", "--json"],
        &["--synthetic-stream", "--seconds", "1", "--json"],
        &["--synthetic-stream", "--monitor-index", "0", "--json"],
        &["--synthetic-stream", "would-be-output.h264", "--json"],
    ] {
        let output = invoke(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
    }
}

#[cfg(not(windows))]
#[test]
fn synthetic_stream_is_supervised_json_only_and_non_successful_on_mac() {
    let output = invoke(&["--synthetic-stream", "--json"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stderr.is_empty());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["mode"], "synthetic_stream");
    assert_eq!(report["architecture"]["status"], "unsupported");
    assert_eq!(report["capture"]["status"], "not_run");
    assert_eq!(report["encoding"]["status"], "not_run");
    assert_eq!(report["encoded_samples"], 0);
    assert!(report.get("synthetic_fixture").is_none());
}

#[cfg(not(windows))]
#[test]
fn video_loopback_is_explicit_supervised_and_windows_only() {
    for args in [
        &["--synthetic-video-loopback"][..],
        &["--synthetic-video-loopback", "--synthetic-stream", "--json"],
        &["--synthetic-video-loopback", "--probe", "--json"],
        &["--synthetic-video-loopback", "--seconds", "1", "--json"],
        &["--synthetic-video-loopback", "media.h264", "--json"],
    ] {
        let output = invoke(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty());
    }
    let output = invoke(&["--synthetic-video-loopback", "--json"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stderr.is_empty());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["mode"], "synthetic_video_loopback");
    assert_eq!(report["architecture"]["status"], "unsupported");
    assert_eq!(report["capture"]["status"], "not_run");
    assert!(report.get("typed_loopback").is_none());
    assert!(report.get("synthetic_fixture").is_none());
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

#[test]
fn pair_export_is_never_an_internal_worker_mode() {
    let output = invoke_with_legacy_env(
        &[WORKER_FLAG, "--pair-export", "new public cert.der"],
        prefilled_pipe(PRELUDE),
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("pair export is not a worker mode"));
}

#[cfg(not(windows))]
#[test]
fn live_mode_worker_round_trips_monitor_and_duration_without_capture() {
    for (flag, mode, gpu, fps, share) in [
        ("--serve-view", "serve_view", false, 30, false),
        ("--serve-control", "serve_control", false, 30, false),
        ("--serve-control", "serve_control", true, 30, false),
        ("--serve-control", "serve_control", true, 60, false),
        ("--serve-control", "serve_control", true, 60, true),
    ] {
        let mut arguments = vec![
            flag,
            "192.168.1.10:4433",
            "192.168.1.11",
            "mac public.der",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "--monitor-index",
            "2",
        ];
        if gpu {
            arguments.push("--gpu-input");
        }
        if fps == 60 {
            arguments.extend(["--fps", "60", "--mbps", "16"]);
        }
        if share {
            arguments.extend(["--local-cursor", "--clipboard", "both"]);
        }
        arguments.extend(["--seconds", "4", "--json"]);
        let output = invoke(&arguments);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["mode"], mode);
        assert!(report["live_view"]["input"].is_null());
        assert_eq!(report["live_view"].get("clipboard").is_some(), share);
        assert_eq!(report["architecture"]["status"], "unsupported");
        assert_eq!(report["capture"]["status"], "not_run");
        assert_eq!(report["requested_monitor_index"], 2);
        assert_eq!(report["requested_seconds"], 4);
        assert_eq!(report["live_view"]["gpu_input_requested"], gpu);
        assert_eq!(report["live_view"]["requested_fps"], fps);
        assert_eq!(
            report["live_view"]["target_mbps"],
            if fps == 60 { 16 } else { 8 }
        );
        assert!(report["live_view"]["verified_bitrate_bps"].is_null());
        assert!(report["live_view"]["verified_encoder_fps"].is_null());
        assert!(report["conversion_path"].is_null());
        assert_eq!(report["live_view"]["video_lane_opened"], false);
        assert_eq!(report["live_view"]["first_frame_published"], false);
    }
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
