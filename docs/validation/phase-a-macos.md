# Phase A6 — macOS native decode/presentation probe

## Status: PARTIAL, not an A6 pass

A real native executable was built and exercised on this Mac. Hardware-required
VideoToolbox decoding and the app's own native display path both ran successfully
with **LOCAL_MAC_SYNTHETIC** input. This is **not Windows interoperability evidence**.

Two acceptance gaps remain:

1. No Windows host-generated fixture was supplied.
2. The requested `objc2` 0.6 / framework 0.3 bindings were not present in the local
   Cargo source cache. Searches of the cache and local repositories found none;
   network access was prohibited. The executable therefore uses a **provisional,
   compiler-checked Objective-C SDK bridge** (`native/probe.m`) with Rust ownership
   and parsing code, not the requested bindings. Every successful JSON receipt
   explicitly says `"bindings":"OFFLINE_SDK_BRIDGE_NOT_OBJC2"`. This is a declared
   implementation deviation, not an assertion that the binding requirement passed.
   Replace the bridge with the prescribed bindings when locally available (or
   dependency retrieval is authorized), then repeat native acceptance.

No dependency was downloaded or installed. No commit was made. No screen,
clipboard, desktop, camera, microphone, or global input hook was used. No network
was used. The visible probe displayed only the generated test pattern in its own
ordinary titled/resizable window. No desktop screenshot was captured.

## Artifact and environment

- Source: `crates/union-client-macos/` (standalone Cargo workspace, no Cargo dependencies).
- Executable: `/Users/amitrajbudhu/Git/union/target/macos-probe/debug/union-client-macos`.
- Executable SHA-256: `51965cee0f193145c0ba1ad7e72c36a9d03347ace6acd8c49329df5a2e82efa0`.
- Host: `aarch64-apple-darwin`, macOS `27.2.1` build `26B131`.
- `rustc 1.96.0 (ac68faa20 2026-05-25)`, SDK `27.2`.
- Actual Mach-O deployment minimum read back with `xcrun vtool -show-build`: **14.4**.
- `otool -L` showed only Apple system frameworks/libraries: AppKit, AVFoundation,
  QuartzCore, CoreMedia, CoreVideo, CoreFoundation, VideoToolbox, Foundation,
  libSystem and libobjc. No FFmpeg/GStreamer/wgpu/external media runtime linkage.
- Build tooling requires the installed Xcode SDK and `xcrun clang` / `ar`.

All Cargo commands below ran from `/Users/amitrajbudhu/Git/union` with:

```sh
export CARGO_TARGET_DIR=/Users/amitrajbudhu/Git/union/target/macos-probe
```

Only the macOS crate, this document, and explicitly permitted build-owned
`target/probes` / `target/macos-probe` artifacts were written by this workstream.
The crate has its own `Cargo.lock`; the root manifest and root lock were not edited.

## Fixture provenance — development input only

First inspected the installed encoder's actual flags:

```sh
/opt/homebrew/bin/ffmpeg -hide_banner -h encoder=h264_videotoolbox
```

It reported `allow_sw` (default false), `require_sw` (default false), `realtime`,
`baseline`, and `nv12` support. These were then used explicitly:

```sh
mkdir -p target/probes
/opt/homebrew/bin/ffmpeg -hide_banner -nostdin \
  -f lavfi -i testsrc2=size=640x360:rate=30 -t 3 -an \
  -c:v h264_videotoolbox -allow_sw 0 -require_sw 0 -realtime 1 \
  -profile:v baseline -b:v 2M -bf 0 -g 30 -pix_fmt nv12 -f h264 \
  target/probes/LOCAL_MAC_SYNTHETIC_640x360_30.h264

/opt/homebrew/bin/ffmpeg -hide_banner -nostdin \
  -f lavfi -i testsrc2=size=320x240:rate=30 -t 1 -an \
  -c:v h264_videotoolbox -allow_sw 0 -require_sw 0 -realtime 1 \
  -profile:v baseline -b:v 1M -bf 0 -g 30 -pix_fmt nv12 -f h264 \
  target/probes/LOCAL_MAC_SYNTHETIC_320x240_30.h264
```

Both generation commands exited **0**, producing **90** and **30** frames,
respectively. FFmpeg warned that unset NV12 color range defaults to MPEG range.
`allow_sw 0` disallowed software encoder fallback. Decoder hardware use was
independently queried from VideoToolbox, not inferred from encoder selection.
FFmpeg is never invoked by product code and the fixtures are not bundled.

