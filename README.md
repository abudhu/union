# Union

A lean native remote-desktop project for a **Windows 11 ARM64** work PC and an **Apple Silicon Mac**: a half-screen bordered/borderless Windows view, one keyboard/mouse, and native text/file clipboard and drag-copy integration.

## Status: native feasibility, not a finished desktop app

Implementation is at **Phase A** of [the implementation plan](.hermes/plans/2026-12-14_102846-lean-native-remote-desktop.md). The immediate deliverables are portable safety/protocol tests and explicit native capability probes. The project does not yet provide a connected remote-desktop session.

The runtime design does not retain Sunshine, RustDesk or RDP and does not add a browser, cloud, streaming framework, privileged service or virtual display driver. Native hardware encoding/decoding and closed-lid display availability must be proved on the real devices before product integration.

## Requirements

- Rust 1.96.0 with rustfmt/clippy.
- Mac development: Apple Silicon macOS and the Apple development SDK.
- Windows development/probing: Windows 11 ARM64, native ARM64 MSVC Rust target and the Windows SDK/C++ build tools; ordinary interactive user session.
- Approval to run screen-sharing software and exchange work data. The application cannot bypass managed-device policy or create a missing active display after the lid closes.

## Validation evidence

Capability reports are stored under `docs/validation/`. They must distinguish portable tests, cross-target type checking, native execution, and real two-device interoperability. Build/probe artifacts remain under `target/`; no work-document screen captures or credentials belong in Git.

Developer constraints and gate behavior are in [AGENTS.md](AGENTS.md). Concrete probe commands will be recorded here after their actual invocation has been verified.
