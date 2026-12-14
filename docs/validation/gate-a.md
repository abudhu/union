# Gate A — native capability checkpoint

## Verdict: NOT PASSED

The Mac hardware-decode path has real local execution evidence. Windows hardware encoding, Windows→Mac compatibility, small-font fidelity and closed-lid capture are not yet proved. Phase B must not start on the strength of the portable tests or the Mac synthetic fixture.

## Parent verification completed

These checks were rerun by the parent after the initial implementation workers returned, rather than accepted from their summaries.

| Check | Actual result | Evidence |
|---|---|---|
| `union-core` package tests | 30 passed; zero failed/ignored | `target/probes/parent-initial-check.json` |
| `union-core` strict Clippy and workspace formatting | exit 0 | Same receipt |
| Mac package tests | 13 passed; zero failed/ignored | Same receipt |
| Mac strict Clippy and formatting | exit 0 | Same receipt |
| PE parser synthetic unit fixtures | 11 tests passed | Same receipt; not a linked Windows artifact |
| Windows probe portable unit and executable CLI tests | 24 unit + 5 CLI tests passed; zero failed/ignored | `target/probes/parent-windows-check.json` |
| Windows ARM64 pinned-toolchain check and strict Clippy | exit 0; source/type checking only, not linking or execution | Same receipt |
| Windows ARM64 staged-snapshot release link | exit 0; PE32+ console executable, machine `0xAA64`, Windows system imports only | [Cross-build smoke result](windows-cross-build.md) |
| Windows bounds-fixed source recheck and candidate link | 39 tests passed; pinned ARM64 check, Clippy and release link exit 0; PE header `0xAA64` | `target/probes/parent-windows-bounds-cross-check-v1.json` and [build report](windows-cross-build.md) |
| Windows post-quality-repair recheck and candidate link | 51 tests passed; fmt, pinned checks/Clippy and release link exit 0; both validators saw ARM64, no non-system imports | `target/probes/parent-windows-quality-repair-cross-check-v2.json` |
| Windows probe invoked on macOS | exit 2, architecture unsupported, all native counters zero | Same receipt |
| Native Mac headless decode | exit 0; 90 submitted, 90 decoded, hardware required and hardware-in-use verified | `target/probes/parent-native-check.json` |
| Native Mac own-window probe | exit 0; 90 decoded, 90 actual renderer enqueues, renderer status Rendering | Same receipt |
| Native invalid/truncated fixture | exit 1; rejected before a decoder session | Same receipt |

Both successful parent native runs had matching 90 owned image retains/releases, no callback errors/panics/overflow/late callbacks, and quiescent decoder shutdown. Renderer output was observed by polling its own displayed buffer; those observations are not a count of distinct displayed frames or proof of physical display timing.

The parent inspected the Rust/SDK bridge wiring, checked the actual executable and fixture hashes, and read its dynamic library list. The executable is a native arm64 Mach-O and links Apple system frameworks/libraries only; FFmpeg is not a runtime dependency.

After the Mac exception-cleanup and PE bounds fixes, the parent independently reran the Mac package gates (14 tests, including 10 isolated native fault cases in one test), 17 PE parser tests, and the repaired parser against the actual Windows smoke executable (`0xAA64`). The rebuilt Mac probe again decoded 90/90 with hardware required and verified, enqueued 90/90 in the own-window run, and shut down with balanced retains/releases and zero callback errors. The invalid fixture exited 1. The updated Mac artifact hash is `aaf5cb22091258b03182ffc48f25d8a20b82efcfa4bf036045b26f0983ca406b`; exact results are in `target/probes/parent-native-exception-recheck-v1.json`. The earlier hash below is retained for the original receipt.

Parent-tested executable SHA-256:

```text
51965cee0f193145c0ba1ad7e72c36a9d03347ace6acd8c49329df5a2e82efa0
```

Parent-tested development fixture SHA-256:

```text
160dbb9bf35e0e2e04d9e6cf37c5ff78a12df425321d1734cab651e1406e2e7b
```

Input provenance is `LOCAL_MAC_SYNTHETIC`, at 640×360/30 fps. This is not the final 1080p/60 performance workload and not Windows interoperability evidence. Fixture generation/provenance and the initial worker's runs are separately described in `phase-a-macos.md`.

## Surface inventory — passed (user-reported execution)

Amit ran `union-host.exe --inventory-only --json` on the Surface and returned
schema v1 JSON with `exit=0` and `elapsed_ms=66`. The process was `aarch64` and
`GetNativeSystemInfo` confirmed ARM64. COM/MF startup, hardware encoder
enumeration and shutdown all succeeded. The one NV12-to-H.264 hardware
transform listed was `QCOM Hardware Encoder - H264`, with an async activation
attribute and no attribute or cleanup errors. Capture and encoding both
reported `not_run`; all frame/sample counters were zero. This confirms native
load and inventory on the Surface, not encoder activation or actual encoding.

