# Union — Windows consent and elevated-app handoff for Opus 5.6

**Work on `feat/opus-windows-consent` only.** The starting code is `0d79678` on `feat/live-hevc`, not the repository's default branch. Use the separate checkout. Don't switch or clean the original checkout, merge into the baseline, or commit local pairing material, trial logs, binaries or screenshots.

## The user’s problem

> I want to leave my work Surface plugged in with its lid closed and use its existing Windows desktop in a window on my Mac. Moving into the picture should let me work in Windows; moving out should give my Mac its mouse and keyboard back. When Windows asks for permission, I want to read the actual prompt and decide Yes or No myself. I should never have to open the laptop to recover control.

**Union must remain the only Mac interface.** Installing a supporting Windows component with administrator approval is acceptable. Switching to Moonlight, Sunshine, TeamViewer, RDP, another console or a second login is not. A previous companion-app experiment was explicitly rejected and reverted. The operator's experience with other products is a usability reference, not proof that a specific API or service architecture works here.

## What is established

- Windows 11 ARM64 Surface, Qualcomm hardware encoding, built-in 2496 × 1664 display, Wi-Fi. Apple Silicon Mac on Ethernet, ultrawide display. One paired peer on the LAN. The Mac window can be bordered or borderless. Teams camera and microphone stay on the Surface.
- Current pipeline: Windows Graphics Capture → D3D11 conversion → Media Foundation hardware H.264 → authenticated QUIC → VideoToolbox hardware decode → native macOS viewer with Metal **Sharper Fit**. Default 24 Mbps, **60 fps requested**, not a sustained-rate claim. Keep this path intact; the operator judged responsiveness and typing good. HEVC trials did not show a useful subjective advantage.
- A supervised 12-minute closed-lid session and a fresh one-minute connection passed. Neither tested elevation. Bidirectional opt-in text clipboard worked. This isn't evidence of all-day operation, wake from sleep, or end-to-end latency.
- The ordinary session pauses capture and input when the Windows desktop becomes unavailable. The viewer covers the picture and requires a fresh observation and grant on return. A desktop switch alone does not identify UAC. In one run the operator **declined locally** and immediately regained typing and window movement. A later video-lane reset was a separate failure.
- **Most diagnostic reproduction:** after **accepting locally**, video returned. With elevated PowerShell in front, Mac input could not even select an ordinary window. Selecting ordinary PowerShell physically on the Surface restored control. Refocusing the elevated window reproduced the loss. In a prior run the Mac reported four grants and 1,543 sent input frames after the last pause; Windows counted 1,560 insertions. These are different units and neither proves application delivery. A green border means a grant, not successful interaction.
- The ARM64 VM's own console could display a prompt. That is not Union evidence. A VM receiver got all 11 test events after a manual foreground switch; Windows had also refused a programmatic foreground change from an ordinary app. Don't attribute every failure to one cause.

## Separate the three questions

1. **Recovery:** Can the operator return to an ordinary Windows app from Union when an elevated window has focus, without stale input or physical intervention?
2. **Elevated application:** Does the intended application actually receive fresh keyboard and mouse events after a deliberate switch? Distinguish visibility, permission to send, OS insertion and application receipt.
3. **Genuine consent:** Is there a documented, organization-approved Windows mechanism that supports personal review and choice inside Union under unchanged policy? Establish feasibility separately. A successful installer, elevated process, running service, visible prompt or VM console is not a pass.

Start with a source-backed feasibility assessment. Identify which guarantees Windows documents, which are hypotheses, and which need hardware evidence. Recommend the smallest supported design, including trust boundaries, failure behavior and rollback. Don't assume a service is necessary or sufficient. If a requirement cannot be met through a supported interface, document the blocker precisely rather than replacing the workflow or claiming success. Keep ordinary-session improvements independently testable.

Preserve UAC and secure desktop, existing Windows policies, explicit pairing, least privilege and the local emergency release (**Control–Option–Escape**). No automated consent, imitation prompts, credential capture or forwarding, bypass of protected-desktop isolation, or blanket elevation of the network-facing host. Keep clipboard, network parsing and media processing out of privileged components. Don't replay held keys, clicks, scroll or old clipboard data after an interruption. Losing authority must stop input, not silently reacquire it.

## Read these first

- [Engineering rules](../AGENTS.md), [current roadmap and trial evidence](roadmap.md), [operator instructions](../README.md), [protocol](protocol-v1.md). The dated implementation plan describes the original prototype. Keep its validation gates; do not mistake early architectural assumptions for user requirements. If a gate conflicts with proposed runtime work, flag it before proceeding.
- Windows: [launcher](../apps/windows/), [host sources](../crates/union-host-windows/src/). `ordinary.rs` describes the current process boundary. `interactive.rs` and `interactive/native.rs` distinguish insertion and cleanup from delivery. `windows_live.rs` and `live_boundary.rs` coordinate desktop pauses and video. `report.rs` defines the counters. `live_input.rs` concerns **encoder** input, not keyboard events.
- Mac: [launcher](../apps/macos/), [native viewer](../crates/union-client-macos/native/), [input routing](../crates/union-client-macos/src/native/input_window.rs). `image_input.h` owns focus and re-entry; `display.h` owns the cover; `probe.m` pumps AppKit; `input_window/sharing.rs` gates text sharing. `tests/hover_gap.inc` exercises desktop interruptions.
- Shared decisions: [union-core](../crates/union-core/src/). Transport and session state: [union-net](../crates/union-net/src/). The two OS crates use standalone Cargo manifests, not the root workspace.
- Microsoft: [UAC and secure desktop](https://learn.microsoft.com/en-us/windows/security/application-security/application-control/user-account-control/how-it-works), [input integrity limits](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput), [service isolation](https://learn.microsoft.com/en-us/windows/win32/services/interactive-services). Check current SDK declarations and generated Rust bindings rather than guessing.

## Validation and delivery

Use focused tests, then the relevant checks in the README and [validation reports](validation/). Mac examples from the repo root with the toolchain and dependencies installed:

```sh
apps/macos/package.sh check
cargo test --offline --locked --manifest-path crates/union-client-macos/Cargo.toml --test native_exception_cleanup -- --exact native_exception_cleanup --nocapture
cargo test --offline --locked --manifest-path crates/union-client-macos/Cargo.toml --lib -- native::input_window:: presentation::
```

The disposable MacVisor Windows ARM64 VM is named `union-baseline`. Verify availability and capabilities in your own session. Previously the Windows guest interface offered display interaction, not guest command/file execution. Do not assume prior agent tools, private files, SDK caches, shared folders or fixture data exist in the new checkout. Use only approved synthetic material and owned disposable test windows. No live work-device capture, clipboard reads, deployment, service installation or policy changes from this brief. Keep native tests supervised and within the repo's authorization rules. Cross-compiling isn't a native test; a VM isn't the Surface's GPU or lid.

For each result record the build, platform, commands, exit codes, observable effects and remaining unknowns. For paired trials compare the matching Mac `Last Trial.txt` and Windows `Windows Trial.txt` locally; don't publish their contents. Require the human operator to verify the real publisher/action, both decisions, ordinary and elevated app behavior, no stale input on focus loss or disconnect, and a fresh reconnect with the lid closed. Report each separately as passed, failed or untested. Return scoped commits on the Opus branch and a concise account of what the operator can actually do now.