| File under `target/probes/` | Bytes | SHA-256 |
|---|---:|---|
| `LOCAL_MAC_SYNTHETIC_640x360_30.h264` | 732028 | `160dbb9bf35e0e2e04d9e6cf37c5ff78a12df425321d1734cab651e1406e2e7b` |
| `LOCAL_MAC_SYNTHETIC_320x240_30.h264` | 123545 | `e59015bd61bb6ebbc371bbf4ad93c6d33ce4c73ecb62e71907f79f48b220d3ca` |
| `LOCAL_MAC_SYNTHETIC_change.h264` | 855573 | `93f3f550c02f2bb61fd4e57d1c30a6ef88ab2b11e2166fddc4a5d09133915cc7` |
| `INVALID_truncated.h264` | 12 | `9a3970fcb38feb24b60bc9b1ccc234a979726da6a1e6ea677d02bc8eb6006267` |

The change fixture is the byte concatenation of the two real encoder outputs
(640×360 first, then 320×240). The negative fixture is **only the first 12 bytes**
of the 640×360 file; it is deliberately invalid, not a purported compressed sample.
The exact Python derivation command and computed hashes are recorded in
`target/probes/macos-derived-fixtures.log`.

## Implementation constraints and ownership

- Bounded Annex B parser and checked four-byte big-endian AVCC lengths.
- Limits: 64 MiB input, 4 MiB NAL/access unit, 4096-byte parameter sets, 4096 access
  units, 3840×2160 maximum progressive image dimensions.
- Supported probe subset: progressive 8-bit 4:2:0, one active SPS/PPS, no B pictures,
  FMO or scaling matrices. Fixed **30 fps** probe timestamps, not a media demuxer.
  Unsupported syntax fails closed; arbitrary H.264 compatibility is not claimed.
- SPS/PPS parsing checks bounded Exp-Golomb values, SPS/PPS association, cropping,
  VUI/HRD truncation and RBSP trailing bits before native format creation.
  Format byte changes advance a generation. Every new generation requires IDR.
- Calls `CMVideoFormatDescriptionCreateFromH264ParameterSets` with AVCC length size 4.
- Decoder specification explicitly sets
  `kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder = true`.
  Session creation additionally requires a successful Boolean **true** read of
  `kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder`.
  There is no software retry/fallback path.
- Compressed bytes are copied into owned CMBlockBuffers; ready CMSampleBuffers
  carry one access unit each. The native sample does not borrow a Rust Vec after
  submission. `kVTDecodeFrame_EnableAsynchronousDecompression` is set.
- Callback context remains stable through wait, invalidation and release. A
  borrowed callback CVPixelBuffer is retained before crossing into a bounded
  eight-image Rust queue. Rust `Image` releases exactly that retain on drop.
  The callback never touches AppKit, never mutates decoded images, and catches
  Rust panics rather than allowing unwind through FFI.
- Presentation keeps at most one additional pending retained image under renderer
  backpressure; a not-ready renderer does not silently drop it. No decoder or
  renderer submission occurs while holding the callback queue mutex. Overflow is counted and fails
  native acceptance, rather than blocking a callback on its consumer.
- AppKit/window/layer/enqueue operations run on the process main thread. The Rust
  window and decoder owners are `!Send`/`!Sync`; the bridge also checks main-thread
  status for AppKit calls. Its ordinary app event loop is not a global event tap.
- Uses `AVSampleBufferDisplayLayer.sampleBufferRenderer` and the renderer's
  `enqueueSampleBuffer:` / `status` / `copyDisplayedPixelBuffer` APIs. Decoded
  image sample buffers have `kCMSampleAttachmentKey_DisplayImmediately` set via
  their sample attachments dictionary; no control timebase is installed.
- Format transitions drain and invalidate the old hardware session before creating
  the replacement. Final shutdown waits for asynchronous/delayed frames, drains
  retained images, invalidates and releases the decoder, services the renderer
  briefly, flushes/detaches the layer and closes the owned window. Error paths use
  RAII cleanup as well. `shutdown_quiescent` concerns decoder callbacks and the
  probe's retained image ownership, not a claim that GPU/system resources have
  synchronously disappeared.
- Fixture reads reject non-regular/symlink leaves and are byte-bounded. macOS open
  also uses SDK-verified `O_NONBLOCK | O_NOFOLLOW` to avoid FIFO substitution waits.

### SDK verification

Authoritative declarations were read directly from the installed SDK headers:

- `VideoToolbox.framework/Headers/VTDecompressionSession.h`: callback borrowed-image
  contract, asynchronous decode, wait, invalidation, and no callback on submit error.
- `VideoToolbox.framework/Headers/VTDecompressionProperties.h`: require-hardware
  creation key and read-only hardware-in-use property.
