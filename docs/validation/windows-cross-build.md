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
- Independent quality re-review passed against that source fingerprint. The source was committed as `94c6fe3`; the executable was re-hashed and checked as PE32+ ARM64 before commit. The executable is unsigned and has not run on Windows.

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
