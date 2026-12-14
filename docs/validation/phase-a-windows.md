# Phase A — Windows ARM64 capture / hardware H.264 probe

## Gate: native acceptance INCOMPLETE

The standalone `crates/union-host-windows` package now contains a real one-frame
capture-to-hardware-MFT encoding implementation, not a `not_implemented` encoder
stub. It is **ARM64 Windows cross-type-checked only**. No Windows native code,
Windows encoder, captured pixels or encoded samples were observed on this Mac.
A5 is not accepted; Phase B must not start on the strength of these tests.

| Capability | Implementation | Native evidence |
| --- | --- | --- |
| Explicit CLI, selected monitor, bounded child supervision | Preserved | Mac CLI / owned subprocess tests only |
| Native/process ARM64 check; COM MTA; MF LITE lifetime | Implemented | Windows NOT RUN |
| Hardware H.264/NV12 inventory | `MFTEnumEx(VIDEO_ENCODER, HARDWARE, NV12, H264)` | Windows NOT RUN |
| WGC owned BGRA texture / GPU completion / frame close | Implemented; stop capture after one frame | Windows NOT RUN |
| Captured BGRA → NV12 | **PROBE-ONLY CPU staging/readback**, BT.709 limited-range 4:2:0 | Portable conversion vectors passed; GPU mapping NOT RUN |
| Real encoder activation and media types | `ActivateObject<IMFTransform>` from hardware enumeration; runtime async unlock; H.264 output before NV12 input | Windows NOT RUN |
| Async sample submission / output / drain | NeedInput/HaveOutput/DrainComplete; `GetEvent(NO_WAIT)` and bounded polling | Portable state tests passed; MFT execution NOT RUN |
| H.264 framing / SPS+PPS extraction | Annex B or avcC-described AVCC; bounded sample/config parsing | Synthetic parser fixtures passed; no actual host output |
| Graceful encoder shutdown | Flush, end streaming, `ShutdownObject`, verify `MFSHUTDOWN_COMPLETED` | Windows NOT RUN |
| Windows ARM64 PE executable | No new link attempt in this encode slice | Prior attempt failed: `link.exe` absent |

## Safety and scope

- Bare launch, malformed arguments and `--help` do not initialize native APIs.
  `--inventory-only` does not activate a transform or capture any desktop.
- `--probe` explicitly consents to capturing the selected existing monitor.
  Default: primary monitor at probe start. `--monitor-index N` preserves the
  zero-based `EnumDisplayMonitors` selection. Reports retain monitor rectangles,
  primary flags and selected index; no replacement display is silently selected.
- **Prepare a non-sensitive test desktop first.** Unlike the earlier copy-only
  implementation, this version reads captured BGRA pixels into process memory
  and converts them on the CPU. JSON and help explicitly label that path
  `PROBE_ONLY_CPU_STAGING_BGRA8_TO_NV12_BT709_LIMITED (not zero-copy)`.
  This is not a D3D11 video-processor, DXGI-surface-input or shipping-performance
  implementation. It does not establish that the driver requires CPU input.
- Captured pixels and encoded payload bytes are **never saved, printed or sent**.
  There is no fixture-export option. SPS/PPS are extracted in memory; JSON exposes
  only their byte lengths, NAL types and framing, not pixel or bitstream payloads.
  Do not substitute Mac-generated fixtures for actual Windows interoperability.
- No network, listener, clipboard, input injection, driver, privileged service,
  elevation, autostart, power/firewall policy modification or deployment is added.
  MF startup remains LITE. D3D11 remains `D3D_DRIVER_TYPE_HARDWARE`, with no WARP,
  software encoder or inbox-codec fallback.

### Exact native sequence implemented

1. Enumerate HARDWARE-only NV12/H.264 encoders; retain and free the activation
   array with its individual COM references. Inventory optional attributes remain
   nullable with exact `attribute_errors`. Missing activation-store async/name/URL
   attributes **do not fail successful enumeration**. Inventory never activates.
2. Obtain one WGC frame, copy to an owned BGRA8 texture, observe GPU EVENT BOOL
   completion, explicitly close/drop the source frame, then close session/pool.
   No source lease is passed into conversion/encoding.
3. Create a READ staging texture; copy the owned texture and map with
   `D3D11_MAP_FLAG_DO_NOT_WAIT`, bounded by the encoder budget. Validate dimensions,
   format, row pitch, checked mapped extent and pointer before making a slice.
   Always unmap after conversion, including conversion/validation errors.
