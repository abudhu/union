# Phase B1 — explicit pairing on loopback

**Result: PASS on macOS loopback.** The enrolled client and host completed a
mutually authenticated QUIC/TLS 1.3 handshake with ALPN `union/1` and exchanged
an application marker. The library's `PairedListener` owns the endpoint, binds
only `127.0.0.1:0`, and returns a connection only after client authentication.
The raw server configuration is private. The import format carries only public
certificate bytes; enrollment requires an explicitly confirmed SHA-256 pin.

The tests reject an unpaired client, a wrong host name, a missing client
certificate, a changed or expired certificate, an incorrect TLS signature,
and incorrect ALPN. Rejection tests check TLS alerts, not a timeout. Additional
checks cover no resumption or 0-RTT, peer-file bounds, fingerprint confirmation
and closed-listener behavior. Tests use disposable identities, not stored keys.

## Commands and observed results

Run from the checkout root with the pinned Rust toolchain and a populated Cargo
cache. The following ran on the Mac; each exited 0:

```sh
export CARGO_TARGET_DIR=target/phase-b1-parent
cargo +1.96.0 fmt --all -- --check
cargo +1.96.0 test --offline --locked --workspace
cargo +1.96.0 clippy --offline --locked --workspace --all-targets -- -D warnings
```

Workspace test result: 30 core, 3 transport unit, 12 pairing integration and
1 compile-fail privacy doctest passed. Independent spec and quality reviews
passed against the same staged source. The review and all-target check covered
Quinn 0.11.12 and rustls 0.23.49 with ring as the only crypto provider.

Windows ARM64 cross-type-check also exited 0 on the Mac with the existing
Homebrew LLVM and `xwin` SDK headers. This did not link or run a Windows binary:

```sh
llvm="$(brew --prefix llvm)/bin"
sdk="$PWD/target/xwin-sysroot"
export CC_aarch64_pc_windows_msvc="$llvm/clang"
export AR_aarch64_pc_windows_msvc="$llvm/llvm-ar"
export CFLAGS_aarch64_pc_windows_msvc="-isystem $sdk/crt/include -isystem $sdk/sdk/include/ucrt -isystem $sdk/sdk/include/shared -isystem $sdk/sdk/include/um"
export CARGO_TARGET_DIR=target/phase-b1-parent-cross
cargo +1.96.0 check --offline --locked --target aarch64-pc-windows-msvc -p union-net --all-targets
```

The parent receipt is `target/probes/phase-b1-parent-gates-v2.json`. Commit
`cc2a95c` was verified to match the reviewed code diff (root `Cargo.toml`,
`Cargo.lock`, and `crates/union-net/`), SHA-256
`fccdf23166e52a6d64ff0de9020fa2c57040236290e9638704feed2cceb0b237` relative to
`759fe51`.

## Limits and obligations for the next slice

- Use a Tokio runtime with I/O and time drivers enabled when binding. Call
  `close`, then await `wait_idle`, before dropping the listener; dropping the
  listener alone is not a shutdown protocol for connections already returned.
- Set explicit limits for pending attempts, handshake time and buffered bytes
  before allowing a non-loopback listener. No LAN listener, session ownership,
  or Surface deployment was exercised here.
- Native Keychain and Credential Manager backends are implemented; actual store
  save/load is unverified and needs a separately authorized native check. The
  Windows `keyring` backend uses `CRED_PERSIST_ENTERPRISE`; roaming depends on
  account policy, and this is not machine-bound storage.