- `VideoToolbox.framework/Headers/VTErrors.h`: asynchronous / frame-dropped flag bits.
- `AVFoundation.framework/Headers/AVSampleBufferDisplayLayer.h`: `sampleBufferRenderer`
  available macOS 14.0; do not mix the layer's old enqueue methods with its renderer.
- `AVFoundation.framework/Headers/AVSampleBufferVideoRenderer.h`: renderer enqueue,
  readiness, status, image readback (14.4), and sample attachment semantics.

The bridge compiled with `-Wall -Wextra -Werror` against SDK 27.2; there were **no
incorrect-selector/API compile retries**. Native enqueue is available for
Objective-C in this SDK (the newer Swift receiver deprecation does not invent an
Objective-C receiver selector). `copyDisplayedPixelBuffer` reads only the owned
renderer output, not the desktop or another application's window.

## Tests: red first, then package gates

Initial parser test run (before implementation):

```sh
cargo test --offline --manifest-path crates/union-client-macos/Cargo.toml
```

Result: exit **101**, **0 passed / 5 failed**, each failing at the intentional
parser/AVCC/parameter-validation TDD stub. After implementation those tests passed.
An additional full-RBSP/trailing-bits regression was observed red before its fix
(`macos-rbsp-red.log`). Tightened validation exposed a test mutation that flipped a
PPS stop bit; the test was corrected to construct a valid changed PPS field.

A native run also exposed an initial backpressure drop (**90 decoded / 89 enqueued**).
Its receipt is retained at `macos-native-visible-initial-backpressure.json`.
A pending-image ownership regression was added and observed red
(`macos-backpressure-red.log`), then implemented. The final visible acceptance gate
requires **enqueued == decoded**, not merely one successful enqueue.

Final commands, all exit **0**:

```sh
cargo fmt --check --manifest-path crates/union-client-macos/Cargo.toml
cargo test --offline --locked --manifest-path crates/union-client-macos/Cargo.toml
cargo clippy --offline --locked --manifest-path crates/union-client-macos/Cargo.toml --all-targets -- -D warnings
```

**13 tests passed, 0 failed, 0 ignored**: eight Annex B / AVCC / parameter / generation
cases, four callback/pending-image lifetime/overflow/shutdown cases, and one JSON
escaping case. Hardware acceptance is **not** an ignored unit test: it is the
separate explicit CLI exercised below. Package tests themselves never initialize
AppKit or a hardware decoder. Final full gate output:
`target/probes/macos-gates-v3.json`.

## Actual native acceptance commands and results

These commands were run on this Mac, not merely proposed:

```sh
cargo run --offline --locked --manifest-path crates/union-client-macos/Cargo.toml -- \
  --probe-decode target/probes/LOCAL_MAC_SYNTHETIC_640x360_30.h264 \
  --seconds 3 --headless --json --source LOCAL_MAC_SYNTHETIC

cargo run --offline --locked --manifest-path crates/union-client-macos/Cargo.toml -- \
  --probe-decode target/probes/LOCAL_MAC_SYNTHETIC_640x360_30.h264 \
  --seconds 3 --json --source LOCAL_MAC_SYNTHETIC

cargo run --offline --locked --manifest-path crates/union-client-macos/Cargo.toml -- \
  --probe-decode target/probes/LOCAL_MAC_SYNTHETIC_change.h264 \
  --seconds 4 --headless --json --source LOCAL_MAC_SYNTHETIC

cargo run --offline --locked --manifest-path crates/union-client-macos/Cargo.toml -- \
  --probe-decode target/probes/INVALID_truncated.h264 --seconds 3 --headless --json
```

| Final run | Exit | Submitted | Decoded | Enqueued | HW verified | Sessions | Retains/releases | Shutdown |
|---|---:|---:|---:|---:|---|---:|---|---|
| Headless, 3 s | 0 | 90 | 90 | 0 | true | 1 | 90 / 90 | quiescent |
| Own window, 3 s | 0 | 90 | 90 | 90 | true | 1 | 90 / 90 | quiescent |
| Format change, 4 s | 0 | 120 | 120 | 0 | true for both | 2 | 120 / 120 | quiescent |
| Truncated negative | 1 | — | — | — | not attempted | — | — | rejected before session |

All successful runs reported zero callback errors, callback panics, queue overflow,
after-shutdown callbacks, and shutdown errors. All decode callbacks in these runs
reported the asynchronous flag. Final visible run reported renderer status **1
(Rendering)**, **501** non-null displayed-image observations, and zero backpressure
observations. Its window occupied half the visible screen width (normal titled
window; final borderless UX is not implemented).

