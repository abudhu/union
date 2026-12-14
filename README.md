# Union

A lean native remote-desktop project for a **Windows 11 ARM64** work PC and an **Apple Silicon Mac**: a half-screen bordered/borderless Windows view, one keyboard/mouse, and native text/file clipboard and drag-copy integration.

## Status: loopback sessions verified, not a finished desktop app

[Phase A native feasibility](docs/validation/gate-a.md), [B1 loopback pairing](docs/validation/phase-b1-pairing.md), and [B2 loopback session transport](docs/validation/phase-b2-session.md) have passed. The project does not yet provide a connected remote-desktop session. See the [implementation plan](.hermes/plans/2026-12-14_102846-lean-native-remote-desktop.md) for what remains.

The runtime design does not retain Sunshine, RustDesk or RDP and does not add a browser, cloud, streaming framework, privileged service or virtual display driver. Native hardware encoding/decoding and closed-lid display availability must be proved on the real devices before product integration.

## Requirements

- Rust 1.96.0 with rustfmt/clippy.
- Mac development: Apple Silicon macOS and the Apple development SDK.
- Windows probe: Windows 11 ARM64 and an ordinary interactive user session. Build tools can stay on the Mac; see the [ARM64 cross-build instructions](docs/validation/windows-cross-build.md).
- Approval to run screen-sharing software and exchange work data. The application cannot bypass managed-device policy or create a missing active display after the lid closes.

## What has actually run

The parent reran the portable core tests, Mac package tests, PE-parser tests and strict Rust lint/format gates. It also ran the native Mac probe against a locally generated synthetic H.264 fixture: hardware-required decoding and 90/90 frame enqueues succeeded, with balanced image ownership and quiescent decoder shutdown. This is a local capability result, **not** Windows interoperability or a completed remote-desktop session.

The first connected prototype will retain the Mac probe's tested, compiler-checked Objective-C SDK bridge for video decoding and presentation. The `objc2` migration is deferred. The video path uses Apple system frameworks only; FFmpeg was used only to generate development test input.

See the [Gate A checkpoint](docs/validation/gate-a.md), [portable core report](docs/validation/phase-a-core.md), [Mac report](docs/validation/phase-a-macos.md) and [Windows report](docs/validation/phase-a-windows.md). **Single-frame native feasibility passed:** the Surface captured and hardware-encoded a frame both open- and closed-lid; the Mac hardware-decoded and displayed a separate Surface-encoded text card, with slight blur on the smallest readable text judged acceptable for this phase. This does not establish sustained streaming performance or complete the planned Mac bindings migration. B2 verified authenticated session ownership, control progress under bulk backpressure, and teardown using synthetic loopback traffic, not a native desktop stream.

## Run the core and loopback tests

```sh
CARGO_TARGET_DIR=target/core cargo test --locked -p union-core
CARGO_TARGET_DIR=target/phase-b2-net-parent cargo +1.96.0 test --offline --locked --workspace
```

The native capability crates are temporarily standalone during Phase A. Unit tests do not capture a desktop or initialize the Mac display probe:

```sh
CARGO_TARGET_DIR=target/macos-probe cargo test --locked --manifest-path crates/union-client-macos/Cargo.toml
python3 -m unittest discover -s scripts/tests -p test_verify_pe_arm64.py -v
```

## Repeat the existing Mac native probe

For the already-built Phase A artifact and the development fixture generated in this checkout:

```sh
target/macos-probe/debug/union-client-macos --probe-decode target/probes/LOCAL_MAC_SYNTHETIC_640x360_30.h264 --seconds 3 --json --source LOCAL_MAC_SYNTHETIC
```

This opens only the probe's own test-pattern window for three seconds. Add `--headless` to exercise decoding without opening a window. The fixture and binary are build artifacts, not tracked distribution files; generation commands and hashes are in the Mac report. No production screen content is needed.

## Validation evidence

Reports distinguish portable tests, cross-target type checking, native execution, and real two-device interoperability. Build/probe artifacts remain under `target/`; no work-document screen captures or credentials belong in Git. Developer constraints and gate behavior are in [AGENTS.md](AGENTS.md).
