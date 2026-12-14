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

## Known incomplete work

- Windows probe source now includes a one-captured-frame hardware H.264 transform path: activation, media types, async event handling, real-output framing validation and shutdown. Its PROBE-ONLY CPU BGRA-to-NV12 staging conversion is explicit. Parent reproduced the 29 portable unit/CLI tests and the pinned Rust 1.96.0 ARM64 Windows check/strict Clippy. None of that establishes actual Windows encoder output, zero-copy input or streaming performance.
- The pinned Rust 1.96.0 Windows target now links on the Mac using Homebrew LLD and an ARM64 SDK/CRT sysroot provisioned by Homebrew xwin. The pre-fix smoke artifact and bounds-fixed candidate are kept separate. Neither has been supplied to or run on the Surface.
- The Mac probe currently uses a provisional, SDK-compiled Objective-C boundary instead of the planned objc2 bindings. Its JSON declares that difference. This local validation prototype is not a claim that the full Rust-binding implementation is complete.
- Portable A1–A4 passed independent specification and quality review and were committed as `cea15d4`. The bounded Mac prototype and ARM64 PE validator passed specification review, parent re-verification, and independent quality re-review and were committed as `c524435`; this is not full A6 acceptance. The Windows bounds and quality repairs passed independent review and 51 portable unit/CLI tests; source committed as `94c6fe3`. Only the hash-verified `windows-arm64-v2` build is prepared for the first native inventory. Neither candidate has been run on Windows.
- Actual Windows ARM64 execution, captured-frame encoding, code-text fidelity, Windows-host fixture decode, closed-lid operation, and two-device interaction remain unverified.

No work-PC security, firewall, power or display settings were changed. No work clipboard, input injection, desktop screenshot or cross-device data transfer was used for the parent checks.

**Next gate:** [Run the hash-checked inventory command on the Surface](windows-cross-build.md#reviewed-inventory-probe--ready-for-the-first-native-test), if policy allows. It does not activate a transform or capture any desktop pixels. Advance to explicit capture only after seeing the native inventory result.