4. Convert pitched BGRA8 to tightly packed NV12 in RAM. The portable conversion
   tests cover black/white/R/G/B BT.709 limited-range vectors, alpha/padding
   independence, 2×2 chroma averaging, short rows/buffers and overflow. No scaling,
   crop or invented padding pixels. Even dimensions 2–8192 and a 128 MiB mapped
   extent cap are required; unsupported layouts fail explicitly.
5. Try **the first enumerated hardware encoder only**. Preserve its actual CLSID,
   activate `IMFTransform`, query runtime `MF_TRANSFORM_ASYNC`, require async=true,
   then set `MF_TRANSFORM_ASYNC_UNLOCK`. Missing runtime async is an encode error;
   missing async on the activation object is not used as a hard capability gate.
   Failure of the first encoder does not prove all installed encoders unusable.
6. Require one input/output stream. Respect returned IDs, with the documented
   zero-based fallback only for `GetStreamIDs == E_NOTIMPL`. Negotiate H.264
   Baseline output first, then NV12 input: captured size, nominal 30 fps,
   8,000,000 bit/s and BT.709 limited-range metadata. Input timestamp is zero,
   duration `10_000_000 / 30` in 100 ns units. This is a one-frame capability proof,
   **not** a sustained 1080p60, low-latency, text-fidelity or rate-control result.
7. Send BEGIN_STREAMING and START_OF_STREAM. Poll `GetEvent(NO_WAIT)`, validate the
   event HRESULT/status and NeedInput stream ID, and submit exactly one real
   sample only in response to NeedInput. Then send END_OF_STREAM and DRAIN.
   Already-queued NeedInput events never cause extra submissions while draining.
   Make exactly one ProcessOutput call per HaveOutput, never a speculative output
   poll. The portable state model cannot pass on output before input, duplicate
   input, premature drain completion or a drain with no output.
8. Honor `PROVIDES_SAMPLES` / `CAN_PROVIDE_SAMPLES`, or allocate bounded aligned
   buffers using `GetOutputStreamInfo` requirements. Generated
   `MFT_OUTPUT_DATA_BUFFER` uses `ManuallyDrop`: both sample and event-collection
   references are explicitly released on success **and** failure. Buffer locks
   are bounded by validated lengths and always unlocked after copying in memory;
   unlock failures enter cleanup errors. Unsupported stream changes, in-band
   events, output layouts, alignments or excessive event counts fail explicitly.
9. Read nonempty real output buffers, separately count raw output samples/bytes
   and framing-validated samples, and extract SPS/PPS from the current media-type
   sequence header and/or in-band Annex B NALs. AVCC length size comes from avcC,
   never guessed from an unknown sample. Reject truncated lengths, empty NALs,
   forbidden header bits, invalid types, oversized config/payload and excessive
   NAL counts. Configuration is capped at 64 KiB, output at 32 MiB/sample and
   1,024 NALs/sample. This validates framing, **not decoder acceptance or image
   fidelity**. Header-only samples cannot satisfy the final VCL requirement.
10. Require DrainComplete plus real validated VCL output and SPS/PPS before
    encoding success. Flush/end streaming and shut down the activated object on
    success and error paths; verify its shutdown status. Release all native
    objects before MFShutdown and balanced COM/WinRT teardown. Cleanup failures
    prevent full-probe success even if the encoder already emitted output.

### Timeouts, reports and exits

`--seconds` (1–60, default 10) now bounds waiting for the **first** captured frame,
not a full-duration recording. An already-started GPU copy has up to 500 ms to
complete; the one-frame conversion/activation/encode/drain path has a further
5-second polling budget. Drivers can still block inside individual native calls.
The existing owned-child supervisor bounds the entire process to requested
seconds + 10 (inventory: 15), with bounded kill/reap/output-drain handling. Forced
termination is failure, never proof of graceful native cleanup.

The report retains the original stages/counters and adds selected encoder CLSID,
runtime async observation, explicit input source/conversion label, conversion and
input counts, NeedInput/HaveOutput counts, output bytes, validated sample count,
NAL layout/types, SPS/PPS lengths and drain completion. All initialize empty/zero.
No success-shaped unit fixture is a hardware observation.

- **0:** successful inventory (including zero entries), or a full probe with all
  required stages and clean shutdown; nonzero captured/copied/completed/released
  counters must agree. Exactly one converted captured frame must correspond to
  one accepted input sample; hardware identity, runtime async, event counters,
  nonempty actual output, validated framing, VCL, SPS/PPS and drain are required.
  A synthetic input label cannot pass the full captured-frame proof.
