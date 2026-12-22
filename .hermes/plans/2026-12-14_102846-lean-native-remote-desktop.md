# Union Lean Native Remote Desktop Implementation Plan

> **2026-12-21 update:** The [Union roadmap](../../docs/roadmap.md) records the current user-approved priorities and distinguishes product requirements from initial architecture choices. The dated context, phase order and proposed host model below are the original engineering plan, not a record of current test results or user-imposed privilege restrictions. Existing safety and authorization requirements still apply.

> **For Hermes:** Use the `subagent-driven-development` skill to implement this plan task-by-task. This document authorizes no implementation, installation, policy change, or deployment by itself.

**Goal:** Build a lean Rust application that shows Amit’s Windows 11 ARM64 work desktop in a bordered or borderless half-screen Mac window, with responsive keyboard/mouse control, closed-lid operation, and bidirectional text/file copy-paste and Finder↔Explorer file drag-and-drop.

**Architecture:** Connect a native Windows host and Mac client directly over an authenticated, encrypted LAN connection. Keep ordinary streaming in the logged-in Windows user session. An optional, separately authorized Windows service may support additional capabilities. Use Windows Graphics Capture, D3D11 and a proven hardware Media Foundation H.264 encoder on Windows; use VideoToolbox hardware decoding and an AppKit video surface on Mac. Carry control, video, optional playback audio and file data on separate QUIC streams, with bounded buffering and explicit clipboard/drag-and-drop adapters; do not depend on Sunshine, RustDesk, RDP, a browser or a cloud service.

**Tech stack:** Rust 2024; `windows` bindings; a narrow Objective-C SDK bridge for the first Mac prototype (`objc2` migration deferred; see A6); Tokio; Quinn/rustls; serde/postcard; SHA-256; OS credential stores. OS codecs and native UI only: no FFmpeg bundle, Electron, WebView, Qt, GTK, gamepad stack or custom driver.

---

## 1. Current context and decisions

### Verified context

- The active workspace is `/Users/amitrajbudhu/Git/union`. Inspection found only `.git/`, an empty tracked tree and branch `main`; there is no application architecture to preserve.
- The user explicitly clarified the host is **Windows 11 on ARM**, not macOS. Its exact build, model, GPU/driver, management policy and encoder availability have not been inspected from this workspace.
- The local Mac reports **macOS 27.2.1, build 26B131, arm64**. Amit calls this Golden Gate; use the actual OS version in compatibility records instead of inferring compatibility from a codename.
- `rustc`/`cargo` 1.96.0 are available on the inspected Mac. Native Windows ARM64 execution has not been verified. A Windows cross-compilation is not an execution test.
- RDP and RustDesk have not met the workflow. Sunshine happens to be installed; **retaining it is not a requirement**. No performance or integration behavior below has been tested on the work PC yet.

### Product decisions

1. **This is remote desktop, not Universal Control or a software KVM.** The Mac owns the physical monitor, keyboard and mouse. The Windows desktop appears inside an ordinary Mac window; no second physical computer screen is required while connected.
2. **Lean means bounded runtime cost, not a short development project.** Reuse OS capture/codecs/UI, keep the host idle when disconnected, avoid global Mac input hooks, and measure real CPU, memory, bandwidth and latency. Rust alone does not establish efficiency.
3. **Implement one client, one host and one active user session.** Bind to a chosen LAN interface; configure the host address explicitly. No discovery, account system, relay, Internet listener, unattended login, auto-updater or multi-user machinery.
4. **Files are copies, never moves.** Cover ordinary local files and directories in Finder and Explorer. Do not promise Outlook attachments, browser-internal objects, every application’s private drag formats, arbitrary rich clipboard formats or cross-machine cut/delete semantics.
5. **No bypasses on the managed device.** Screen capture, work-data export, opening an inbound UDP port and closed-lid power behavior must be permitted. No policy relaxation, UAC bypass, driver installation or security-tool exclusions. A denied capability is a blocker, not an invitation to evade it.

### Explicit assumptions to confirm during implementation

| Assumption | Verification | Failure behavior |
|---|---|---|
| The user may run a native ARM64 user application and share work data with this Mac | User/employer approval; host probe runs without elevation | Stop before capture or transfer |
| One existing Windows display remains capturable with the lid closed | Gate A, before building the full application | Explain need for an allowed existing external display/EDID device, or stop |
| A Windows ARM hardware H.264 MFT really works on this driver | Gate A submits real frames and obtains decodable output | Stop; no silent software encoding |
| A native Mac app may activate its own window on hover | Gate B on macOS 27.2.1 | Keep click-to-focus visibly available; do not claim hover focus works |
| Actual Finder↔Explorer drag handoff works without injecting code into other processes | Gate C in both directions | Stop that feature and report it; file-inbox upload is not an equivalent substitute |

## 2. Scope and acceptance criteria

### Required desktop behavior

- A normal launch opens the saved connection and places the remote window in the **right half of the selected screen’s `visibleFrame`**. Left half is an option. Use logical AppKit coordinates for placement, backing pixels for video; do not hardcode the ultrawide resolution.
- Default borderless mode; a menu command toggles normal window borders without changing the content rectangle. Menu bar commands remain available in borderless mode. No fullscreen takeover, always-on-top behavior or click-through window.
- With hover-focus enabled, entering the video content activates Union and typing targets Windows. Leaving releases remote-held input and restores the previously active local application only if Union still owns focus and no native drag is active. Click-to-focus remains an explicit option.
- Absolute pointer coordinates map to the captured monitor, accounting for letterboxing, DPI, backing scale and display-generation changes. Pointer movement remains local; stream the host cursor shape as metadata and disable cursor painting in the captured video to avoid a doubled cursor.
- Windows stays awake on AC with the lid closed **only using user-approved existing power/display configuration**. The app does not create a virtual monitor or keep an otherwise sleeping machine remotely reachable.

### Required integration behavior

- Bidirectional UTF-8 text clipboard with origin suppression, native change-generation tracking, a 32 KiB limit, no stale overwrite on connect, no history and no clipboard activity while disconnected/paused.
- Bidirectional ordinary-file/directory copy-paste: complete bytes arrive before publishing real file URLs/`CF_HDROP`; a pending transfer is visibly pending. Do not paste a pathname as text or synthesize typing and call that file clipboard support.
- Native drag-copy from Finder into an Explorer folder shown inside Union, and from Explorer out of Union into a Finder folder. This is separate from dropping files on a Union “upload” panel. Cancellation never removes the originals.
- Visible progress/cancellation, explicit collision handling, bounded file streaming, and SHA-256 verification before successful completion. Never overwrite an existing destination silently.
- Work→personal and personal→work file sharing are separately opt-in per pairing. Defaults: video/input permitted only after pairing; clipboard/files disabled until enabled. A connection is not blanket permission to read arbitrary paths.

### Measurable runtime gates — targets, not observed results

| Measurement | Acceptance target | Measurement method |
|---|---|---|
| Baseline video | 1920×1080 SDR, up to 60 fps, hardware encode and decode | Native probes and real stream statistics |
| Desktop response | p95 input-to-visible-result ≤75 ms on a healthy local network | Same-camera high-frame-rate recording, minimum 100 interactions; use a script to calculate percentile |
| Video pipeline | No monotonically growing frame-age/queue-depth trend during 10 minutes of movement/scrolling | Monotonic per-stage timings and bounded queue counters |
| Disconnected host | No capture/encode activity; average CPU <1% over 60 seconds; private bytes target ≤50 MiB | Windows process counters; document exceptions rather than hide them |
| Active footprint | Host and Mac each target ≤200 MiB process-private/resident memory at the baseline mode | Native process counters; report GPU/IOSurface allocation separately |
| Interaction during file copy | No stuck keys and ≤10 ms increase in p95 interaction latency | Repeat the same interaction test during a bulk copy |
| Failure recovery | Release all injected keys/buttons within 1 second after the last valid control heartbeat | Host monotonic watchdog and native input-state test |

H.264 4:2:0 is the first codec path, not proof of native text fidelity. Include colored code text and small fonts in the visual gate. If it is not acceptable, stop for a codec/fidelity decision; do not ship blurred text behind a smooth-framerate metric. A 4:4:4 mode or a different desktop codec is a later measured decision, not an assumed capability of this ARM encoder.

### Receive-only audio

Provide an optional Windows-playback-audio toggle, implemented only after the video gates. Use WASAPI loopback → bounded PCM blocks → Core Audio playback; do not add a large codec bundle for a LAN-only feature. No Mac→Windows microphone/webcam forwarding; peripherals already attached to Windows stay there. Audio must allocate nothing and capture nothing while disabled. File/clipboard/video acceptance must not be relabeled as proof that Teams audio works.

## 3. Architecture and invariants

### Process boundaries

```text
Mac: Union.app — Rust, native AppKit
  AppKit main thread: window, input events, pasteboard, Finder drag sessions
  network reactor: QUIC connection, framing, input/control, clipboard, transfers
  decode worker: VideoToolbox → CVPixelBuffer → AVSampleBufferDisplayLayer
  optional audio worker: bounded PCM → Core Audio
               │ one paired TLS 1.3 QUIC connection, direct LAN
Windows: union-host.exe — native ARM64 Rust, ordinary logged-in user
  UI/STA thread: tray, clipboard notifications, OLE drag/drop
  capture worker: Windows Graphics Capture → owned D3D11 texture
  encode worker: D3D11 NV12 conversion → hardware H.264 MFT
  control worker: input/session validation, SendInput, heartbeat watchdog
  network/bulk workers: framed protocol and authorized file handles
```

Do not pass apartment-bound COM pointers across threads without proper marshaling. Do not move AppKit UI objects off the main thread. Capture-frame textures cannot outlive their frame-pool lease unless copied into owned resources; the official capture documentation explicitly warns against retaining those surfaces after returning a frame.

### Native capture / codec decisions

