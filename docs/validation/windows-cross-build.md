# Build the Windows ARM64 probe on the Mac

## Result: linked; not executed on Windows

The Mac successfully cross-linked a release build from a frozen snapshot of the staged Windows probe, while native-source fixes were still under review. This is a **toolchain smoke test**, not the binary to run on the managed device. Nothing was copied to or installed on the Surface.

| Check | Observed result |
|---|---|
| `brew list --versions llvm lld xwin` | `llvm 23.1.7_1`, `lld 23.1.7`, `xwin 0.10.0` |
| `rustup target list --toolchain 1.96.0 --installed` | `aarch64-pc-windows-msvc` present |
| `xwin ... splat` | Exit 0; ARM64 Microsoft SDK and CRT under `target/xwin-sysroot` |
| Locked offline release link with `lld-link` | Exit 0 |
| `file` and Homebrew `llvm-readobj --file-headers --coff-imports` | PE32+ console executable, COFF-ARM64, machine `0xAA64`; imports only Windows system DLLs/API sets |

- Smoke artifact: `target/windows-cross-smoke/aarch64-pc-windows-msvc/release/union-host.exe` (657,920 bytes).
- Smoke SHA-256: `8c31900f94ff113cc54ed940c4028f7b3c0e45874255c4ff9282b640b97785e5`.
- Build inputs were the staged `crates/union-host-windows/` files, including its `Cargo.lock`, copied with `git checkout-index`. The build did not read the concurrently edited Windows source.

`llvm` was already installed. Homebrew installed `lld` and `xwin`; no Cargo subcommand or custom Homebrew tap was needed. Xwin downloads/repackages Microsoft build inputs; LLD links the executable. Rust, LLVM, SDK headers and import libraries are **not** deployment requirements. The smoke artifact is unsigned; the PE checks cannot establish loadability, allowlisting or native behavior.

## Bounds-fixed candidate — linked, withheld after quality review

- Candidate: `target/windows-arm64/aarch64-pc-windows-msvc/release/union-host.exe`, 662,016 bytes, SHA-256 `251e9582dc3cacec0f825863a718415b3a59835a944177fd8bac1b78ba62b1dc`.
- Source snapshot matched the staged Windows crate before and after the link. `git ls-files --stage -- crates/union-host-windows` SHA-256: `0da9327a7ea13c6560af3d8824ffd3d950eb16a811baa6648216125a0498a3b9`.
- Parent saw all 39 portable unit/CLI tests pass, exit 0 from fmt, Mac and ARM64-target Clippy and ARM64 type-checking, and exit 0 from the locked offline release build and PE header checker. LLVM confirmed `0xAA64` and Windows system imports only. Full output: `target/probes/parent-windows-bounds-cross-check-v1.json`.
- This candidate has not been run on Windows and is not for deployment. Quality review identified defects in mapped-row handling, watchdog handoff, shutdown and diagnostics. Rebuild and re-verify from the corrected, approved source before work-device testing.

## Reviewed inventory probe — ready for the first native test