The negative returned exactly:

```json
{"ok":false,"error":"no coded pictures","software_fallback":false}
```

**Evidence distinctions:** `decoded` counts successful non-null decoder outputs;
`enqueued` counts actual renderer enqueue calls accepted without renderer failure.
The non-null `copyDisplayedPixelBuffer` observations exercise renderer output, but
are repeated polls, **not 501 distinct displayed frames**. Exact per-frame renderer
consumption is unknown (`renderer_consumed_frames: null`). Physical visibility /
photons were not measured (`photons_verified: false`). Headless results make no
presentation claim. `--source` is an explicit provenance label, not authentication
of a fixture producer.

Final structured receipts (including exact argv, actual exit and native JSON):

- `target/probes/macos-native-v3.json`
- `target/probes/macos-v3-headless.json`
- `target/probes/macos-v3-visible.json`
- `target/probes/macos-v3-parameter_change.json`
- `target/probes/macos-v3-invalid.json`
- `target/probes/macos-deployment-v3.json`
- `target/probes/macos-binary-v3.json`

Historical v1/v2 evidence is retained, not substituted for the final receipts.
An initial Mach-O inspection exposed Rust's default deployment minimum 11.0;
explicit final link settings corrected it to 14.4, verified by readback before
repeating the native runs above.

## Still required

- Prescribed objc2/framework bindings migration and revalidation.
- Actual Windows host fixture plus its source/generation metadata and checksum;
  then rerun both hardware and own-window probes against that fixture.
- Independent review of the unsafe/native boundary (not available within this
  isolated implementation workstream).
- Any broader A6/performance/Windows/transport/end-user UX acceptance remains
  unproven. No full Phase A6 pass is declared by this document or the CLI.

## Exception-cleanup / PE directory-bounds review fixes

The two quality-review blockers were reproduced before implementation. Receipts
are versioned under gitignored `target/probes/native-exception-fix.*-v1.json`:

- `red-v1.json`: PE tests exited **1** (17 tests, four failing assertions including
  both forms of the advertised-directories/outside-header repro). The isolated
  native integration test exited **101**: its standalone executable ran ten cases
  and failed 16 checks. Throwing at `enqueueSampleBuffer:` left a real created
  CMSampleBuffer unreleased and its real CVPixelBuffer final-release callback
  uncalled. Throwing during destroy skipped subsequent cleanup and leaked the
  transferred owner/children under the original build flags.
- `focused-green-v1.json`: the same PE suite passed **17/17**, exit **0**; the same
  native integration test passed, exit **0**, with **ten native cases / zero failed
  checks / zero UI windows created**.
- `gates-v1.json`: package fmt, offline/locked tests, strict all-targets clippy,
  offline/locked build and scoped `git diff --check` all exited **0**. Package tests
  now pass **14/14**: the original 13 plus the isolated native exception regression.

Exact test/gate commands (from the repository root):

```sh
python3 -m unittest discover -s scripts/tests -p test_verify_pe_arm64.py -v
CARGO_TARGET_DIR=target/macos-probe cargo test --offline --locked --manifest-path crates/union-client-macos/Cargo.toml --test native_exception_cleanup -- --nocapture
CARGO_TARGET_DIR=target/macos-probe cargo fmt --check --manifest-path crates/union-client-macos/Cargo.toml
CARGO_TARGET_DIR=target/macos-probe cargo test --offline --locked --manifest-path crates/union-client-macos/Cargo.toml
CARGO_TARGET_DIR=target/macos-probe cargo clippy --offline --locked --manifest-path crates/union-client-macos/Cargo.toml --all-targets -- -D warnings
CARGO_TARGET_DIR=target/macos-probe cargo build --offline --locked --manifest-path crates/union-client-macos/Cargo.toml
```

The PE parser now checks `112 + NumberOfRvaAndSizes * 8 <= SizeOfOptionalHeader`
only after validating a complete PE32+ optional header. New cases cover zero
entries, exact bounds, absent/partial directory storage, maximum-u32 count and
short reads; the existing PE32 rejection remains green. These are synthetic
header-parser tests, not PE loader, execution, or provenance proof.

The bridge now compiles with `-fobjc-arc-exceptions`. Enqueue releases exactly its
created sample and format references in `@finally`, including thrown exceptions.
Destroy independently attempts renderer flush, layer detach, window order-out and
close, preserves the failure result, and unconditionally releases the transferred
owner. Failed partial window creation reuses the same best-effort cleanup.