- Capture the one user-selected existing monitor using Windows Graphics Capture. Use `Direct3D11CaptureFramePool::CreateFreeThreaded`, a small frame pool and promptly close each captured frame after copying into an owned GPU texture. Keep only the newest **unsubmitted capture**; do not block a capture callback on encoding or networking.
- Enumerate H.264 hardware transforms with `MFTEnumEx` and `MFT_ENUM_FLAG_HARDWARE`; record the chosen transform’s friendly name, CLSID and hardware attributes. Do not instantiate the inbox software H.264 encoder and label it hardware because it implements the same interface.
- Use D3D11 video processing for BGRA→NV12, `IMFDXGIDeviceManager`/`MFCreateDXGISurfaceBuffer` when the selected MFT supports that path, and the asynchronous MFT input/output event model. If the driver requires system-memory input, record the copy and measure it; hardware encoding and zero-copy input are different claims.
- Configure baseline 1080p/60 SDR, a low-delay profile, zero reordered frames, short GOP and a forced IDR at session start/resume. Probe `ICodecAPI` support before setting optional properties. Unsupported low-latency options must be recorded and latency still measured.
- Mac: create the VideoToolbox session with **RequireHardwareAcceleratedVideoDecoder**, build format descriptions from validated SPS/PPS, submit AVCC length-prefixed samples in decode order, and present decoded buffers without a CPU RGBA conversion. Use `AVSampleBufferDisplayLayer`/its supported renderer API after verifying availability against the deployment SDK; do not add a custom Metal renderer before profiling proves it is needed.

### Transport decision

Use Quinn 0.11/rustls 0.23 initially, with TLS 1.3 mutual authentication, ALPN `union/1`, 0-RTT disabled, one pinned peer per endpoint, and an application heartbeat every 250 ms. Start with **reliable ordered H.264 video**: this avoids designing a homegrown RTP/FEC stack and preserves decoder references. Reliable delivery can increase latency under loss; that is an explicit Gate A/D risk, not a claim that QUIC eliminates head-of-line delay within a video stream.

| Stream | Direction | Contents | Priority / bound |
|---|---|---|---|
| Control | Bidirectional, one | Hello, capabilities, input ownership, input, heartbeat, clipboard offers, acknowledgments, transfer/drag metadata | Highest; bounded messages; never waits on files |
| Video | Host→Mac, one per video generation | Validated codec config and ordered access units | High; at most two submitted frames outstanding |
| Audio, if enabled | Host→Mac | Negotiated PCM blocks with sample counters | High; bounded playback latency, discard old decoded audio on resync |
| File | One stream per currently transferring file, one active bulk sender per direction | Ticket-bound chunked file bytes | Lowest; bounded and rate-limited |

Set per-stream and connection flow-control windows explicitly. Give control and media higher Quinn send priorities than bulk; priorities alone do not reserve bandwidth or remove shared congestion. Begin bulk transfer at a conservative cap, expose a lower cap, and reduce/pause bulk if the interaction gate fails. Do not queue an entire file or directory in RAM.

Never discard an encoded inter-frame reference and then feed dependent frames to the decoder. On congestion: stop submitting new captures, finish bounded in-flight frames, and if frame age exceeds 250 ms, end that video generation, reset its stream/decoder, increment the generation and start with new SPS/PPS + IDR. Control remains alive. Bound codec output at 4 MiB per access unit; invalid/oversized frames abort that video generation.

### Pairing and session authority

1. Each endpoint creates its own certificate/key; private keys remain in macOS Keychain or Windows Credential Manager. Public certificate files are not private keys and may be exported for pairing.
2. Pairing is an explicit two-way public-certificate exchange using `.union-peer` files through a user-approved local channel, with the SHA-256 fingerprint displayed on both devices for comparison. No unauthenticated first-connection trust, shared six-digit password, accept-any certificate verifier or embedded credential.
3. Configure rustls with exactly the imported trust anchor and required client certificates. Validate TLS signatures, intended name, validity and the exact enrolled leaf certificate fingerprint. Test this configuration against the selected rcgen/rustls versions before using it. Certificate expiry or change requires deliberate re-pairing, not a silent trust reset.
4. After TLS, exchange protocol version, instance ID and capabilities. The host generates a fresh unpredictable session ID. Every mutating message carries it plus the current display/input generation. Only one authenticated client owns input; a second connection is refused, not allowed to race the first.
5. Pairing can be revoked in either app. Pause/disconnect/revoke invalidates clipboard tickets, file offers and drag operations; stops capture; releases injected input; and closes active transfer handles. Do not delete already delivered user files or clear an unrelated local clipboard.

### Input and focus safety