- Candidate: `target/windows-arm64-v2/aarch64-pc-windows-msvc/release/union-host.exe`, 675,328 bytes, SHA-256 `03387ab63476e140d71bcf77f1e193e1eba5316d0e9995ce322f22968a49eacd`.
- The crate matched the index before and after the link. `git ls-files --stage -- crates/union-host-windows` SHA-256: `739ca0a1db5a4e78e9dd49e8dbb2e9ebe3a4e2ecf23171d7310a418a0ede3e27`.
- Parent saw 43 unit and 8 CLI tests pass. Fmt, Mac/ARM64 Clippy, ARM64 check and locked offline release build exited 0. The Python verifier and LLVM each identified the actual PE as ARM64 (`0xAA64`); LLVM showed only Windows system DLL/API-set imports. Full results: `target/probes/parent-windows-quality-repair-cross-check-v2.json`.
- Independent quality re-review passed against that source fingerprint. The source was committed as `94c6fe3`; the executable was re-hashed and checked as PE32+ ARM64 before commit. The executable is unsigned. The [Surface inventory](gate-a.md#surface-inventory--passed-user-reported-execution) has since passed without desktop capture.

If work-device policy permits testing, copy only this executable through an
approved channel. In ordinary PowerShell, from the destination directory:

```powershell
if ((Get-FileHash -LiteralPath .\union-host.exe -Algorithm SHA256).Hash -ne '03387ab63476e140d71bcf77f1e193e1eba5316d0e9995ce322f22968a49eacd') { throw 'Probe SHA-256 mismatch' }; & .\union-host.exe --inventory-only --json; "exit=$LASTEXITCODE"
```

This opens neither a capture session nor a network listener. An exit 0 with an
empty hardware encoder list is possible and is not encoder proof. Share the
architecture, runtime, inventory and shutdown stages, encoder names/count and
exit code; omit hardware URLs/device identifiers. If policy blocks execution,
stop at that result; do not override the block. The `--probe` capture test is a
separate step after inventory.

## Next test: one frame with the lid open

If policy permits capture, leave the lid open and show only non-sensitive test
content on the primary display. Run the same reviewed executable in ordinary
PowerShell from its containing folder:

```powershell
& .\union-host.exe --probe --seconds 10 --json; "exit=$LASTEXITCODE"
```

`--seconds 10` bounds the capture wait, not the whole process. This reads one
frame into memory for the hardware-encoder test and does not save or transmit
pixels or video. Success requires `exit=0`, successful capture and encoding,
nonzero `validated_h264_samples`, completed drain and no `cleanup_errors`.
Return the exit code and `capture`, `encoding`, `validated_h264_samples`,
`stop_reason` and `cleanup_errors`; omit hardware URLs/device identifiers.

## Reviewed Qualcomm build — repeat the open-lid test

- Candidate: `target/windows-arm64-qcom/aarch64-pc-windows-msvc/release/union-host-qcom.exe`, 675,328 bytes, SHA-256 `65c604223f2478a95591e0e95862367e9bb9ea9c276718039ccf3986379b9a19`.
- Linked with pinned Rust 1.96.0 and LLD; both PE checkers confirmed ARM64 (`0xAA64`), and LLVM showed only Windows system imports. The source diff matched before and after the link. Evidence: `target/probes/qcom-need-input-cross-check-v1.json`.
- This build addresses the [Surface's missing input stream ID](gate-a.md#surface-open-lid-probe--capture-passed-input-submission-blocked). Independent spec and quality review passed, and the source is committed as `d303325`. The artifact was verified again after review. The [open-lid re-test](gate-a.md#surface-open-lid-qualcomm-re-test--passed-user-reported-execution) has since passed on the Surface.

If work-device policy permits testing, copy `union-host-qcom.exe` through an
approved channel alongside (not over) the old binary. With the lid open and
only non-sensitive content on the primary display, run from that folder:

```powershell
if ((Get-FileHash -LiteralPath .\union-host-qcom.exe -Algorithm SHA256).Hash -ne '65c604223f2478a95591e0e95862367e9bb9ea9c276718039ccf3986379b9a19') { throw 'Probe SHA-256 mismatch' }; & .\union-host-qcom.exe --probe --seconds 10 --json; "exit=$LASTEXITCODE"
```

The probe should accept one input, validate real H.264 VCL output with SPS/PPS,
finish draining and exit 0 without cleanup errors. Report the JSON and exit
code, omitting hardware URLs/device identifiers.

## Closed-lid one-frame test (passed on the Surface)

Recorded result: `exit=0 start_s=12.0046435 end_s=12.9019482`, with one validated
H.264 sample and no cleanup errors. See [Gate A](gate-a.md) for scope and
evidence. The procedure below is retained for reproducing this result.

Use the same `union-host-qcom.exe`. Connect AC power and keep the existing power
and display configuration; do not install drivers or change policy. If capture
is approved, show only non-sensitive content on any potentially active display.
Run the command below and, when prompted, shut the lid immediately. **Keep the
lid shut for at least 45 seconds** before reopening to collect the output.

```powershell
$t=[DateTimeOffset]::UtcNow; 'Close the lid now; keep it closed for 45 seconds.'; Start-Sleep -Seconds 12; $s=[DateTimeOffset]::UtcNow; if (($s-$t).TotalSeconds -gt 16) { 'INCONCLUSIVE: delayed start; probe not run' } else { & .\union-host-qcom.exe --probe --seconds 10 --json; $c=$LASTEXITCODE; $e=([DateTimeOffset]::UtcNow-$t).TotalSeconds; "exit=$c start_s=$(($s-$t).TotalSeconds) end_s=$e"; if ($e -ge 45) { 'INCONCLUSIVE: completed outside the closed-lid window' } }
```

Return the timing/exit line and `capture`, `encoding`, `validated_h264_samples`
and `stop_reason`, or the `INCONCLUSIVE` line. The delay and UTC wall clock
checks distinguish a probe that completed during the reported lid-closed
interval from one that resumed too late. In the closed window, only the usual
one-frame hardware success qualifies; a delay after reopening, no active
display, or asleep/locked host is not success. This is not a streaming test.

## Synthetic-only interoperability build — withheld after spec review

- Candidate: `target/windows-arm64-fixture/aarch64-pc-windows-msvc/release/union-host-fixture.exe`, 745,472 bytes, SHA-256 `fa33881c875ad718be1a4852518debce1dc78a03bdb85f99ca64c5d67874b351`.
- The crate matched the index before and after the link. `git ls-files --stage -- crates/union-host-windows` SHA-256: `f8de64478a0d568ec2ff65c1d1acf11368e0fe967a0e17dac85b708d14374a5b`.
- Parent verified 56 unit and 10 CLI tests, fmt, strict Mac/Windows ARM64 Clippy and ARM64 check. LLD linked the offline release; both PE validators verified `0xAA64`, and LLVM reported Windows system imports only. Exact results: `target/probes/parent-windows-fixture-check-v1.json`.
- The separate synthetic mode generates the 1920×1080 text card in memory. It does not open a capture session. The ordinary capture mode has no file export. This candidate is not for handoff: spec review requires file creation through the verified directory handle and rejection of non-pipe worker output before encoding. Rebuild and re-review after those fixes. Native export and Mac acceptance are unverified.

## Synthetic exporter v2 — ready for the Surface test

- Candidate: `target/windows-arm64-fixture-v2/aarch64-pc-windows-msvc/release/union-host-fixture-v2.exe`, 756,224 bytes, SHA-256 `6e7ce3caf3d9e4dbd53d2aeeb77d0b8622e56148559a188409104ad85bcf6810`.
- The crate matched the index before and after the link. Windows crate index SHA-256: `e42b7fbb614d65c9363fd074c723ead7e5646f6edc217a886c1c6b4b25ba8092`.
- The destination now verifies the opened local Windows volume, walks non-reparse directories by handle, and creates the new file relative to the verified parent handle. The synthetic worker rejects non-pipe stdout before encoding. No runtime network path or captured-pixel export was added.
- Parent verified 59 unit and 11 CLI tests, fmt, strict Mac/Windows ARM64 Clippy and ARM64 all-targets check, then linked with LLD and verified both PE checkers and the actual Windows system imports. Exact results: `target/probes/parent-windows-fixture-check-v2.json`. Windows-only file operations are type-checked, not run; this is not yet a Surface export pass.
- Independent spec and quality re-review passed against the same source fingerprint. Source committed as `fd57f8a`; the executable's hash and ARM64 headers were verified again at handoff.
- The Surface subsequently reported a [successful synthetic-only export](gate-a.md#surface-synthetic-text-card-export--passed-user-reported-execution), with capture `not_run` and one validated 72,955-byte sample. The [Mac matched the hash and hardware-decoded that sample](gate-a.md#surface-to-mac-one-frame-hardware-decode--passed).

If work-device policy permits testing, copy `union-host-fixture-v2.exe` to an
approved local folder on the Surface. Run this in PowerShell from that folder;
`union-text-card.h264` must not already exist:

```powershell
if ((Get-FileHash -LiteralPath .\union-host-fixture-v2.exe -Algorithm SHA256 -ErrorAction Stop).Hash -ne '6e7ce3caf3d9e4dbd53d2aeeb77d0b8622e56148559a188409104ad85bcf6810') { throw 'Probe SHA-256 mismatch' }; & .\union-host-fixture-v2.exe --synthetic-fixture union-text-card.h264 --json; $code=$LASTEXITCODE; "exit=$code"; if ($code -eq 0) { "fixture_sha256=$((Get-FileHash -LiteralPath .\union-text-card.h264 -Algorithm SHA256 -ErrorAction Stop).Hash)" }
```

Expect `exit=0`, capture `not_run`, one validated sample and a successful
`synthetic_fixture` stage. Return the JSON (omit hardware URLs), exit code
and fixture hash. If successful, transfer only the generated `.h264` file to
the Mac through the approved channel so the same bytes can be tested. If the
binary or destination is rejected, report the error rather than changing
protections. No desktop capture, permission change or lid test is needed.

## Rebuild from reviewed source

Run from the root of the reviewed checkout. Only install/download prerequisites if absent and authorized. The Microsoft SDK/CRT terms apply to the `xwin` download; `--accept-license` below is for an already-approved setup, not an unattended default.

```sh
brew install llvm lld xwin
rustup target add --toolchain 1.96.0 aarch64-pc-windows-msvc
xwin --accept-license --arch aarch64 --cache-dir target/xwin-cache --http-retry 2 --timeout 120s splat --output target/xwin-sysroot
```

In this checkout's shell (its path has no spaces):

```sh
sdk="$PWD/target/xwin-sysroot"
CARGO_TARGET_DIR="$PWD/target/windows-arm64" \
CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_LINKER="$(brew --prefix lld)/bin/lld-link" \
CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS="-Lnative=$sdk/crt/lib/aarch64 -Lnative=$sdk/sdk/lib/ucrt/aarch64 -Lnative=$sdk/sdk/lib/um/aarch64 -Ctarget-feature=+crt-static" \
cargo +1.96.0 build --locked --release --target aarch64-pc-windows-msvc --manifest-path crates/union-host-windows/Cargo.toml
```

The smoke test used the same target, flags and lockfile, with `--offline`, `CARGO_TARGET_DIR=target/windows-cross-smoke` and the manifest in the staged snapshot. Omit `--offline` for a cold Cargo cache. No global Cargo/shell configuration is required.

```sh
exe=target/windows-arm64/aarch64-pc-windows-msvc/release/union-host.exe
file "$exe"
"$(brew --prefix llvm)/bin/llvm-readobj" --file-headers --coff-imports "$exe"
shasum -a 256 "$exe"
```

Expect machine `IMAGE_FILE_MACHINE_ARM64 (0xAA64)` and no non-system DLLs. Record the SHA-256 for the exact artifact offered for testing. Do not copy SDK/CRT inputs, intermediate files or the staged smoke artifact to Windows. The first permitted execution of a reviewed build should be `--inventory-only --json`; it does not capture. Capture is a separate, explicitly authorized `--probe` run. Neither cross-linking nor inventory proves real encoding or closed-lid operation.