`tests/native_exception_cleanup.m` is a separate test-only translation unit that
includes the shipping bridge and instruments **real CoreMedia** create/release
calls. Its NSObject renderer double throws a real NSException at enqueue or status;
real `CVPixelBufferCreateWithBytes` storage must reach its final-release callback
only after the caller releases its own reference. Success and backpressure paths
are also checked. Window-owning NSObject doubles throw individually at flush,
detach, order-out or close, and at all four steps together. Every teardown action
must still run once, return failure after any exception, and release the bridge
owner and each child exactly once (weak-reference and dealloc-counter checks).
The test runner follows the production ARC-exception flag. There is no shipping
fault macro/environment variable, hardware decoder, NSApplication initialization,
or real NSWindow in these fault tests. Exceptions from actual AppKit creation and
actual system renderer internals were **not** forcibly injected.

After the fixes, the existing development fixture was reused unchanged. The
rebuilt executable SHA-256 is
`aaf5cb22091258b03182ffc48f25d8a20b82efcfa4bf036045b26f0983ca406b`;
this is **not the artifact covered by the earlier parent receipt**
`target/probes/parent-native-check.json`. A new independent parent check must use
this rebuilt artifact. `artifact-v1.json` records its hash, unchanged fixture hash,
Mach-O minimum **14.4**, SDK **27.2**, and Apple-system-only dynamic linkage.

The following native commands each ran **once** after rebuilding:

```sh
target/macos-probe/debug/union-client-macos --probe-decode target/probes/LOCAL_MAC_SYNTHETIC_640x360_30.h264 --seconds 3 --headless --json --source LOCAL_MAC_SYNTHETIC
target/macos-probe/debug/union-client-macos --probe-decode target/probes/LOCAL_MAC_SYNTHETIC_640x360_30.h264 --seconds 3 --json --source LOCAL_MAC_SYNTHETIC
target/macos-probe/debug/union-client-macos --probe-decode target/probes/INVALID_truncated.h264 --seconds 1 --headless --json
```

`native-v1.json` records exact commands, exits and returned native JSON:

| Run | Exit | Submitted / decoded / enqueued | Retains / releases | HW verified | Shutdown |
|---|---:|---|---|---|---|
| Headless | 0 | 90 / 90 / 0 | 90 / 90 | true | quiescent |
| Own window | 0 | 90 / 90 / 90 | 90 / 90 | true | quiescent |
| Truncated negative | 1 | rejected before session | — | not attempted | — |

Both positive runs returned zero callback errors/panics, queue overflow,
after-shutdown callbacks and shutdown errors. The own-window run reported
renderer status **1**, **eight** backpressure observations and **501** non-null
renderer-image polls (not distinct-frame consumption or photon measurements).
The negative remained `{"ok":false,"error":"no coded pictures","software_fallback":false}`.
`LOCAL_MAC_SYNTHETIC` and `OFFLINE_SDK_BRIDGE_NOT_OBJC2` labels remain unchanged.
No Windows interoperability, closed-lid, prescribed-binding or full Phase A6 pass
is established by these fixes. No desktop capture, global input, clipboard,
network, installation, staging or commit was performed by this fix workstream.

## Surface text-card hardware decode

The transferred 1080p text card from the Surface's Qualcomm hardware H.264
encoder matched the reported SHA-256 (`90ea4bf40f486bbf78bd40cae0dd2864a17cb7bcfd14f76fd86cba264f331f0d`).
Hardware-required headless VideoToolbox decode of that exact bitstream exited 0:
one submitted, one decoded, hardware-in-use verified, zero errors and balanced
image ownership. The original fixture was not modified or transcoded. See
`target/probes/surface-text-card-mac-headless-v1.json` for the receipt.

For the opt-in visual check, run this from the Union checkout on the Mac:

```sh
target/macos-probe/debug/union-client-macos --probe-decode target/probes/surface-text-card-90ea4bf4.h264 --seconds 20 --json --source WINDOWS_HOST_FIXTURE
```

Leave the window at its default half-width. Note the smallest readable row on
the light and dark panels, and whether colored text has objectionable bleeding
compared with monochrome. Return the visual result and probe JSON; enqueue and
renderer-output observations alone do not measure text clarity. This window
displays only the generated fixture and does not capture the Mac desktop.

Amit's run reported one frame decoded and enqueued, renderer status `Rendering`,
4,025 non-null displayed-buffer polls, and clean teardown with 1/1 retains and
releases. The operator reported that the smallest text was readable, with slight
blur acceptable for Phase A. This records legibility of a static fixture; it
does not measure distinct displayed frames, latency, or colored edge bleed.
User-supplied JSON and visual note:
`target/probes/surface-text-card-mac-own-window-v1.json`.