- Mac captures input **only in its own view**. No `CGEventTap`, global keylogger, Mac Accessibility permission or Mac Screen Recording permission is needed for this client design. If implementation introduces one, stop and justify the scope change.
- Input state machine: `Disconnected → Viewing → AcquiringInput → Controlling → Viewing`. Host acknowledgment is required before entering `Controlling`. Focus loss immediately stops new sends, issues `ReleaseAll` for the current lease and clears the local pressed ledger. A stale acquire acknowledgment cannot restore control after the pointer has left.
- Each input lease is tied to session ID + monotonically increasing lease ID. Late events from an old lease are discarded. Heartbeats renew the lease; the host releases injected state at 1 second without a valid renewal even if file or video streams are busy.
- Use absolute Windows virtual-desktop coordinates for the selected monitor and `SendInput`. Preserve monitor origin, including negative origins. Declare per-monitor-v2 DPI awareness. Track and release only this app’s injected keys/buttons; do not “release every key on the system.”
- Ordinary text composition uses AppKit text input → Unicode input on Windows. Physical keys/shortcuts use a tested Mac-keycode→Windows-scancode map including left/right modifiers and extended keys. Default editing shortcuts map Cmd+C/X/V/A/Z to their Windows Ctrl equivalents; provide an explicit “send Windows shortcuts” option and document local reserved shortcuts. Clipboard paste waits for its clipboard acknowledgment before sending Ctrl+V.
- Reserve **Control+Option+Escape** locally to pause/release. Never consume it into Windows. Local physical activity on Windows, lock, suspend, desktop switch or capture-item closure revokes the remote input lease and pauses transfer. The ordinary stream must not carry input across a desktop switch. [Personal approval of genuine Windows prompts](../../docs/roadmap.md#top-priority--genuine-windows-consent-with-the-surface-closed) is a separate requirement, not permission for unattended login, automatic approval or credential forwarding.

### Clipboard and file safety

- At connection, baseline native clipboard counters without publishing existing clipboard contents. Enable text/file directions only after explicit user consent.
- On focus entry, send locally changed clipboard data before a paste; if no local change occurred, request the current remote offer rather than overwriting it with stale Mac data. While controlling, remote changes can update Mac’s clipboard only if its native change counter has not advanced independently since the request snapshot.
- On native writes, record the resulting AppKit `changeCount`/Windows clipboard sequence number so that observation of our own write is consumed once and not echoed. Content hashes alone are insufficient: copying identical content again is a real user action.
- Clipboard file offers contain opaque IDs, safe relative path components, types and sizes—not remotely readable absolute paths. Send an `OfferBegin` with declared bounded totals, followed by `OfferEntries` pages whose complete encoded control payload is at most 48 KiB, then `OfferEnd` with the manifest digest. Do not authorize or open destination files until the complete manifest passes limits, hierarchy and digest validation. Reject duplicate IDs, missing parents, incomplete pages and conflicting totals. The sender opens authorized source handles from the actual local clipboard/drag object; the receiver can request only IDs in that offer. Bind tickets to session, offer generation, direction and expiry.
- Accept only regular files/directories. Reject symlinks, junctions/reparse points, device paths, alternate data streams and special files. Validate every path component on both OSes; use exclusive creation under a user-approved per-session staging directory and handle-based/no-follow validation to prevent traversal, races and case/normalization collisions.
- Initial limits: 1,024 entries, recursion depth 32, 1 GiB per offer, 64 KiB transfer chunks and two in-memory chunks per file worker. Reject before transfer with a visible limit error; never silently truncate. Limits are product controls, not configurable unbounded allocation knobs.
- File completion: exact byte count → SHA-256 match → durable close → publish actual local file clipboard objects. Never publish `.part` paths. Existing destination conflicts are rejected or explicitly renamed by the user; no `MoveFileEx(REPLACE_EXISTING)` or implicit overwrite.
- Received content lives in an app-owned received-items directory after success. Do not delete it while it is still referenced by a clipboard, drag promise, active stream or destination operation. Clean only incomplete app-owned staging after cancellation; delivered items require explicit “Clear received items” confirmation.

### Native drag-and-drop is a separate engineering problem

`SendInput` does not transport an OLE `IDataObject`, and copying an absolute path between machines does not transfer a file. Build these adapters only after their native feasibility gate passes:

| Direction | Native bridge | Required result |
|---|---|---|
| Finder→Explorer | AppKit `NSDraggingDestination` obtains file URLs; host STA owns `IDataObject`/`IDropSource` and `DoDragDrop`; remote pointer follows drag updates | Explorer’s actual destination folder receives copies |
| Explorer→Finder | A temporary, visible, nonactivating Windows `IDropTarget` “handoff portal” receives the original Explorer data object; Mac starts an AppKit native drag using `NSFilePromiseProvider` | Finder’s selected destination receives promised files |

For Finder→Explorer, the first supported implementation may stage files before beginning the host OLE drag. Keep the drag visibly pending until the files are ready; allow dropping only after readiness, or reject with an actionable retry indication. Do not silently delay a drop and later paste into whichever window happens to have focus. For Explorer→Finder, retain the original Mac mouse-down/drag event, route the still-held Windows drag to the handoff portal, commit it there as **copy**, and begin the Mac file-promise drag during the local drag gesture. Return a failure, not a success cursor, if AppKit/OLE will not permit that transition.

This mechanism is a **design hypothesis**, not verified OS behavior. Gate C must demonstrate it on the target systems without global process injection, always-on-top transparent interception or changing protected desktop behavior. If either transition fails, stop and ask whether a visible explicit transfer affordance is acceptable; do not relabel an inbox drop zone as seamless drag-and-drop.

## 4. File layout

```text
Cargo.toml
Cargo.lock
rust-toolchain.toml
.gitignore
AGENTS.md
README.md
crates/union-core/Cargo.toml
crates/union-core/src/lib.rs
crates/union-core/src/geometry.rs
crates/union-core/src/lease.rs
crates/union-core/src/wire.rs
crates/union-core/src/clipboard.rs
crates/union-core/src/paths.rs
crates/union-core/src/transfer.rs
crates/union-core/src/video.rs
crates/union-core/src/drag.rs
crates/union-core/tests/geometry.rs
crates/union-core/tests/lease.rs
crates/union-core/tests/wire.rs
crates/union-core/tests/clipboard.rs
crates/union-core/tests/paths.rs
crates/union-core/tests/transfer.rs
crates/union-core/tests/video.rs
crates/union-core/tests/drag.rs
crates/union-net/Cargo.toml
crates/union-net/src/lib.rs
crates/union-net/src/identity.rs
crates/union-net/src/tls.rs
crates/union-net/src/session.rs
crates/union-net/src/streams.rs
crates/union-net/tests/pairing.rs
crates/union-net/tests/session.rs
crates/union-net/tests/backpressure.rs
crates/union-host-windows/Cargo.toml
crates/union-host-windows/src/main.rs
crates/union-host-windows/src/app.rs
crates/union-host-windows/src/probe.rs
crates/union-host-windows/src/capture.rs
crates/union-host-windows/src/encoder.rs
crates/union-host-windows/src/input.rs
crates/union-host-windows/src/clipboard.rs
crates/union-host-windows/src/files.rs
crates/union-host-windows/src/drag.rs
crates/union-host-windows/src/audio.rs
crates/union-host-windows/src/lifecycle.rs
crates/union-host-windows/tests/native.rs
crates/union-client-macos/Cargo.toml
crates/union-client-macos/src/main.rs
crates/union-client-macos/src/app.rs
crates/union-client-macos/src/window.rs
crates/union-client-macos/src/decoder.rs
crates/union-client-macos/src/input.rs
crates/union-client-macos/src/clipboard.rs
crates/union-client-macos/src/files.rs
crates/union-client-macos/src/drag.rs
crates/union-client-macos/src/audio.rs
crates/union-client-macos/tests/native.rs
packaging/macos/Info.plist
packaging/windows/union-host.manifest
scripts/verify_latency.py
scripts/verify_pe_arm64.py
scripts/package-macos.sh
scripts/package-windows.ps1
docs/architecture.md
docs/protocol-v1.md
docs/privacy.md
docs/validation/gate-a.md
docs/validation/gate-b.md
docs/validation/gate-c.md
docs/validation/release.md
```

`union-core` contains pure decisions, no OS/UI/network I/O. `union-net` owns transport/identity only. Do not add a plugin system, service framework, frontend server, database, task runner, embedded terminal, remote shell or abstraction for imaginary future platforms.

## 5. Execution discipline and TDD

**No code in this plan has been executed.** Code blocks are proposed source or future commands; expected output is an acceptance condition, never a claimed result.

Each feature packet below contains five bounded work units. Treat each unit as a 2–5 minute task: **write a focused test → run and observe the intended failure → implement one behavior → rerun → commit**. A whole native encoder or OLE bridge is not a five-minute task; the native packets explicitly enumerate the individual behaviors to implement one cycle at a time. If an implementation unit grows beyond five minutes, split at the next method/state transition before continuing. Do not skip the red run just because a compile error seems obvious.

For every packet:

1. Add only its named failing test. For a new module, an unresolved import is the acceptable initial red; after API creation the red must be the behavior assertion. For native integration tests, the initial red must be “not implemented/unsupported” from the real capability, not a mock pretending a GPU or desktop exists.
2. Run the exact focused command. Record the failure cause in the task’s working notes; unexpected compiler/dependency errors are blockers, not proof that the intended test is red.
3. Implement only the named behavior in the listed files. Copy-pasteable core examples are provided in §7. Do not leave `todo!`, `unimplemented!`, ignored failing tests, skipped hardware checks or a software fallback that passes the gate.
4. Rerun the focused command, then its package tests. Expected: exit 0 and the named assertions pass. Do not invent exact total-test counts as the suite grows.
5. Stage only named files and make the provided commit. No blanket `git add .`; no unrelated files, credentials, personal screen captures, application logs or work-document fixtures in Git.

For protected/native tests, failure due to policy/permissions is a **stop**, not a reason to run as Administrator or skip the test. Record target build, architecture and the actual HRESULT/OSStatus without clipboard content or file paths.

## 6. Step-by-step feature packets

### Phase A — repository, portable contracts and native feasibility

#### A1. Create the minimal portable package

**Files:** `Cargo.toml`, `crates/union-core/Cargo.toml`, `crates/union-core/src/lib.rs`, `.gitignore`, `rust-toolchain.toml`.

Use the exact bootstrap source in §7.1. Start with the test-only `lib.rs` shown there; run `cargo test -p union-core bootstrap_marker_is_present` and expect unresolved `PROTOCOL_VERSION`. Add the constant and rerun: the test passes.

Commit:

```sh
git add Cargo.toml Cargo.lock rust-toolchain.toml .gitignore crates/union-core/Cargo.toml crates/union-core/src/lib.rs
git commit -m "chore: bootstrap lean Rust workspace"
```

Do not add all native dependencies to `union-core`. Add native packages only when their next packet begins; register each in the root workspace at that time.

#### A2. Map points into the video, not the letterbox

**Files:** `crates/union-core/src/geometry.rs`, `crates/union-core/tests/geometry.rs`, `crates/union-core/src/lib.rs`.

Use the complete implementation/tests in §7.2. Add `pub mod geometry;` only after the first red run. Cover fit/letterbox math, negative monitor origins, zero sizes, nonfinite positions and both edges. AppKit supplies top-left-oriented view coordinates to this pure function; native coordinate flipping belongs in the Mac adapter, not here.

```sh
cargo test -p union-core --test geometry
```

Expected red: missing geometry API; green: all geometry tests pass. Add a portrait-host case and a 2× backing-scale case as separate TDD cycles before native input integration.

```sh
git add crates/union-core/src/lib.rs crates/union-core/src/geometry.rs crates/union-core/tests/geometry.rs
git commit -m "feat: define precise letterboxed pointer mapping"
```

#### A3. Make input leases expire and release deterministically

**Files:** `crates/union-core/src/lease.rs`, `crates/union-core/tests/lease.rs`, `crates/union-core/src/lib.rs`.

Use §7.3. Add a separate case for every transition: stale lease ignored, repeat key-down idempotent, button/key release, exact deadline, manual release and new-session reset. Milliseconds are injected monotonic values in tests, not wall-clock time.

```sh
cargo test -p union-core --test lease
```

Expected red: missing lease API; green: expiration at the defined deadline drains exactly the recorded injected state and returns it once.

```sh
git add crates/union-core/src/lib.rs crates/union-core/src/lease.rs crates/union-core/tests/lease.rs
git commit -m "feat: make remote input lease bounded and fail safe"
```

#### A4. Fix bounded protocol framing before adding a socket

**Files:** `crates/union-core/src/wire.rs`, `crates/union-core/tests/wire.rs`, `crates/union-core/src/lib.rs`, `docs/protocol-v1.md`.

Use §7.4. Framing is a 24-byte big-endian header: version `u16`, message kind `u16`, session generation `u64`, sequence `u64`, payload byte length `u32`. Validate kind-specific limits **before allocation**. Control payloads use postcard with a closed enum; document discriminants and maintain golden encoded fixtures for protocol v1. Reject unknown versions/kinds and trailing bytes.

TDD subcycles: header roundtrip, too-short header, unknown version, oversized control, oversized video, malformed postcard, extra payload bytes. Add bounded-manifest-page roundtrip, incomplete manifest, duplicate file ID and aggregate-limit tests before C4. Zero-length payload is legal only for explicitly bodyless kinds. Sequence exhaustion closes the affected session/generation rather than wrapping; replayed or out-of-order control sequences are rejected before side effects.

```sh
cargo test -p union-core --test wire
```

Expected green: all boundary cases pass; no allocation proportional to an unchecked advertised length.

```sh
git add crates/union-core/src/lib.rs crates/union-core/src/wire.rs crates/union-core/tests/wire.rs docs/protocol-v1.md
git commit -m "feat: bound and version every protocol record"
```

#### A5. Add a native Windows ARM64 capability executable, without networking

**Files:** `crates/union-host-windows/Cargo.toml`, `crates/union-host-windows/src/main.rs`, `crates/union-host-windows/src/probe.rs`, `crates/union-host-windows/tests/native.rs`, `Cargo.toml`, `scripts/verify_pe_arm64.py`.

Add a Windows-only executable with CLI `--probe --seconds 10 --json`. Use the `windows` 0.61 dependency line, enabling only the APIs used in the next subcycle. Selected SDK bindings must compile on `aarch64-pc-windows-msvc`; if a named binding differs, inspect that crate’s generated definition before editing. Do not substitute an x64 executable.

Implement as separate TDD cycles:

| Native test name | One implementation behavior | Expected green |
|---|---|---|
| `native_architecture_is_arm64` | Report `std::env::consts::ARCH` and verify PE Machine | `aarch64`, PE `0xAA64` |
| `hardware_encoder_is_enumerated` | COM MTA init, `MFStartup`, hardware H.264 enumeration, correct frees | At least one real hardware MFT or explicit unsupported failure |
| `capture_yields_owned_texture` | Explicit user-selected display; one WGC frame copied before lease release | Positive dimensions and an owned GPU texture |
| `encoder_produces_access_unit` | Set H.264 output/NV12 input, handle async events, submit a real frame | Nonempty valid H.264 output, hardware identity recorded |
| `probe_shutdown_releases_resources` | Stop handlers/session, drain/flush MFT, `MFShutdown` and COM teardown | Exit 0 without a hanging capture thread |

Native red/green command, executed on Windows ARM64, one named test at a time:

```powershell
cargo test -p union-host-windows --target aarch64-pc-windows-msvc --test native hardware_encoder_is_enumerated -- --exact --nocapture
```

Replace the test filter with each exact name from the table; do not remove `--exact`. Commit after each green native behavior using the same scoped file set and a behavior-specific message.

Read-only inventory to capture before testing:

```powershell
Get-CimInstance Win32_OperatingSystem | Select-Object Caption,Version,BuildNumber; Get-CimInstance Win32_Processor | Select-Object Name,Architecture; Get-CimInstance Win32_VideoController | Select-Object Name,DriverVersion; Get-PnpDevice -PresentOnly -Class Display,Monitor | Format-List Status,Class,FriendlyName,InstanceId; powercfg /query SCHEME_CURRENT SUB_BUTTONS LIDACTION
```

Expected: Windows 11/ARM64 inventory and current lid-action policy, or a specific permissions error. This command does not change policy.

#### A6. Prove Mac hardware decode and native display independently

**Approved prototype exception:** Keep the existing SDK-compiled Objective-C
bridge for hardware decode and video presentation in the first connected
prototype. It already hardware-decoded and presented the hash-matched Surface
fixture and passed the ownership and exception-cleanup checks. Replacing it
before integration would change the native boundary without testing a new
product capability. Keep session, input and clipboard logic out of this bridge.
Revisit the `objc2` migration before release or before expanding the bridge
beyond video decode and presentation. The exception changes the bindings choice
only; hardware-required decode, main-thread UI, callback quiescence and native
revalidation after FFI changes still apply. See [Gate A](../../docs/validation/gate-a.md)
and the [actual Mac commands](../../docs/validation/phase-a-macos.md#surface-text-card-hardware-decode).

Original implementation outline (retained for a future bindings migration):

**Files:** `crates/union-client-macos/Cargo.toml`, `crates/union-client-macos/src/main.rs`, `crates/union-client-macos/src/decoder.rs`, `crates/union-client-macos/src/window.rs`, `crates/union-client-macos/tests/native.rs`, `Cargo.toml`.

On migration, use `objc2` 0.6/framework bindings 0.3 for AppKit/Foundation/CoreMedia/CoreVideo/VideoToolbox/AVFoundation as needed; use the checked SDK declarations rather than hand-declaring guessed selectors. Do not add `wgpu`, FFmpeg, GStreamer or an offscreen browser.

Native TDD cycles: `validates_parameter_sets`, `requires_hardware_decoder`, `decodes_owned_host_fixture`, `presents_without_cpu_rgba_copy`, `decoder_shutdown_is_quiescent`. The fixture must be generated by A5 from a synthetic non-work desktop, with codec metadata and a source hash. Never commit a work screenshot.

```sh
cargo test -p union-client-macos --test native requires_hardware_decoder -- --exact --nocapture
cargo run -p union-client-macos -- --probe-decode target/probes/host.h264 --metadata target/probes/host.json --seconds 10 --json
```

Expected: the test fails before decoder implementation; afterwards the probe exits 0 only if it creates the required hardware decoder, decodes the host’s real fixture, renders frames and shuts down. Its JSON must distinguish decoder creation, actual frame count and presentation; a successful session creation alone is not green.

```sh
git add Cargo.toml Cargo.lock crates/union-client-macos/Cargo.toml crates/union-client-macos/src/main.rs crates/union-client-macos/src/decoder.rs crates/union-client-macos/src/window.rs crates/union-client-macos/tests/native.rs
git commit -m "feat: prove native Mac hardware decode and presentation"
```

#### A7. Gate A — hardware, text fidelity and closed-lid capture

**File:** `docs/validation/gate-a.md`.

First prove open-lid capture/encode/decode at the baseline mode. Then have Amit close the lid while connected to AC under the current approved power settings and rerun the Windows capture probe. Record actual display topology and frame production before and after closing; an installed display adapter is not proof of an active display.

```powershell
cargo run -p union-host-windows --release --target aarch64-pc-windows-msvc -- --probe --seconds 10 --json
```

Expected: real frames + hardware-encoded access units both open and closed. If the screen vanishes or capture stops, stop here; discuss an allowed external display/EDID device before any purchase or change. No automatic VDD install, `powercfg` write, disabling sleep policy, re-enabling public access or reuse of a stale Sunshine log as proof.

Record the actual MFT identity, codec/profile/color format, copy path, encode timings, decoder identity, small-font visual result, closed-lid outcome and failures. **Do not proceed to full product integration if this gate fails.**

```sh
git add docs/validation/gate-a.md
git commit -m "docs: record real ARM hardware and closed-lid feasibility"
```

### Phase B — paired session and minimal usable remote desktop

#### B1. Establish real mutual TLS and explicit pairing

**Files:** `crates/union-net/Cargo.toml`, `crates/union-net/src/lib.rs`, `crates/union-net/src/identity.rs`, `crates/union-net/src/tls.rs`, `crates/union-net/tests/pairing.rs`, `Cargo.toml`, `Cargo.lock`.

Use Quinn 0.11, rustls 0.23 with one crypto provider enabled, rcgen for self-signed endpoint certificates and `keyring = "=3.6.3"` with explicit `apple-native`/`windows-native` features on their target packages. The keyring 4.x API differs; do not accidentally upgrade against 3.x code or fall back to the mock credential store.

One TDD cycle per test: `paired_peers_connect`, `unpaired_client_is_rejected`, `wrong_host_is_rejected`, `certificate_change_is_rejected`, `expired_certificate_is_rejected`, `zero_rtt_is_disabled`. Use real loopback QUIC sockets, not a stub verifier. Generate disposable identities in memory; no production credential-store writes during unit tests.

```sh
cargo test -p union-net --test pairing
```

Expected: paired connection succeeds; every negative case fails the handshake/identity check before receiving a control payload. Rustls `dangerous` accept-all examples from tutorials are prohibited.

```sh
git add Cargo.toml Cargo.lock crates/union-net/Cargo.toml crates/union-net/src/lib.rs crates/union-net/src/identity.rs crates/union-net/src/tls.rs crates/union-net/tests/pairing.rs
git commit -m "feat: pair exactly two mutually authenticated peers"
```

#### B2. Define session ownership and independent streams

**Verified:** [B2 loopback session transport](../../docs/validation/phase-b2-session.md) passed in `7fc56d9`. This verifies synthetic loopback traffic and teardown, not native media or Surface execution. B3 has not started.

**Files:** `crates/union-net/src/session.rs`, `crates/union-net/src/streams.rs`, `crates/union-net/tests/session.rs`, `crates/union-net/tests/backpressure.rs`, `docs/protocol-v1.md`.

Add a closed postcard `Control` enum for Hello/capabilities, acquire/ack/release, lease heartbeat, input, clipboard offers/acks, transfer authorization, drag state and pause. Never deserialize into an unrestricted map. Every offer/reference is bounded and session-scoped. The host is the authority for lease/session IDs; display generations change on geometry or encoder reconfiguration.

TDD cycles: wrong protocol rejected, second client rejected, stale generation ignored, delayed acquire ack ignored after leave, control heartbeat remains serviceable while a bulk stream is flow-controlled, disconnect cancels all workers. No task owns an unbounded channel or detached thread.

```sh
cargo test -p union-net --test session
cargo test -p union-net --test backpressure
```

Expected: exact state transitions and timeouts with Tokio’s paused clock; real loopback stream tests demonstrate control progress while file reads are stalled.

```sh
git add crates/union-net/src/session.rs crates/union-net/src/streams.rs crates/union-net/tests/session.rs crates/union-net/tests/backpressure.rs docs/protocol-v1.md
git commit -m "feat: isolate bounded media control and bulk streams"
```

#### B3. Connect the proven native video path

**Files:** `crates/union-core/src/video.rs`, `crates/union-core/tests/video.rs`, `crates/union-host-windows/src/app.rs`, `crates/union-host-windows/src/capture.rs`, `crates/union-host-windows/src/encoder.rs`, `crates/union-client-macos/src/app.rs`, `crates/union-client-macos/src/decoder.rs`.

Video record format: generation `u64`, sequence `u64`, codec-config ID `u64`, capture timestamp in host monotonic units, sample duration, keyframe flag, payload length and AVCC payload. Codec config carries dimensions, color range/matrix and bounded SPS/PPS. Convert Annex B output to AVCC by a checked parser if required; do not assume the MFT’s byte layout from one successful fixture.

One cycle per behavior: `capture_slot_keeps_latest_unsubmitted_frame`, `submitted_reference_frames_are_not_dropped`, `oversize_access_unit_is_rejected`, `late_generation_is_discarded`, `congestion_restarts_with_idr`, `shutdown_waits_for_decode_callbacks`. Keep the native renderer queue at one latest completed decoded image, while still decoding every valid reference frame in order.

```sh
cargo test -p union-core --test video
```

Then use a real paired stream for 60 seconds; expected: hardware identities, positive presented-frame count, bounded queue counters and successful shutdown. Do not compute one-way transport latency by subtracting unsynchronized host and Mac clocks.

```sh
git add crates/union-core/src/video.rs crates/union-core/tests/video.rs crates/union-core/src/lib.rs crates/union-host-windows/src/app.rs crates/union-host-windows/src/capture.rs crates/union-host-windows/src/encoder.rs crates/union-client-macos/src/app.rs crates/union-client-macos/src/decoder.rs
git commit -m "feat: stream bounded hardware-encoded desktop video"
```

#### B4. Build the half-screen native window and focus lease

**Files:** `crates/union-client-macos/src/window.rs`, `crates/union-client-macos/src/app.rs`, `crates/union-client-macos/tests/native.rs`.

Separate cycles: `right_half_uses_visible_frame`, `left_half_uses_visible_frame`, `border_toggle_preserves_content_rect`, `hover_acquires_only_after_ack`, `leave_releases_before_local_restore`. Keep placement helpers pure/testable. Use `NSTrackingArea` active-always behavior for hover, an explicit activation request for Union and the recorded previous application’s public activation API on safe exit. Do not change global focus-follows-mouse settings.

```sh
cargo test -p union-client-macos --test native border_toggle_preserves_content_rect -- --exact --nocapture
cargo run -p union-client-macos -- --connect saved --placement right-half
```

Expected: the manual run opens a window in the selected screen’s visible right half; border toggle changes chrome only; hover typing/exit behavior passes on the real Mac. Window-close disconnects instead of leaving capture running.

```sh
git add crates/union-client-macos/src/window.rs crates/union-client-macos/src/app.rs crates/union-client-macos/tests/native.rs
git commit -m "feat: add native half-screen window and safe hover focus"
```

#### B5. Route ordinary input and release it under every interruption

**Files:** `crates/union-client-macos/src/input.rs`, `crates/union-host-windows/src/input.rs`, `crates/union-host-windows/src/lifecycle.rs`, both native test files.

TDD one native method at a time: Mac coordinate flip; physical key table; Unicode scalar/UTF-16 surrogate pair injection; mouse buttons/wheel; local escape command; modifier release ordering; Windows monitor-origin normalization; `SendInput` inserted-count checking; WTS lock and power notifications; secure-desktop refusal; watchdog running independently of video.

Use `WTSRegisterSessionNotification` and power notifications on the Windows UI thread. Check the interactive desktop before granting a lease and while controlling. `SendInput` cannot inject into higher-integrity apps; surface a blocked-input state rather than retrying elevated. A native Windows test must use a disposable same-integrity test window and verify received events there, not global typing into an arbitrary foreground app.

```powershell
cargo test -p union-host-windows --target aarch64-pc-windows-msvc --test native input_lease_timeout_releases_injected_modifiers -- --exact --nocapture
```

```sh
cargo test -p union-client-macos --test native local_escape_never_reaches_host -- --exact --nocapture
```

Expected: hold Shift in the test window, sever control, and observe a release before the deadline. Repeat for mouse-left, focus loss, lock, capture-item closure and application quit. Unknown keycodes are rejected with a non-content diagnostic, not silently mapped to a different key.

```sh
git add crates/union-client-macos/src/input.rs crates/union-host-windows/src/input.rs crates/union-host-windows/src/lifecycle.rs crates/union-client-macos/tests/native.rs crates/union-host-windows/tests/native.rs
git commit -m "feat: add scoped native input and reliable local recovery"
```

#### B6. Gate B — usable desktop before integration features

**File:** `docs/validation/gate-b.md`.

Run the real app pair with the lid closed for 10 minutes. Test code editing, selection, scrolling, typing, Unicode, Cmd editing shortcuts, remote-only Windows shortcuts, hover enter/leave, border toggle, a Mac display-scale change and reconnect. Record baseline latency with §8’s camera procedure. Display the host cursor’s standard shapes using local native Mac cursors; record unsupported custom shapes rather than capturing a second cursor.

Expected: no incorrect click targets, focus theft after leaving, growing frame delay, stuck input or silent software codec path. Native-speed local cursor motion is not proof of remote application response; report both separately.

```sh
git add docs/validation/gate-b.md
git commit -m "docs: record baseline remote desktop usability gate"
```

### Phase C — clipboard and verified file transfer

#### C1. Add clipboard generations and echo suppression before OS adapters

**Files:** `crates/union-core/src/clipboard.rs`, `crates/union-core/tests/clipboard.rs`, `crates/union-core/src/lib.rs`.

One cycle per case: `connect_does_not_publish_stale_data`, `native_self_write_is_not_echoed`, `same_text_recopied_is_a_new_action`, `pending_remote_write_cannot_overwrite_new_local_copy`, `oversize_or_nul_text_is_rejected`, `disconnect_discards_pending_offers`. Model native counters explicitly. All remote offers/acks carry the current session ID and offer revision. Pending Ctrl+V is cancelled if its focus lease expires before the clipboard write ack.

```sh
cargo test -p union-core --test clipboard
```

Expected: no test uses system clipboard state or wall clocks; all race orderings are deterministic.

```sh
git add crates/union-core/src/lib.rs crates/union-core/src/clipboard.rs crates/union-core/tests/clipboard.rs
git commit -m "feat: define session-scoped clipboard convergence rules"
```

#### C2. Implement the native text clipboard adapters

**Files:** `crates/union-host-windows/src/clipboard.rs`, `crates/union-client-macos/src/clipboard.rs`, both native test files.

Windows: one UI-thread clipboard owner; `AddClipboardFormatListener`, `GetClipboardSequenceNumber`, `CF_UNICODETEXT`, checked UTF-16 conversion, RAII close and correct `HGLOBAL` ownership. Retry a busy clipboard at bounded intervals; never block media. Mac: `NSPasteboard` string read/write and `changeCount`; poll only during an enabled connected session with an idle-friendly timer. Clear only the offered types for a deliberate write, never an unrelated clipboard during teardown.

Native tests preserve and restore test clipboard state where representable and require an explicit disposable-desktop test flag. Do not run these tests against Amit’s live work clipboard automatically.

```powershell
cargo test -p union-host-windows --target aarch64-pc-windows-msvc --test native unicode_clipboard_roundtrip -- --exact --nocapture
```

```sh
cargo test -p union-client-macos --test native unicode_clipboard_roundtrip -- --exact --nocapture
```

Expected: multiline non-ASCII text survives both directions; empty valid text is distinct from absent/unsupported format; injected write is not reflected back.

```sh
git add crates/union-host-windows/src/clipboard.rs crates/union-client-macos/src/clipboard.rs crates/union-host-windows/tests/native.rs crates/union-client-macos/tests/native.rs
git commit -m "feat: bridge actual native Unicode clipboards"
```

#### C3. Validate safe cross-platform file names

**Files:** `crates/union-core/src/paths.rs`, `crates/union-core/tests/paths.rs`, `crates/union-core/src/lib.rs`.

Use §7.5 as the complete lexical boundary. Then add separate tests for component-depth/offer-count limits and native exclusive-create collisions. Lexical validation is not a sandbox: native handle validation in C5 is mandatory.

```sh
cargo test -p union-core --test paths
```

Expected: traversal, separators, ADS, NUL/control characters, reserved device names, trailing dot/space and empty components are rejected on **both** platforms.

```sh
git add crates/union-core/src/lib.rs crates/union-core/src/paths.rs crates/union-core/tests/paths.rs
git commit -m "feat: reject unsafe and nonportable transfer names"
```

#### C4. Stream files with integrity, authorization and cancellation

**Files:** `crates/union-core/src/transfer.rs`, `crates/union-core/tests/transfer.rs`, `crates/union-net/src/streams.rs`, `crates/union-net/tests/backpressure.rs`.

Represent transfer state as `Offered → Authorized → Receiving → Verified → Published`, plus terminal `Cancelled/Failed`. Each file stream begins with an authorized offer ID, file ID, byte length and session/generation; the receiver rejects unknown IDs before creating a file. Use 64 KiB buffers and incremental SHA-256. No resume in v1; a reconnect invalidates the ticket and a new transfer starts from zero.

Test separately: unauthorized ID, byte-count overrun, premature EOF, hash mismatch, cancellation, disk-full error, colliding name, directory entry limit, disconnect and successful publication. Only `Verified` can become `Published`; cancellation must never delete the original source or a previously published file.

```sh
cargo test -p union-core --test transfer
cargo test -p union-net --test backpressure
```

Expected: an in-memory deterministic byte source and a failing writer exercise each error without real user files. Integration tests add real exclusive temporary files and verify their hashes.

```sh
git add crates/union-core/src/lib.rs crates/union-core/src/transfer.rs crates/union-core/tests/transfer.rs crates/union-net/src/streams.rs crates/union-net/tests/backpressure.rs
git commit -m "feat: add authorized bounded verified file transfers"
```

#### C5. Add handle-safe native file adapters and file clipboard publication

**Files:** `crates/union-host-windows/src/files.rs`, `crates/union-client-macos/src/files.rs`, both clipboard adapters and native test files.

Implement one native operation per TDD cycle: source-file handle open, source-directory enumeration, symlink/reparse rejection, exclusive staged destination creation, chunk write, verified close, clipboard-file extraction and final clipboard publication.

Windows source comes from actual `CF_HDROP`/OLE objects, not a peer-supplied path. Use `CreateFileW`/handle attributes to reject reparse points and validate the opened object. Mac source comes from actual `NSPasteboard` file URLs with no-follow handle opens and regular-file/directory checks. Publish Windows `CF_HDROP` only for fully received paths; publish Mac `NSURL` pasteboard items only for fully received paths. Use COPY drop-effect semantics and do not synthesize file clipboard by setting a string.

```powershell
cargo test -p union-host-windows --target aarch64-pc-windows-msvc --test native file_clipboard_publishes_only_verified_paths -- --exact --nocapture
```

```sh
cargo test -p union-client-macos --test native file_clipboard_publishes_only_verified_paths -- --exact --nocapture
```

Expected: Finder→Explorer copy/paste and Explorer→Finder copy/paste preserve bytes and directory structure in disposable folders. Test a zero-byte file, Unicode filename, nested folder, duplicate name, readonly source, cancelled transfer and a source that changes during transfer. If the source changes, fail the offer; do not publish inconsistent content.

```sh
git add crates/union-host-windows/src/files.rs crates/union-client-macos/src/files.rs crates/union-host-windows/src/clipboard.rs crates/union-client-macos/src/clipboard.rs crates/union-host-windows/tests/native.rs crates/union-client-macos/tests/native.rs
git commit -m "feat: copy real files through native desktop clipboards"
```

### Phase D — native drag-and-drop feasibility and integration

**Important sequencing:** Run D1/D2 as early exploratory native tests immediately after A7 if drag-and-drop is a product go/no-go. Do not spend the full clipboard milestone before discovering a required drag direction is impossible under the permitted APIs. Reuse the C3/C4 validation/transfer contracts when replacing the tiny disposable-file prototype with production transfers.

#### D1. Gate C1 — Finder→Explorer must reach the actual folder

**Files:** `crates/union-client-macos/src/drag.rs`, `crates/union-host-windows/src/drag.rs`, both native test files, `docs/validation/gate-c.md`.

Begin with one disposable, fully staged file so network timing does not obscure OLE feasibility. Implement these as separate red/green cycles:

| Native test | Exact behavior |
|---|---|
| `ole_data_object_exposes_copy_only_hdrop` | `IDataObject::QueryGetData/GetData/EnumFormatEtc` expose valid owned `CF_HDROP`; reject unsupported formats/indices with the correct HRESULT |
| `ole_drop_source_cancels_without_commit` | `IDropSource::QueryContinueDrag` reflects authenticated Continue/Drop/Cancel state; no move effect |
| `finder_drag_updates_remote_destination` | Mac dragging-updated events map to the current video generation; host STA runs `DoDragDrop`, with cursor movement delivered on control |
| `finder_drop_commits_to_explorer_folder` | Drop over a disposable Explorer folder copies the file there; do not automate by guessing the window’s title or typing a path into another app |
| `drag_disconnect_never_commits_late` | Disconnect/layout change cancels the source before any delayed drop |

```powershell
cargo test -p union-host-windows --target aarch64-pc-windows-msvc --test native ole_data_object_exposes_copy_only_hdrop -- --exact --nocapture
```

Then use the actual Mac/Windows windows for the last three native tests. Expected: a native copy cursor, correct target folder and a matching output hash. A transfer to Union’s received-items directory alone fails this gate.

#### D2. Gate C2 — Explorer→Finder must become a native Mac drag

**Files:** the same drag adapters/test files and `docs/validation/gate-c.md`.

Separate native cycles: `portal_receives_real_explorer_data_object`, `portal_is_nonactivating_and_copy_only`, `mac_drag_starts_from_original_gesture`, `file_promise_writes_supplied_destination`, `drag_cancel_does_not_delete_source`.

Use an explicit temporary handoff portal only during a pending cross-boundary drag. Register it with `RegisterDragDrop` on the OLE STA; obtain the actual incoming data object through `IDropTarget::DragEnter/Drop`. Never call another application’s `IDropTarget::Drop` directly; OLE owns that protocol. Keep ownership and COM apartment lifetime valid through completion/cancellation.

Mac uses the originating view’s drag event and `NSFilePromiseProvider`. Its delegate returns a **base filename**, writes only to the URL supplied by Finder, and calls the completion handler exactly once on success/failure. Use a worker operation queue for file writing, not AppKit’s main queue. Retain the promise delegate/session until all requests complete.

```sh
cargo test -p union-client-macos --test native file_promise_writes_supplied_destination -- --exact --nocapture
```

Expected native manual gate: start a file drag in Explorer, move out of Union into Finder, release over a disposable folder, and obtain the correct file there without an extra upload/download action. If AppKit refuses the gesture handoff or the host drag cannot be captured without forbidden hooks, **Gate C fails**. Record the failure and ask Amit before altering this requirement.

```sh
git add crates/union-client-macos/src/drag.rs crates/union-host-windows/src/drag.rs crates/union-client-macos/tests/native.rs crates/union-host-windows/tests/native.rs docs/validation/gate-c.md
git commit -m "feat: prove bidirectional native Finder Explorer drag copy"
```

#### D3. Replace prototype paths with authorized transfer tickets

**Files:** `crates/union-core/src/drag.rs`, `crates/union-core/tests/drag.rs`, both native drag adapters, `docs/protocol-v1.md`.

Pure state machine: `Idle → Offering → Preparing → NativeDragging → Committing → Completed`; any nonterminal state can cancel. Bind each drag to session ID, display generation, transfer ticket and direction. There is one native drag at a time. Drop before readiness is rejected, not queued for a later focus target; duplicate commit/cancel messages are idempotent.

One cycle per ordering: leave before ready, pointer-generation change, duplicate drop, drop then disconnect, cancel then delayed ready, failed file promise and successful multi-file copy. Reuse C3/C4; do not implement a second file transfer stack inside an OLE callback.

```sh
cargo test -p union-core --test drag
```

Expected: only one valid completion, no post-cancel write and no generic `ReleaseAll` accidentally committing a native drag.

```sh
git add crates/union-core/src/lib.rs crates/union-core/src/drag.rs crates/union-core/tests/drag.rs crates/union-client-macos/src/drag.rs crates/union-host-windows/src/drag.rs docs/protocol-v1.md
git commit -m "feat: bind desktop drags to verified cancellable transfers"
```

### Phase E — minimal controls, audio, packaging and acceptance

#### E1. Add native connection and consent controls, not a dashboard

**Files:** both `src/app.rs` files, Windows `src/main.rs`, Mac `src/main.rs`, `docs/privacy.md`, `README.md`.

Use a small native Mac connection sheet and menu, plus a native Windows tray menu. Implement/test one command at a time: import/export peer certificate; connect/disconnect; pause; revoke; toggle hover/borders; opt into clipboard/file directions; open received-items folder. Display actual connection/codec/pending-transfer state. No history database, graph dashboard, browser-based admin UI or background web server.

TDD command:

```sh
cargo test -p union-client-macos
cargo test -p union-net
```

Windows:

```powershell
cargo test -p union-host-windows --target aarch64-pc-windows-msvc
```

Expected: state-model tests show controls enable only in legal states. Native manual check confirms normal double-click launch, visible pause, no console window in release builds and quit actually ending capture/network workers. Test pairing/credential-store behavior separately with explicit disposable test identities; read the stored test identity back before reporting persistence.

```sh
git add crates/union-client-macos/src/app.rs crates/union-client-macos/src/main.rs crates/union-host-windows/src/app.rs crates/union-host-windows/src/main.rs docs/privacy.md README.md
git commit -m "feat: expose minimal native session and consent controls"
```

#### E2. Add optional receive-only playback audio

**Files:** `crates/union-host-windows/src/audio.rs`, `crates/union-client-macos/src/audio.rs`, both native test files, `docs/protocol-v1.md`.

Implement separate cycles: disabled-audio allocates/captures nothing; WASAPI loopback honors selected playback endpoint and native mix format; PCM block framing validates sample counts; Core Audio plays negotiated blocks; bounded queue drops stale playback on reconnect; endpoint change recreates only audio; teardown stops all callbacks. Prefer the actual supported mix format; negotiate sample rate/channel layout/sample type explicitly rather than assuming every device is stereo/48 kHz.

No compressed audio dependency in v1. Float32 stereo at 48 kHz is 3,072,000 bits/second before framing; measure network impact rather than pretending PCM is free. If that trade-off fails the LAN budget, decide on a small codec separately.

```powershell
cargo test -p union-host-windows --target aarch64-pc-windows-msvc --test native audio_disabled_has_no_capture_client -- --exact --nocapture
```

```sh
cargo test -p union-client-macos --test native audio_reconnect_discards_stale_samples -- --exact --nocapture
```

Expected: native media playback comes from Mac speakers; disable immediately stops loopback. Acceptance also includes a real approved Teams call with the microphone/webcam remaining on Windows and a check for acoustic echo. If not tested, label Teams audio unverified.

```sh
git add crates/union-host-windows/src/audio.rs crates/union-client-macos/src/audio.rs crates/union-host-windows/tests/native.rs crates/union-client-macos/tests/native.rs docs/protocol-v1.md
git commit -m "feat: add optional bounded native playback audio"
```

#### E3. Package only native artifacts

**Files:** `packaging/macos/Info.plist`, `packaging/windows/union-host.manifest`, `scripts/package-macos.sh`, `scripts/package-windows.ps1`, `scripts/verify_pe_arm64.py`, `README.md`.

Separate cycles: ARM64 PE parser with a synthetic header fixture; App bundle layout; Windows manifest; artifact copy; architecture/dependency checks. Release profile uses thin LTO, one codegen unit, stripped symbols and unwind-safe FFI containment. Do not set `panic = "abort"` as a substitute for callback-safety/cleanup. Do not promise the smallest executable before measuring.

Mac:

```sh
cargo build --release -p union-client-macos --target aarch64-apple-darwin
bash scripts/package-macos.sh
file target/package/Union.app/Contents/MacOS/Union
otool -L target/package/Union.app/Contents/MacOS/Union
```

Expected: native arm64 executable; only intended system/runtime libraries; no developer-machine Homebrew path or streaming-engine dependency. Signing/notarization is a separate credentialed distribution action, performed only when authorized; never disable Gatekeeper or claim ad-hoc signing is notarization.

Windows ARM64, PowerShell:

```powershell
cargo build --release -p union-host-windows --target aarch64-pc-windows-msvc; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; python scripts/verify_pe_arm64.py target/aarch64-pc-windows-msvc/release/union-host.exe
```

Expected: `PE machine: ARM64 (0xAA64)` and exit 0. Do not install a service, autostart entry, firewall exception or certificate silently. Packaging tests use staging output, not `/Applications` or Program Files.

```sh
git add packaging/macos/Info.plist packaging/windows/union-host.manifest scripts/package-macos.sh scripts/package-windows.ps1 scripts/verify_pe_arm64.py README.md
git commit -m "build: package lean native ARM64 desktop applications"
```

#### E4. Run all acceptance gates and report the actual artifact

**Files:** `scripts/verify_latency.py`, `docs/validation/release.md`, `docs/architecture.md`, `AGENTS.md`.

Write percentile-calculation tests first using fixed numeric frame observations; exercise short/empty/malformed inputs and do not synthesize a real latency result. The script accepts a CSV of camera-derived interaction frame indices and camera fps, then reports sample count, p50, p95 and max in milliseconds. Use a documented nearest-rank percentile convention.

Portable checks, on each platform:

```sh
cargo fmt --all -- --check
cargo test -p union-core
cargo test -p union-net
cargo clippy -p union-core -p union-net --all-targets -- -D warnings
```

Mac native checks:

```sh
cargo test -p union-client-macos
cargo clippy -p union-client-macos --all-targets -- -D warnings
```

Windows native checks:

```powershell
cargo test -p union-host-windows --target aarch64-pc-windows-msvc; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; cargo clippy -p union-host-windows --target aarch64-pc-windows-msvc --all-targets -- -D warnings
```

Expected: exit 0 without ignored acceptance tests. Tests requiring a disposable desktop must run explicitly there and have evidence recorded; a unit-only run cannot satisfy their checkbox.

Run the complete matrix in §8. Report executable paths/hashes, exact OS/architecture/driver versions, hardware codec identities, idle/active footprint, real latency, headless outcome and every unverified case. Neither a mock loopback nor a working half-screen video window closes the file/drag requirements.

```sh
git add scripts/verify_latency.py docs/validation/release.md docs/architecture.md AGENTS.md
git commit -m "docs: record verified lean remote desktop acceptance"
```

## 7. Complete portable reference code

These are complete source blocks for the first portable behaviors, not native API stubs. Add the named module export in `src/lib.rs` in each packet. Subsequent packets extend these files through new red/green cycles; do not treat these examples as the whole application.

### 7.1 Bootstrap

`Cargo.toml`:

```toml
[workspace]
members = ["crates/union-core"]
resolver = "3"

[workspace.package]
edition = "2024"
rust-version = "1.96"
version = "0.1.0"
publish = false

[profile.release]
lto = "thin"
codegen-units = 1
strip = "symbols"
```

`rust-toolchain.toml`:

```toml
[toolchain]
channel = "1.96.0"
components = ["rustfmt", "clippy"]
profile = "minimal"
```

`.gitignore`:

```gitignore
/target/
*.union-peer
*.union-key
*.pfx
*.p12
*.pem
.DS_Store
```

Do not ignore the plan directory or `Cargo.lock`. Private keys must not be emitted to ordinary files merely because an ignore pattern exists.

`crates/union-core/Cargo.toml`:

```toml
[package]
name = "union-core"
version.workspace = true
edition.workspace = true
rust-version.workspace = true
publish.workspace = true
```

Initial red `crates/union-core/src/lib.rs`:

```rust
#[cfg(test)]
mod tests {
    #[test]
    fn bootstrap_marker_is_present() {
        assert_eq!(super::PROTOCOL_VERSION, 1);
    }
}
```

Minimal green addition at the top of the same file:

```rust
pub const PROTOCOL_VERSION: u16 = 1;
```

### 7.2 Pointer geometry

`crates/union-core/tests/geometry.rs`:

```rust
use union_core::geometry::{Rect, map_pointer};

#[test]
fn midpoint_maps_to_monitor_midpoint() {
    let view = Rect { x: 0.0, y: 0.0, w: 1000.0, h: 1000.0 };
    assert_eq!(map_pointer(view, (1920, 1080), (-1920, 0), (500.0, 500.0)), Some((-961, 539)));
}

#[test]
fn letterbox_does_not_receive_input() {
    let view = Rect { x: 0.0, y: 0.0, w: 1000.0, h: 1000.0 };
    assert_eq!(map_pointer(view, (1920, 1080), (0, 0), (500.0, 100.0)), None);
}

#[test]
fn content_corners_remain_in_bounds() {
    let view = Rect { x: 10.0, y: 20.0, w: 200.0, h: 100.0 };
    assert_eq!(map_pointer(view, (200, 100), (0, 0), (10.0, 20.0)), Some((0, 0)));
    assert_eq!(map_pointer(view, (200, 100), (0, 0), (210.0, 120.0)), Some((199, 99)));
}

#[test]
fn invalid_geometry_is_rejected() {
    let view = Rect { x: 0.0, y: 0.0, w: 0.0, h: 100.0 };
    assert_eq!(map_pointer(view, (200, 100), (0, 0), (0.0, 0.0)), None);
    let view = Rect { x: 0.0, y: 0.0, w: 100.0, h: 100.0 };
    assert_eq!(map_pointer(view, (0, 100), (0, 0), (1.0, 1.0)), None);
    assert_eq!(map_pointer(view, (200, 100), (0, 0), (f64::NAN, 1.0)), None);
}
```

`crates/union-core/src/geometry.rs`:

```rust
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

pub fn map_pointer(
    view: Rect,
    pixels: (u32, u32),
    origin: (i32, i32),
    point: (f64, f64),
) -> Option<(i32, i32)> {
    if ![view.x, view.y, view.w, view.h, point.0, point.1]
        .into_iter().all(f64::is_finite)
        || view.w <= 0.0 || view.h <= 0.0
        || pixels.0 == 0 || pixels.1 == 0
        || pixels.0 > 32768 || pixels.1 > 32768
    {
        return None;
    }
    let scale = (view.w / f64::from(pixels.0)).min(view.h / f64::from(pixels.1));
    let w = f64::from(pixels.0) * scale;
    let h = f64::from(pixels.1) * scale;
    let left = view.x + (view.w - w) / 2.0;
    let top = view.y + (view.h - h) / 2.0;
    if point.0 < left || point.0 > left + w || point.1 < top || point.1 > top + h {
        return None;
    }
    let px = (((point.0 - left) / w) * f64::from(pixels.0 - 1)).floor() as i32;
    let py = (((point.1 - top) / h) * f64::from(pixels.1 - 1)).floor() as i32;
    Some((origin.0.checked_add(px)?, origin.1.checked_add(py)?))
}
```

The midpoint’s exact expected pixel follows the declared floor/endpoints convention. Preserve that convention across the Mac/Windows adapters rather than independently rounding in each.

### 7.3 Input lease

`crates/union-core/tests/lease.rs`:

```rust
use union_core::lease::{Held, Lease};

#[test]
fn stale_lease_cannot_press_a_key() {
    let mut lease = Lease::new(8, 0);
    assert!(!lease.press(7, Held::Key { scan: 42, extended: false }));
    assert!(lease.release_all().is_empty());
}

#[test]
fn expiry_releases_state_once_at_deadline() {
    let mut lease = Lease::new(8, 100);
    let key = Held::Key { scan: 42, extended: false };
    assert!(lease.press(8, key));
    assert!(lease.press(8, key));
    assert!(lease.expire(1099).is_empty());
    assert_eq!(lease.expire(1100), vec![key]);
    assert!(lease.expire(1101).is_empty());
    assert!(!lease.press(8, key));
}

#[test]
fn heartbeat_extends_only_the_current_live_lease() {
    let mut lease = Lease::new(8, 100);
    assert!(!lease.heartbeat(7, 500));
    assert!(lease.heartbeat(8, 500));
    assert!(lease.press(8, Held::Button(1)));
    assert!(lease.expire(1499).is_empty());
    assert_eq!(lease.expire(1500), vec![Held::Button(1)]);
    assert!(!lease.heartbeat(8, 1501));
}
```

`crates/union-core/src/lease.rs`:

```rust
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Held {
    Key { scan: u16, extended: bool },
    Button(u8),
}

#[derive(Debug)]
pub struct Lease {
    id: u64,
    deadline_ms: u64,
    live: bool,
    held: BTreeSet<Held>,
}

impl Lease {
    pub fn new(id: u64, now_ms: u64) -> Self {
        Self { id, deadline_ms: now_ms.saturating_add(1000), live: true, held: BTreeSet::new() }
    }

    pub fn heartbeat(&mut self, id: u64, now_ms: u64) -> bool {
        if !self.live || id != self.id || now_ms >= self.deadline_ms {
            return false;
        }
        self.deadline_ms = now_ms.saturating_add(1000);
        true
    }

    pub fn press(&mut self, id: u64, input: Held) -> bool {
        if !self.live || id != self.id { return false; }
        self.held.insert(input);
        true
    }

    pub fn release(&mut self, id: u64, input: Held) -> bool {
        self.live && id == self.id && self.held.remove(&input)
    }

    pub fn release_all(&mut self) -> Vec<Held> {
        self.live = false;
        std::mem::take(&mut self.held).into_iter().collect()
    }

    pub fn expire(&mut self, now_ms: u64) -> Vec<Held> {
        if self.live && now_ms >= self.deadline_ms { self.release_all() } else { Vec::new() }
    }
}
```

Before using `press` in a native worker, call `expire(now_ms)` on the same serialized state-machine turn; otherwise an expired-but-not-yet-ticked lease could accept input. Add that ordering test in B5. The native adapter orders the returned releases as buttons/nonmodifier keys first and modifiers last; this portable set deliberately does not pretend Windows scancodes have a generic numeric modifier order.

### 7.4 Wire header

`crates/union-core/tests/wire.rs`:

```rust
use union_core::wire::{Header, Kind, HEADER_LEN};

#[test]
fn header_roundtrips_with_declared_size() {
    let h = Header { kind: Kind::Control, generation: 7, sequence: 9, len: 20 };
    let bytes = h.encode();
    assert_eq!(bytes.len(), HEADER_LEN);
    assert_eq!(Header::decode(&bytes), Ok(h));
}

#[test]
fn advertised_control_length_is_bounded_before_payload_allocation() {
    let h = Header { kind: Kind::Control, generation: 7, sequence: 9, len: 65537 };
    assert!(Header::decode(&h.encode()).is_err());
}

#[test]
fn unknown_version_and_short_header_are_rejected() {
    let h = Header { kind: Kind::Video, generation: 7, sequence: 9, len: 32 };
    let mut bytes = h.encode();
    bytes[1] = 2;
    assert!(Header::decode(&bytes).is_err());
    assert!(Header::decode(&bytes[..23]).is_err());
}
```

`crates/union-core/src/wire.rs`:

```rust
pub const HEADER_LEN: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum Kind { Control = 1, Video = 2, File = 3, Audio = 4 }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderError { Size, Version, Kind, Limit }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    pub generation: u64,
    pub sequence: u64,
    pub len: u32,
}

impl Header {
    pub fn encode(self) -> [u8; HEADER_LEN] {
        let mut b = [0; HEADER_LEN];
        b[0..2].copy_from_slice(&crate::PROTOCOL_VERSION.to_be_bytes());
        b[2..4].copy_from_slice(&(self.kind as u16).to_be_bytes());
        b[4..12].copy_from_slice(&self.generation.to_be_bytes());
        b[12..20].copy_from_slice(&self.sequence.to_be_bytes());
        b[20..24].copy_from_slice(&self.len.to_be_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Result<Self, HeaderError> {
        let b: &[u8; HEADER_LEN] = b.try_into().map_err(|_| HeaderError::Size)?;
        let version = u16::from_be_bytes([b[0], b[1]]);
        if version != crate::PROTOCOL_VERSION { return Err(HeaderError::Version); }
        let kind = match u16::from_be_bytes([b[2], b[3]]) {
            1 => Kind::Control, 2 => Kind::Video, 3 => Kind::File, 4 => Kind::Audio,
            _ => return Err(HeaderError::Kind),
        };
        let generation = u64::from_be_bytes(b[4..12].try_into().map_err(|_| HeaderError::Size)?);
        let sequence = u64::from_be_bytes(b[12..20].try_into().map_err(|_| HeaderError::Size)?);
        let len = u32::from_be_bytes(b[20..24].try_into().map_err(|_| HeaderError::Size)?);
        let limit = match kind {
            Kind::Video => 4 * 1024 * 1024,
            Kind::Control | Kind::File | Kind::Audio => 64 * 1024,
        };
        if len > limit { return Err(HeaderError::Limit); }
        Ok(Self { kind, generation, sequence, len })
    }
}
```

`Header::encode` is intentionally just serialization; send-side message validation is a separate required test. An incoming `Kind::File` header does not authorize file access. Enforce role, stream kind, session ID, lease/ticket and sequence before dispatching its body.

### 7.5 Cross-platform path component boundary

`crates/union-core/tests/paths.rs`:

```rust
use union_core::paths::safe_component;

#[test]
fn normal_names_are_accepted() {
    for name in ["report.txt", "résumé.md", "folder", "你好.txt"] {
        assert!(safe_component(name), "{name}");
    }
}

#[test]
fn traversal_streams_devices_and_ambiguous_names_are_rejected() {
    for name in ["", ".", "..", "../x", "x/y", "x\\y", "C:foo", "x:stream", "NUL", "con.txt", "COM1", "LPT9.txt", "COM¹.txt", "x.", "x ", "x\0y", "x\ny", "x?y"] {
        assert!(!safe_component(name), "{name:?}");
    }
}
```

`crates/union-core/src/paths.rs`:

```rust
pub fn safe_component(name: &str) -> bool {
    if name.is_empty() || name.len() > 240 || name == "." || name == ".."
        || name.ends_with('.') || name.ends_with(' ')
        || name.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return false;
    }
    let base = name.split('.').next().unwrap_or_default().to_uppercase();
    if matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return false;
    }
    for prefix in ["COM", "LPT"] {
        if let Some(suffix) = base.strip_prefix(prefix) {
            if matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³") {
                return false;
            }
        }
    }
    true
}
```

Name validation deliberately fails conservatively. Do not silently rename rejected source names; report the affected offer without logging private full paths. Add platform-specific collision tests because case folding and Unicode normalization differ between filesystems.

## 8. Validation matrix and proof requirements

### Gate order

| Gate | Must establish | Cannot be substituted by |
|---|---|---|
| A | Actual ARM64 hardware encode, actual Mac hardware decode, acceptable code text, closed-lid active capture | A published support table, x64 process launching, software encoding, installed virtual adapter |
| B | Half-screen interaction, correct DPI mapping, hover focus, bounded latency and recovery | Video playing while input/lease failures remain |
| C | Real native drag-copy in both directions to actual Finder/Explorer target folders | An upload panel, copied path text, file-inbox arrival, synthetic mouse events alone |
| D | Full release behavior, file integrity/security, reconnect, footprint and optional audio | Green portable tests, a model self-report, mocked peer responses |

### Real-device scenarios

| Scenario | Procedure | Required evidence |
|---|---|---|
| Half-screen + borders | Open right half; toggle frame twice; move to another Mac screen | Correct content rectangle, no distortion, exact OS/backing scale |
| Hover control | Type in Windows, move to local editor, type locally; repeat 20 times | No wrong-target typing; no stolen focus; local escape always available |
| Clipboard text | Copy multilingual multiline text in each direction; repeat identical text; disconnect mid-offer | Exact text, no loop, no stale overwrite, no post-disconnect sync |
| File copy/paste | Copy a file/folder in Finder then paste in Explorer; reverse direction | Matching hashes and layout, no `.part` publication |
| Drag/drop | Finder file→Explorer folder; Explorer file→Finder folder; repeat cancelled and disconnected | Actual native target folders receive verified copies; originals remain |
| Unsafe files | Offer a traversal name, ADS, device name, symlink/junction and colliding names | Rejection without escape/overwrite or arbitrary path reads |
| Closed lid | Establish valid capture; close on AC; use 10 minutes; disconnect/reconnect | Continuing new frames and working input, current topology recorded |
| Lock/UAC/suspend | Lock host, invoke a protected prompt, suspend if permitted | Remote lease revoked; no protected-desktop interaction; explicit reconnect after unlock |
| Connection loss | Interrupt only the app’s network path during held Shift and mouse-left | Host releases its injected state within deadline; file/drag cancelled |
| Bulk contention | Copy a large allowed fixture while editing/scrolling | Latency delta, bounded RAM and media queues, real transfer rate |
| Restart | Quit normally, force-close client, restart host app, reconnect | No zombie workers, stale clipboard publishing or old lease revival |
| Audio | Enable playback; test media and an approved Teams call; disable | Correct output endpoint, no old audio after reconnect, documented echo outcome |

### Latency procedure

Use a high-frame-rate camera that sees the physical input action and the Mac result in one recording. Before closing the lid, also film the source Windows display and Mac together to distinguish capture/presentation lag. Record camera fps and frame indices for at least 100 interactions; do not subtract timestamps from independently clocked devices. Save only non-work synthetic content. Calculate percentiles with `scripts/verify_latency.py` and include the source observation CSV hash in `docs/validation/release.md`.

A 60 fps stream has a frame interval of approximately 16.67 ms; the remote application cannot be literally zero-latency. Label a response goal as a measured target. If network loss triggers reliable-video stalls above the target, stop and make a measured transport decision—do not hide the issue with a local cursor demo.

### Resource procedure

Measure each process disconnected for 60 seconds and actively streaming for 10 minutes. Record CPU normalized against the machine’s logical processor count, private/resident memory, GPU/IOSurface allocations, encoder/decoder identities, frame age and queue high-water marks. Include the baseline resolution/fps and whether audio/file transfer is enabled; numbers without workload configuration are not comparable.

No one may mark a gate passed based on an expected-output example. The report must include the actual command, actual exit code and actual artifact/observation. Work-device policy blocks remain blockers.

## 9. Risks, trade-offs and unresolved decisions

| Risk / trade-off | Decision or explicit next gate |
|---|---|
| A custom native host is much more implementation work than reusing Sunshine/RDP | Chosen for the lean-runtime goal; do not pretend this is a weekend wrapper. Stop at native gates rather than build an unproven large stack |
| RDP’s failure is still undiagnosed | This design does not rely on RDP. If failure was policy, investigate approval before assuming a custom host is permitted |
| ARM64 encoder exists in docs but driver path fails or adds large delay | Actual enumeration + real encode/decode + latency gate; no silent software fallback |
| Closed lid removes the only active display or device sleeps | Software capture cannot manufacture a monitor or override sleep. Ask about allowed existing display/EDID hardware; driver-free does not mean hardware-free |
| 4:2:0 degrades colored small text | Judge code text before product work; a different codec changes scope and must be approved |
| Reliable H.264 stalls under Wi-Fi loss | Measure; stop capture before queuing, bounded generation reset; consider datagram/FEC only if the simpler approach fails measured targets |
| Finder↔Explorer cross-boundary native drag may not work as designed | Explicit early Gate C; do not promise arbitrary-app parity or replace it silently with an inbox |
| Clipboard/file sharing can exfiltrate work data | Separate opt-ins, active-session scope, origin tracking, no history, no content logs and approval before enabling |
| Focus-follows-mouse can be disruptive on macOS | Opt-in disclosure, safe previous-app restoration, click-to-focus option and local pause command |
| Native COM/AppKit lifetimes can leak/hang or corrupt memory | Per-thread ownership, narrowly scoped unsafe blocks with safety comments, native teardown tests and no unwind through FFI |
| PCM audio costs more bandwidth than a codec | Optional and off when not requested; add a small codec only after measuring the LAN workload |
| Signing/managed-device allowlisting may block running the artifacts | Separate authorization/distribution gate; do not bypass security prompts or promise that Rust/native ARM64 implies employer approval |

Before implementation, obtain only the information the next gate needs: work-PC run/sharing approval and a time window for the native ARM64 probe. Do not block the portable test work on a shopping list of speculative settings, and do not change the existing Sunshine/RustDesk/RDP installation during this plan.

## 10. Primary references inspected during planning

The API references below establish API contracts, **not execution on Amit’s hardware**. No repository source from another remote-desktop product should be copied without first resolving its license. Sunshine/Moonlight research was considered and is **not part of the selected dependency graph** after Amit’s lean-runtime clarification.

- [Windows Graphics Capture](https://learn.microsoft.com/en-us/windows/apps/develop/media-authoring-processing/screen-capture) — frame-pool surface lifetime, consent and capture sizing.
- [Free-threaded capture frame pool](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.direct3d11captureframepool.createfreethreaded) — callback threading without a DispatcherQueue dependency.
- [Registering and enumerating MFTs](https://learn.microsoft.com/en-us/windows/win32/medfound/registering-and-enumerating-mfts) — hardware transforms require explicit enumeration flags.
- [Hardware MFTs](https://learn.microsoft.com/en-us/windows/win32/medfound/hardware-mfts) — hardware/asynchronous attributes and input/output event model.
- [H.264 encoder](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-encoder) and [low-latency property](https://learn.microsoft.com/en-us/windows/win32/medfound/codecapi-avlowlatencymode) — media types, optional codec properties and frame-reordering considerations.
- [Require hardware VideoToolbox decoder](https://developer.apple.com/documentation/videotoolbox/kvtvideodecoderspecification_requirehardwareacceleratedvideodecoder.md) — decoder creation fails rather than falling back when hardware is required.
- [Direct access to Apple video encoding/decoding](https://developer.apple.com/videos/play/wwdc2014/513) — parameter sets, sample buffers, decode order and presentation integration; recheck current SDK availability for the actual implementation.
- [SendInput](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput) — insertion-count validation and UIPI restrictions.
- [Windows Shell clipboard formats](https://learn.microsoft.com/en-us/windows/win32/shell/clipboard) — file objects are not text paths; `CF_HDROP`, descriptors and file contents are distinct formats.
- [DoDragDrop](https://learn.microsoft.com/en-us/windows/win32/api/ole2/nf-ole2-dodragdrop) and [IDropTarget::Drop](https://learn.microsoft.com/en-us/windows/win32/api/oleidl/nf-oleidl-idroptarget-drop) — native source/target protocol and OLE-owned dispatch.
- [NSFilePromiseProvider](https://developer.apple.com/documentation/appkit/nsfilepromiseprovider) — the page retrieval was a documentation shell; the actual filename, destination URL, callback and queue contracts were verified in the installed macOS SDK’s `AppKit.framework/Headers/NSFilePromiseProvider.h`.
- [Quinn transport configuration](https://docs.rs/quinn/0.11.9/quinn/struct.TransportConfig.html) — explicit stream/connection flow-control and timeout controls.
- [Keyring 3.6.3 documentation/source](https://raw.githubusercontent.com/hwchen/keyring-rs/v3.6.3/src/lib.rs) — explicit native feature selection is necessary; otherwise an unintended mock store can be selected.

## Completion definition

The result is complete only when the two native ARM64 artifacts launch normally, all required real-device gates pass, and the validation report links the exact tested artifacts. A plan, compile, video-only demo, successful software fallback or “files transferred to an inbox” is not completion of this workflow.
