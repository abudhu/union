# Phase B2 — session ownership and independent streams

**Result: PASS on macOS loopback.** Two explicitly enrolled peers established a
pinned mutual-TLS QUIC connection, negotiated protocol and capabilities, and
opened one application session. The host refused a second session without
replacing the first. The transport remains loopback-only.

## What the tests established

- **Authority:** Wrong versions and instance IDs are rejected; stale generations
  and an acquire acknowledgment arriving after focus leaves do not grant input
  authority. A paused Tokio clock verifies expiry at the 1,000 ms lease deadline.
- **Backpressure:** The test exhausts the bulk stream's receive credit and polls
  the same next write to `Pending`. Four accepted control heartbeats keep the
  lease alive past its original deadline while synthetic video and reverse bulk
  still progress. The write resumes only after the bulk receiver drains data.
- **Rollover and shutdown:** Old lane handles do not block replacement video or
  release replacement slots when dropped. A future video lane waits for the
  exact generation confirmed by ordered control. Cancellation before stream
  allocation permits retry; peer close wakes capacity-bound I/O. Retirement
  clears the lease and drops session-owned I/O before admitting a successor.

The [v1 protocol contract](../protocol-v1.md) records framing and limits. A
loopback isolation test is not a WAN latency measurement, a file-transfer test,
or evidence that native video or input ran.

## Commands and observed results

These commands ran on macOS with Rust 1.96.0 and a populated Cargo cache, and
exited 0:

```sh
export CARGO_TARGET_DIR=target/phase-b2-net-parent
cargo +1.96.0 fmt --all -- --check
cargo +1.96.0 test --offline --locked --workspace
cargo +1.96.0 clippy --offline --locked --workspace --all-targets -- -D warnings
```

The workspace run passed **90 tests and one compile-fail doctest**: 52 core,
7 net unit, 12 pairing, 11 session and 8 backpressure tests. The joined-shutdown
case also passed 32/32 focused reruns; all eight backpressure tests passed four
full reruns. Independent spec and quality/security reviews passed on the same
source diff. The test-only shutdown correction distinguishes the two typed
orderly-close outcomes; a timeout is not a successful shutdown.

Windows ARM64 cross-type-check exited 0 on the Mac using the existing Homebrew
LLVM tools and `xwin` headers. This did not link or execute a Windows binary:

```sh
llvm="$(brew --prefix llvm)/bin"
sdk="$PWD/target/xwin-sysroot"
export CC_aarch64_pc_windows_msvc="$llvm/clang"
export AR_aarch64_pc_windows_msvc="$llvm/llvm-ar"
export CFLAGS_aarch64_pc_windows_msvc="-isystem $sdk/crt/include -isystem $sdk/sdk/include/ucrt -isystem $sdk/sdk/include/shared -isystem $sdk/sdk/include/um"
export CARGO_TARGET_DIR=target/phase-b2-net-parent-cross
cargo +1.96.0 check --offline --locked --target aarch64-pc-windows-msvc -p union-net --all-targets
```

Local receipt: `target/probes/phase-b2-net-parent-gates-v4.json`. The reviewed
code diff (root `Cargo.lock`, `crates/union-core/`, and `crates/union-net/`) was
verified after commit `7fc56d9` to match SHA-256
`134c81a8adfec961ab3370a5a9d4d43c6b38180cea064de4877502d026c76ec0` relative to
`f6dd81b`.

## Not exercised

- No Surface execution, LAN listener, credential-store access, or deployment.
- Data lanes carried synthetic bytes. Native capture/codec/presentation
  integration, input injection, clipboard, and real file transfer did not run.
- B3 must connect the proven native media path and separately measure sustained
  two-device streaming. The B2 16 KiB data-record ceiling is not a complete
  codec framing contract for native access units.