## Surface open-lid probe — capture passed; input submission blocked

User-reported `union-host.exe --probe --seconds 10 --json`, exit **1** (359 ms):
the Surface selected the primary monitor, captured one 2496×1664 BGRA frame,
observed GPU copy completion, closed the frame, converted it to NV12 and
activated the async Qualcomm hardware encoder. Shutdown succeeded with no
cleanup errors. The first `METransformNeedInput` lacked
`MF_EVENT_MFT_INPUT_STREAM_ID` (`MF_E_ATTRIBUTENOTFOUND`, `0xC00D36E6`). The
probe stopped before `ProcessInput`: no sample submitted and no H.264 output.

[Microsoft documents that attribute as required](https://learn.microsoft.com/en-us/windows/win32/medfound/metransformneedinput).
The compatibility candidate accepts only this exact absence from the observed
Qualcomm H.264 transform with one verified input and continues to use its
negotiated ID. Wrong explicit IDs and all other lookup errors still fail. The
capture, hardware-only selection, output validation and teardown checks do not
change. Three portable regressions went from two pass / one fail (exit 101) to
three pass; 54 package tests, fmt, strict Clippy, pinned ARM64 type-checking and
the ARM64 release link passed.

## Surface open-lid Qualcomm re-test — passed (user-reported execution)

Amit ran `union-host-qcom.exe --probe --seconds 10 --json`, source `d303325`,
and returned exit **0**, elapsed 375 ms. The Surface captured, copied and
released one 2496×1664 BGRA frame and observed GPU copy completion. The
probe-only CPU staging path converted it to NV12 and the Qualcomm async
hardware encoder accepted one input and returned one validated 359,350-byte
Annex B H.264 sample (NAL types `[9,7,8,5]`; SPS/PPS lengths 28 and 4 bytes).
Drain completed and cleanup returned no errors. This is native hardware
encoding of a single captured frame; it is not a throughput, latency,
zero-copy, or independent decoder validation. No video bytes were exported.

## Surface closed-lid Qualcomm probe — passed (user-reported execution)

Amit returned `exit=0 start_s=12.0046435 end_s=12.9019482` from the 45-second
closed-lid procedure. The probe both started and finished within the reported
lid-closed interval; there was no delayed-start or out-of-window marker. Lid
position is from the test procedure, not a sensor read by the probe. Windows
reported an active primary display at 2496×1664, with one frame received,
copied, GPU-completed and released. The Qualcomm transform accepted one input
and returned one validated 283,276-byte Annex B H.264 sample (NAL types
`[9,7,8,5]`, 28-byte SPS, 4-byte PPS). Drain and shutdown succeeded with no
cleanup errors. This proves one captured and hardware-encoded frame for the
tested setup, not sustained closed-lid streaming or long-term wake behavior.

## Known incomplete work

- The Windows hardware H.264 path is proved for one frame each open- and closed-lid with PROBE-ONLY CPU BGRA-to-NV12 staging. Sustained hardware encode, a GPU-resident path and streaming performance remain unverified.
- The pinned Rust 1.96.0 Windows target now links on the Mac using Homebrew LLD and an ARM64 SDK/CRT sysroot provisioned by Homebrew xwin. The pre-fix smoke artifact and bounds-fixed candidate are kept separate. Neither has been supplied to or run on the Surface.
- The Mac probe currently uses a provisional, SDK-compiled Objective-C boundary instead of the planned objc2 bindings. Its JSON declares that difference. This local validation prototype is not a claim that the full Rust-binding implementation is complete.
- Portable A1–A4 passed independent specification and quality review and were committed as `cea15d4`. The bounded Mac prototype and ARM64 PE validator passed specification review, parent re-verification, and independent quality re-review and were committed as `c524435`; this is not full A6 acceptance. Windows source was first committed as `94c6fe3`; the reviewed Qualcomm repair was committed as `d303325` and run on the Surface.
- Code-text fidelity, decoding actual Windows-encoded frames on the Mac, sustained closed-lid operation, and two-device interaction remain unverified.

No work-PC security, firewall, power or display settings were changed. No work clipboard, input injection, desktop screenshot or cross-device data transfer was used for the parent checks.

**Next gate:** Generate a non-work text-card frame in memory, encode it on the
Surface and use those exact bytes to test Mac hardware decoding and inspect
text clarity. The [reviewed synthetic-only build](windows-cross-build.md#synthetic-exporter-v2--ready-for-the-surface-test) cross-links for ARM64 and passed 70 local tests and independent spec/quality re-review; source `fd57f8a`. Native fixture export, Windows-to-Mac decode and text fidelity remain pending. The capture probe does not save desktop pixels. Do not start Phase B until the remaining Gate A checks are evidenced.