- **1:** incomplete/failed native probe, no encoder/output, timeout, malformed
  output, counter/stage mismatch, cleanup or supervision failure.
- **2:** invalid CLI or unsupported platform/architecture. A Mac ARM64 process
  never becomes a Windows ARM64 hardware observation. Its encoding stays not_run.

Not implemented or established: D3D11 video processing / zero-copy NV12 input,
`ICodecAPI` low-latency negotiation, sustained stream/performance measurements,
resize/recreation, testing every installed encoder, synthetic fixture export,
Windows→Mac decoding, text fidelity or closed-lid operation. Those remain gaps,
not implied successes of a one-frame framing probe.

## Actual validation in this encode slice (macOS only)

Workdir: `/Users/amitrajbudhu/Git/union`. Every Cargo check/test/clippy/run used
`CARGO_TARGET_DIR=target/windows-probe`. Package remains standalone; no root
manifest/lock changes were made by this worker. Dependency is cached
`windows 0.61.3`; generated definitions for every new MF/D3D call were inspected.
The parent made `aarch64-pc-windows-msvc` available in pinned **1.96.0** before the
final cross-check. Type-check and clippy succeeded on the first attempt; no API
compile-fix iteration, SDK install, linker bootstrap or native execution occurred.

| Actual command | Actual result |
| --- | --- |
| `cargo +1.96.0 test --manifest-path crates/union-host-windows/Cargo.toml --locked codec::tests` before implementation | **Exit 101, expected RED:** conversion/parser/state functions absent |
| Package unit tests with the new inconsistent-counter regression, before report-gate repair | **Exit 101, expected RED:** 22 passed, 1 failed; old gate incorrectly returned 0 for copied=2/completed=1 |
| Focused `codec::tests::incomplete_parameter_sets_and_header_only_slices_are_rejected -- --exact` regression | **Exit 101 RED**, then **exit 0 GREEN** after rejecting incomplete in-band SPS headers; header-only slices are also rejected |
| `cargo +1.96.0 test --manifest-path crates/union-host-windows/Cargo.toml --locked` after implementation | **Exit 0: 24 unit + 5 executable CLI tests passed; 0 ignored** |
| `cargo +1.96.0 check --manifest-path crates/union-host-windows/Cargo.toml --target aarch64-pc-windows-msvc --all-targets --locked` | **Exit 0**, Windows ARM64 metadata/type-check only |
| `cargo +1.96.0 clippy --manifest-path crates/union-host-windows/Cargo.toml --target aarch64-pc-windows-msvc --all-targets --locked -- -D warnings` | **Exit 0**, Windows ARM64 source/test targets checked, not executed |
| `cargo +1.96.0 clippy --manifest-path crates/union-host-windows/Cargo.toml --all-targets --locked -- -D warnings` | **Exit 0**, Mac target |
| `cargo +1.96.0 fmt --manifest-path crates/union-host-windows/Cargo.toml -- --check` | **Exit 0** |
| `cargo +1.96.0 run --manifest-path crates/union-host-windows/Cargo.toml --locked -- --probe --seconds 1 --json` | **Exit 2**; actual macOS/aarch64, architecture unsupported, capture/encoding not_run, all frame/sample counters zero |
| `cargo +1.96.0 run --manifest-path crates/union-host-windows/Cargo.toml --locked -- --inventory-only --json` | **Exit 2**; no fake successful empty inventory |

Local noncommitted execution receipts:
`target/windows-probe/windows-encode-validation.json` (earlier portable commands
and negative-platform CLI outputs) and
`target/windows-probe/windows-encode-final-validation.json` (final 24+5 tests,
Windows ARM64 cross-check/clippy, Mac clippy and formatting outputs/exit codes).
Earlier copy-only-stage linking failed with `link.exe` not found; this
encode slice did not attempt linking again. Windows SDK/import libraries, ARM64 PE
artifact, loadability, native capture/encoding and cleanup remain **unverified**.
Portable subprocess tests really launch/kill/reap owned children, but their
payloads are unit fixtures, not native COM/MF responses. Parser/conversion/state
fixtures likewise do not prove any Windows device capability.

## Next explicit Windows ARM64 validation — NOT RUN HERE

Use an approved ordinary-user Windows ARM64 environment with already-available
Rust 1.96.0 ARM64 target, Windows SDK and MSVC linker. Do not install tools, elevate,
relax management policy or accept licenses as part of this probe.

From the repository root in PowerShell:

```powershell
$env:CARGO_TARGET_DIR = Join-Path (Get-Location) 'target\windows-probe'
cargo +1.96.0 build --manifest-path crates/union-host-windows/Cargo.toml --release --target aarch64-pc-windows-msvc --locked
$exe = Join-Path $env:CARGO_TARGET_DIR 'aarch64-pc-windows-msvc\release\union-host.exe'
# If Python is already available; this verifies headers, not loadability:
py -3 scripts/verify_pe_arm64.py $exe
& $exe --inventory-only --json
$LASTEXITCODE
# Explicit capture consent ONLY after preparing a non-sensitive test monitor:
& $exe --probe --seconds 10 --monitor-index 0 --json
$LASTEXITCODE
```

Retain the original JSON and exit status; review device name/hardware URL/CLSID
before sharing externally. A full-probe exit 0 must match all above counters and
stages, not just activation or a nonzero raw byte count. Native cases still needed:
positive/no/failed hardware MFT; absent optional activation attributes; capture
refusal/no frame/monitor removal; unsupported dimensions; slow staging map/device
loss; async event/type/sample errors; no output, invalid framing, drain timeout;
cleanup failures; Windows child timeout/reap. None ran on this Mac.

Even an eventual Windows framing-probe success is **not** proof of Mac hardware
decode, Windows encoder interoperability with VideoToolbox, visual/text fidelity,
closed-lid behavior, runtime footprint or the Phase A product gates.

## Authoritative API references consulted

