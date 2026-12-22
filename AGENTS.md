# Union engineering rules

## Product

Union is a lean native remote desktop: Windows 11 ARM64 host, Apple Silicon macOS client. The selected design and acceptance gates are in `.hermes/plans/2026-12-14_102846-lean-native-remote-desktop.md`.

The runtime must not require Sunshine, RustDesk, RDP, a browser, a cloud service, FFmpeg, a game-streaming framework, or a virtual display driver. Use native OS capture/codecs/UI. Development-only synthetic fixture generation is not a runtime dependency.

An optional privileged Windows service is a design choice, not a product requirement. Keep ordinary streaming independent of it. The goal is for the operator to review and answer the genuine Windows consent prompt from the paired Mac with the Surface closed. See `docs/roadmap.md` for the acceptance criteria and what remains unverified.

## Current execution boundary

Phase A is capability validation, not a shipping remote-desktop application. Do not start Phase B transport/product integration until actual Windows ARM64 capture/encoding, actual Mac hardware decoding, text fidelity, and closed-lid operation are evidenced. Cross-compilation does not satisfy a native gate. Local Mac-generated fixtures do not establish Windows encoder interoperability.

## Work discipline

- Follow TDD: a focused failing test, minimal change, focused pass, full relevant gates, independent spec review followed by quality review, then a scoped commit.
- Inspect generated Rust bindings and installed SDK declarations before calling an unfamiliar native API. Do not guess method signatures, capabilities, threading rules or ownership.
- Keep pure decisions in `crates/union-core`, transport in `crates/union-net`, and native behavior in its OS crate. Add only dependencies used by the current slice.
- Do not use blanket staging, discard another worker's changes, or commit private capture data, credentials, generated binaries or build output. Track `Cargo.lock` and the implementation plan.
- Record what actually ran, the exit code, and what remains unverified. A hardware object being created is not proof of real frames encoded, decoded, presented or seen.

## Safety

- Run development checks unelevated by default. Require separate authorization for service installation, elevation, driver installs, security exclusions, firewall/power-policy changes, autostart or deployment. Keep UAC and the secure desktop enabled. Never bypass or automate consent.
- Capture and native UI tests are opt-in. Do not silently capture the live desktop, access the live clipboard, inject input into arbitrary foreground apps, or send work data to another device.
- Do not start network listeners or contact the work laptop just to validate local portable code.
- Native callbacks must not unwind through FFI. Keep COM apartments and AppKit main-thread ownership correct; teardown must wait until callbacks are quiescent.
- Never pretend software encoding/decoding meets a hardware-required gate. Unsupported/native-unavailable paths must be explicit and non-successful for the full probe.

## Validation

Use the exact commands documented by the current README and each capability report under `docs/validation/`. Run native commands on the corresponding OS and distinguish unit tests from explicit real-device probes. Scratch work belongs under `$TMPDIR` or the Hermes scratch directory; build-owned artifacts/evidence belong under `target/` and are not committed.