- [Asynchronous MFTs](https://learn.microsoft.com/en-us/windows/win32/medfound/asynchronous-mfts)
  — runtime attributes/unlock, event accounting, drain/flush, required shutdown.
- [H.264 encoder](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-encoder)
  — output-before-input types, profile/bitrate and sequence header; hardware codec
  behavior must still be observed on the actual device.
- [GetEvent](https://learn.microsoft.com/en-us/windows/win32/api/mfobjects/nf-mfobjects-imfmediaeventgenerator-getevent)
  — NO_WAIT and the exact no-events error.
- [Output stream info](https://learn.microsoft.com/en-us/windows/win32/api/mftransform/ns-mftransform-mft_output_stream_info),
  [input stream info](https://learn.microsoft.com/en-us/windows/win32/api/mftransform/ns-mftransform-mft_input_stream_info),
  [aligned buffer allocator](https://learn.microsoft.com/en-us/windows/win32/api/mfapi/nf-mfapi-mfcreatealignedmemorybuffer)
  — buffer size/alignment and allocation ownership.
- [D3D11 Map](https://learn.microsoft.com/en-us/windows/win32/api/d3d11/nf-d3d11-id3d11devicecontext-map)
  — READ/DO_NOT_WAIT, busy and device-removed errors.

## Spec-review bounds repair — macOS portable / cross-target evidence only

Only `src/codec.rs` and `src/windows_encode.rs` in the Windows package changed
for this repair, with this appended validation note. Changes remain unstaged;
no commit, executable link attempt, Windows execution or hardware observation was
made. The initial package baseline passed **24 unit + 5 CLI tests**.

- A shared `MAX_CONFIG_BYTES` (65,536 bytes) and checked aggregate validator now
  cover configuration parsing, in-band Annex B/AVCC parameter sets and updates
  combining retained and incoming SPS/PPS groups. In-band sizes are validated
  while NALs are still borrowed, before any parameter-set payload is copied.
  Updates validate both proposed groups before changing either group; the
  existing nonempty-group replacement policy and AVCC length size are preserved.
- Before `ConvertToContiguousBuffer`, the native helper now validates
  `GetBufferCount` (**1–1,024**, before calling `GetTotalLength` or enumerating),
  bounded nonzero advertised total, every indexed buffer's `GetCurrentLength`,
  checked aggregate length and agreement with the advertised total/count.
  The cap remains **32 MiB**. Empty component buffers are permitted only within
  a nonempty valid payload. Preflight takes no locks or payload copies; indexed
  COM references drop on each iteration/error. Existing post-Lock pointer,
  current/max-length, cap and Unlock handling remain, with an added check that
  the locked length equals the preflight length. Native cleanup is source-reviewed
  and cross-type-checked here, not runtime-verified.
- Cached `windows-0.61.3/src/Windows/Win32/Media/MediaFoundation/mod.rs` declarations
  were inspected: `IMFSample::GetBufferCount`/`GetTotalLength` return `Result<u32>`;
  `GetBufferByIndex(u32)` returns an owned `Result<IMFMediaBuffer>`;
  `IMFMediaBuffer::GetCurrentLength` returns `Result<u32>`.
- All added data fixtures are **parser/length-decision fixtures only**, not
  decodable-video, hardware or successful-MFT observations. Coverage includes
  exact/over 64 KiB in both layouts, the 65,551-byte reviewer Annex B input,
  many small sets, single-fragment overflow, retained-group plus new-group
  combinations and failure atomicity; output lengths cover byte/count boundaries,
  advertised-total disagreement, sum limits, overflow-sized lengths/counts,
  too few/many buffers and zero-payload policy.

Every Cargo command below used installed `+1.96.0`,
`CARGO_TARGET_DIR=target/windows-probe` and `CARGO_NET_OFFLINE=true`.
Command prefix: `cargo +1.96.0`; manifest argument:
`--manifest-path crates/union-host-windows/Cargo.toml`.

In the table, `…` expands to the manifest argument above, in the shown position.

| Actual command after `cargo +1.96.0` | Actual result |
| --- | --- |
| `test … --locked codec::tests::inband_parameter_sets` before repair | **Exit 101 RED: 0 passed, 3 failed**, including the exact reviewer input accepted by the old parser |
| `test … --locked codec::tests::output_preflight` before repair | **Exit 101 compile RED:** missing `EncodedSamplePreflight` and `update_parameter_sets` (E0433/E0599); not a native allocation/coalescing reproduction |
| `test … --locked codec::tests::inband_parameter_sets` after repair | **Exit 0: 3 passed** |
| `test … --locked codec::tests::configuration_merge` after repair | **Exit 0: 2 passed** |
| `test … --locked codec::tests::output_preflight` after repair | **Exit 0: 5 passed** |
| `test … --locked` | **Exit 0: 34 unit + 5 CLI passed**, 0 failed/ignored; original 29 plus 10 new tests |
| `clippy … --all-targets --locked -- -D warnings` | **Exit 0**, Mac target |
| `check … --target aarch64-pc-windows-msvc --all-targets --locked` | **Exit 0**, Windows ARM64 metadata/type-check only |
| `clippy … --target aarch64-pc-windows-msvc --all-targets --locked -- -D warnings` | **Exit 0**, Windows ARM64 source targets only |
| `fmt … -- --check` | **Exit 0** |

The first implementation passed focused and final gates; no compile-fix cycle
was needed. `rustfmt +1.96.0 --edition 2024` formatted only the two owned Rust
files before the final gates. Full command strings, outputs and exit statuses
are retained locally in `target/windows-probe/windows-bounds-validation.json`.
Actual native coalescing, buffer-lock/COM cleanup, capture and encoding were
**NOT RUN on this Mac**. This fix workstream did not produce an executable.
The host build via Microsoft `link.exe` remains unavailable on this Mac; the
separate [LLD ARM64 cross-build](windows-cross-build.md) documents the alternative.

Constraint incident: initial toolchain discovery mistakenly ran
`rustup target list --installed --toolchain 1.96`, causing rustup to download
1.96.1. This was outside the requested no-network boundary; no repository source
was changed by it. All validation thereafter explicitly used already-installed
1.96.0 and offline Cargo. No Windows device was contacted.

## Quality-review repairs

- Public probe modes always launch a supervised worker. The worker requires its
  private argv marker, a valid public mode, and an exact prelude and EOF on the
  parent's stdin pipe. The inherited environment is not used to select the
  worker path. This prevents accidental activation, not deliberate local
  impersonation. Failed handoff uses the same bounded kill/reap path as timeout.
- After mapping, the probe exposes only the active initialized bytes of each
  BGRA row; pitch is used only to compute offsets. The RAII guard unmaps even if
  layout or conversion validation fails. No second BGRA frame is allocated.
- Both capture-session and frame-pool close calls are attempted. Readback and
  encoding are skipped unless both succeed and the capture resources have been
  released. A no-frame deadline retains the diagnostic reason
  `capture_deadline_without_frame` rather than the generic `capture_error`.
- The encoder retains `IMFShutdown` before requesting `ShutdownObject` and
  polls `INITIATED` for up to 250 ms. Only `COMPLETED` verifies shutdown; the
  parent watchdog remains responsible for blocking native calls. Failure is
  reported as unverified cleanup, not as a successful probe.

Portable process/decision regressions and an ARM64 cross-build cover these
changes, not live D3D11, WGC or Media Foundation behavior. See the [cross-build
report](windows-cross-build.md) for executable provenance and gate status.
