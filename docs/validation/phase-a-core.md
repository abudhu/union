# Phase A1–A4 portable core validation

## Result and scope

Implemented the portable core only. The final Rust 1.96.0 workspace gates all
returned exit 0: formatting/check, full check, Clippy with warnings denied, and
full tests. **30 tests passed, zero failed**; doc-tests contain no cases.
The root workspace contains only `union-core`; both native packages are explicitly
excluded so concurrent workers can continue building standalone packages.

This worker made no commits, staging operations or pushes and changed no native
sources, README, AGENTS, other workers' documents or OS/security/power settings.
All Cargo build output used ignored `target/core`. The stable alias already
reported 1.96.0; the matching named user-local toolchain was installed with
rustfmt/Clippy to satisfy `rust-toolchain.toml`. This is not a Windows or native
macOS application execution test.

## Final acceptance inventory

- A1: protocol constant is exactly 1; recorded assertion failure with 0 first.
- A2: closed aspect-fit edges, expected (-961,539) center, negative origins,
  portrait, double scale, nonzero view origin, one-pixel source, frame cap,
  i32 endpoint overflow, nonfinite dimensions/points/intermediates, scale
  underflow and floating-point coordinate collapse. Deterministic reference
  probes supplement focused examples.
- A2 boundary findings: dimension sweeps actually exposed two bugs in the first
  divide/multiply aspect-fit implementation: width 15 admitted a point one ULP
  outside the view; width 19 rejected the true left edge. Preserve the limiting
  axis's view dimension and reject out-of-view points explicitly. A later
  extreme finite-size probe exposed `min` hiding an infinite product; raw
  products are now checked before clamping. All corresponding red/green output
  is included below, not inferred from later passing tests.
- A3: typed key/extended/button identity, idempotent press/release, stale IDs,
  exact deadline, missed tick, valid heartbeat renewal, no post-expiry revival,
  retained cleanup after rejected heartbeat/release, manual/expiry drains once,
  independent new lease, time regression and checked overflow. `is_held`
  permits native callers to filter ups for inputs not injected by Union.
- A4: 24-byte BE golden header; exact short/long rejection; version/kind and
  payload caps on receive/send; zero-length rejection; fixed-buffer closed
  postcard control subset; semantic validation, invalid enum/bool/varint and
  truncated/trailing-body rejection; wrong kind/length; sequence exhaustion,
  stale sequence and exact generation/stream-kind validation. Deterministic
  hostile-byte probes exercise both parsers without panic.
- Direct dependencies: only serde (derive, no defaults) and postcard (no
  defaults); the lock resolved serde 1.0.230 and postcard 1.2.0. A live Cargo
  feature-tree inspection showed no serde/postcard allocation feature enabled.
- Source scan found no matches for unsafe blocks, std filesystem/network/process
  use, native/network frameworks, secret assignments, `todo!` or
  `unimplemented!` in the core. `#![forbid(unsafe_code)]` is active. Self-review
  and tool gates are complete; independent review belongs to the parent agent.

## API decisions and limitations

See [protocol-v1](../protocol-v1.md) for the full implemented contract.

- Lease `validate`/`press`/`release`/`heartbeat` require injected monotonic
  `now_ms`, unlike the plan's timer-dependent press API. This prevents a missed
  watchdog tick from authorizing expired input. Errors never discard pending
  native releases; `expire`/`release_all` transfers cleanup once to its caller.
- A serialized native worker must validate immediately before injection, record
  only successful injections using the same timestamp, filter unknown ups and
  retain failed native cleanup for retry. This pure library cannot prove OS
  injection success, serialization or release latency.
- Future host code assigns monotonically increasing, nonzero lease IDs and
  drains an old lease before replacement. Core models one lease at a time; it
  is not the host allocator, connection state machine or session authorizer.
- Header payload limits are 64 KiB for control/file/audio and 4 MiB for video.
  Every kind rejects zero bytes. The currently implemented control vocabulary
  has a stricter 64-byte cap and no dynamic collection/string fields.
- `ReceiveOrder` is a pre-dispatch guard, not authentication. Transport must
  authorize the session and each generation transition; malformed accepted
  bodies close the stream rather than reset sequence history. Send sequence
  exhaustion errors instead of wrapping.
- Manifest pagination (<=48 KiB encoded pages), complete-offer limits (1024
  entries / 1 GiB / depth 32) and validation before authorization are documented
  requirements only, deferred to C4. Pairing/transport, session provisioning,
  full handshake/negotiation, media/file bodies, clipboard, codecs, native
  input and the B/C feature suite remain unimplemented here.
- No failed fix reruns were required: each implementation/regression repair
  reached green on its first subsequent focused execution. Intentional red
  runs below include a compile-red membership-API test; that run executed no
  tests and is not reported as an assertion failure.

## Owned repository deliverables

- `.gitignore`
- `Cargo.toml`
- `Cargo.lock`
- `rust-toolchain.toml`
- `crates/union-core/Cargo.toml`
- `crates/union-core/src/lib.rs`
- `crates/union-core/src/geometry.rs`
- `crates/union-core/src/lease.rs`
- `crates/union-core/src/wire.rs`
- `crates/union-core/tests/geometry.rs`
- `crates/union-core/tests/lease.rs`
- `crates/union-core/tests/wire.rs`
- `crates/union-core/tests/control.rs`
- `crates/union-core/tests/sequence.rs`
- `docs/protocol-v1.md`
- `docs/validation/phase-a-core.md`

## Final suite counts (parsed from Cargo output)

| Suite | Passed | Failed |
| --- | ---: | ---: |
| lib | 1 | 0 |
| control | 6 | 0 |
| geometry | 9 | 0 |
| lease | 8 | 0 |
| sequence | 3 | 0 |
| wire | 3 | 0 |
| doc-tests | 0 | 0 |

## Actual chronological red/green command evidence

The following blocks preserve the returned command output and exit status.
Red blocks correspond to intentionally incomplete implementations or newly
added failing boundary regressions, not to the final working tree. Line numbers
and executable hashes therefore reflect the source at that particular run.
No output was fabricated. Empty formatting output means success with no stdout.

| Run | Exit | Actual result lines |
| --- | ---: | --- |
| A1 RED | 101 | test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |
| A1 GREEN | 0 | test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |
| A2 RED | 101 | test result: FAILED. 1 passed; 4 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |
| A2 GREEN | 0 | test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |
| A3 RED | 101 | test result: FAILED. 1 passed; 6 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |
| A3 GREEN | 0 | test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |
| A4 header RED | 101 | test result: FAILED. 0 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |
| A4 header GREEN | 0 | test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |
| A4 control RED | 101 | test result: FAILED. 0 passed; 5 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |
| A4 control GREEN | 0 | test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |
| A4 ordering RED | 101 | test result: FAILED. 0 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |
| A4 ordering GREEN | 0 | test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |
| A2 boundary regression RED | 101 | test result: FAILED. 6 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s |
| A2 limiting-axis regression RED | 101 | test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 7 filtered out; finished in 0.00s |
| A2 boundary regressions GREEN | 0 | test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s |
| A3 ledger membership RED | 101 | compile error E0599; no tests executed |
| A3 ledger membership GREEN | 0 | test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |
| A4 parser robustness GREEN | 0 | test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |
| FORMAT | 0 | success (no test summary) |
| A2 intermediate-overflow RED | 101 | test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 8 filtered out; finished in 0.00s |
| A2 intermediate-overflow GREEN | 0 | test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s |
| FINAL toolchain | 0 | success (no test summary) |
| FINAL fmt | 0 | success (no test summary) |
| FINAL check | 0 | success (no test summary) |
| FINAL clippy | 0 | success (no test summary) |
| FINAL test | 0 | test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s; test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s; test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s; test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s; test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s; test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s; test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s |

### A1 RED

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core protocol_version_is_one
```

Exit: `101`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.72s
     Running unittests src/lib.rs (target/core/debug/deps/union_core-c83285a7e73ef9f3)

running 1 test
test tests::protocol_version_is_one ... FAILED

failures:

---- tests::protocol_version_is_one stdout ----

thread 'tests::protocol_version_is_one' (14958444) panicked at crates/union-core/src/lib.rs:10:9:
assertion `left == right` failed
  left: 0
 right: 1
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    tests::protocol_version_is_one

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p union-core --lib`
```

### A1 GREEN

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core protocol_version_is_one
```

Exit: `0`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.08s
     Running unittests src/lib.rs (target/core/debug/deps/union_core-c83285a7e73ef9f3)

running 1 test
test tests::protocol_version_is_one ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

### A2 RED

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test geometry
```

Exit: `101`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.13s
     Running tests/geometry.rs (target/core/debug/deps/geometry-bacbc9fd15cbaa9d)

running 5 tests
test degenerate_intermediate_arithmetic_is_rejected ... ok
test centered_landscape_and_closed_corners ... FAILED
test portrait_nonzero_view_origin_and_scale_invariance ... FAILED
test one_pixel_and_frame_dimension_limits ... FAILED
test invalid_rects_points_and_overflowing_monitor_are_rejected ... FAILED

failures:

---- centered_landscape_and_closed_corners stdout ----

thread 'centered_landscape_and_closed_corners' (14959347) panicked at crates/union-core/tests/geometry.rs:8:5:
assertion `left == right` failed
  left: None
 right: Some((-961, 539))
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- portrait_nonzero_view_origin_and_scale_invariance stdout ----

thread 'portrait_nonzero_view_origin_and_scale_invariance' (14959351) panicked at crates/union-core/tests/geometry.rs:23:9:
assertion `left == right` failed
  left: None
 right: Some((-100, -200))

---- one_pixel_and_frame_dimension_limits stdout ----

thread 'one_pixel_and_frame_dimension_limits' (14959350) panicked at crates/union-core/tests/geometry.rs:33:9:
assertion `left == right` failed
  left: None
 right: Some((-2147483648, 2147483647))

---- invalid_rects_points_and_overflowing_monitor_are_rejected stdout ----

thread 'invalid_rects_points_and_overflowing_monitor_are_rejected' (14959349) panicked at crates/union-core/tests/geometry.rs:56:5:
assertion `left == right` failed
  left: None
 right: Some((2147483647, -2147483641))


failures:
    centered_landscape_and_closed_corners
    invalid_rects_points_and_overflowing_monitor_are_rejected
    one_pixel_and_frame_dimension_limits
    portrait_nonzero_view_origin_and_scale_invariance

test result: FAILED. 1 passed; 4 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p union-core --test geometry`
```

### A2 GREEN

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test geometry
```

Exit: `0`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.28s
     Running tests/geometry.rs (target/core/debug/deps/geometry-bacbc9fd15cbaa9d)

running 5 tests
test centered_landscape_and_closed_corners ... ok
test degenerate_intermediate_arithmetic_is_rejected ... ok
test portrait_nonzero_view_origin_and_scale_invariance ... ok
test one_pixel_and_frame_dimension_limits ... ok
test invalid_rects_points_and_overflowing_monitor_are_rejected ... ok

test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

### A3 RED

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test lease
```

Exit: `101`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
warning: fields `id`, `deadline_ms`, and `last_now_ms` are never read
  --> crates/union-core/src/lease.rs:14:20
   |
14 | pub struct Lease { id:u64, deadline_ms:Option<u64>, last_now_ms:u64, held:BTreeSet<HeldInput> }
   |            -----   ^^      ^^^^^^^^^^^              ^^^^^^^^^^^
   |            |
   |            fields in this struct
   |
   = note: `Lease` has a derived impl for the trait `Debug`, but this is intentionally ignored during dead code analysis
   = note: `#[warn(dead_code)]` (part of `#[warn(unused)]`) on by default

warning: `union-core` (lib) generated 1 warning
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.27s
     Running tests/lease.rs (target/core/debug/deps/lease-cfe80a073a70d0ad)

running 7 tests
test duplicate_presses_and_releases_are_idempotent ... ok
test time_regression_and_overflow_fail_closed_without_losing_releases ... FAILED
test exact_deadline_and_missed_timer_cannot_admit_input ... FAILED
test expired_release_does_not_discard_required_native_cleanup ... FAILED
test failed_heartbeat_preserves_cleanup_and_cannot_revive ... FAILED
test typed_extended_keys_and_buttons_are_distinct_and_drained_once ... FAILED
test live_renewal_and_stale_id_are_independent ... FAILED

failures:

---- time_regression_and_overflow_fail_closed_without_losing_releases stdout ----

thread 'time_regression_and_overflow_fail_closed_without_losing_releases' (14963703) panicked at crates/union-core/tests/lease.rs:74:5:
assertion failed: matches!(Lease::new(1,u64::MAX-999),Err(LeaseError::TimeOverflow))

---- exact_deadline_and_missed_timer_cannot_admit_input stdout ----

thread 'exact_deadline_and_missed_timer_cannot_admit_input' (14963699) panicked at crates/union-core/tests/lease.rs:12:5:
assertion `left == right` failed
  left: Ok(true)
 right: Err(Expired)
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- expired_release_does_not_discard_required_native_cleanup stdout ----

thread 'expired_release_does_not_discard_required_native_cleanup' (14963700) panicked at crates/union-core/tests/lease.rs:94:5:
assertion `left == right` failed
  left: Ok(true)
 right: Err(Expired)

---- failed_heartbeat_preserves_cleanup_and_cannot_revive stdout ----

thread 'failed_heartbeat_preserves_cleanup_and_cannot_revive' (14963701) panicked at crates/union-core/tests/lease.rs:22:5:
assertion `left == right` failed
  left: Ok(())
 right: Err(Expired)

---- typed_extended_keys_and_buttons_are_distinct_and_drained_once stdout ----

thread 'typed_extended_keys_and_buttons_are_distinct_and_drained_once' (14963704) panicked at crates/union-core/tests/lease.rs:65:5:
assertion `left == right` failed
  left: Ok(true)
 right: Err(Dead)

---- live_renewal_and_stale_id_are_independent stdout ----

thread 'live_renewal_and_stale_id_are_independent' (14963702) panicked at crates/union-core/tests/lease.rs:32:5:
assertion `left == right` failed
  left: Ok(())
 right: Err(WrongId)


failures:
    exact_deadline_and_missed_timer_cannot_admit_input
    expired_release_does_not_discard_required_native_cleanup
    failed_heartbeat_preserves_cleanup_and_cannot_revive
    live_renewal_and_stale_id_are_independent
    time_regression_and_overflow_fail_closed_without_losing_releases
    typed_extended_keys_and_buttons_are_distinct_and_drained_once

test result: FAILED. 1 passed; 6 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p union-core --test lease`
```

### A3 GREEN

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test lease
```

Exit: `0`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.59s
     Running tests/lease.rs (target/core/debug/deps/lease-cfe80a073a70d0ad)

running 7 tests
test expired_release_does_not_discard_required_native_cleanup ... ok
test duplicate_presses_and_releases_are_idempotent ... ok
test failed_heartbeat_preserves_cleanup_and_cannot_revive ... ok
test live_renewal_and_stale_id_are_independent ... ok
test exact_deadline_and_missed_timer_cannot_admit_input ... ok
test typed_extended_keys_and_buttons_are_distinct_and_drained_once ... ok
test time_regression_and_overflow_fail_closed_without_losing_releases ... ok

test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

### A4 header RED

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test wire
```

Exit: `101`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.23s
     Running tests/wire.rs (target/core/debug/deps/wire-c12cee0aaeebd702)

running 3 tests
test header_golden_bytes_are_big_endian_and_exactly_24_bytes ... FAILED
test fixed_parser_rejects_short_long_and_unknown_fields ... FAILED
test payload_caps_and_empty_policy_apply_on_send_and_receive ... FAILED

failures:

---- header_golden_bytes_are_big_endian_and_exactly_24_bytes stdout ----

thread 'header_golden_bytes_are_big_endian_and_exactly_24_bytes' (14966091) panicked at crates/union-core/tests/wire.rs:8:5:
assertion `left == right` failed
  left: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
 right: [0, 1, 0, 2, 1, 2, 3, 4, 5, 6, 7, 8, 17, 18, 19, 20, 21, 22, 23, 24, 0, 1, 2, 3]

---- fixed_parser_rejects_short_long_and_unknown_fields stdout ----

thread 'fixed_parser_rejects_short_long_and_unknown_fields' (14966090) panicked at crates/union-core/tests/wire.rs:15:24:
assertion `left == right` failed
  left: Ok(Header { version: 1, kind: Control, generation: 0, sequence: 0, payload_len: 1 })
 right: Err(HeaderLength)
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- payload_caps_and_empty_policy_apply_on_send_and_receive stdout ----

thread 'payload_caps_and_empty_policy_apply_on_send_and_receive' (14966092) panicked at crates/union-core/tests/wire.rs:30:9:
assertion `left == right` failed
  left: Ok(Header { version: 1, kind: Control, generation: 0, sequence: 0, payload_len: 1 })
 right: Ok(Header { version: 1, kind: Control, generation: 1, sequence: 0, payload_len: 65536 })


failures:
    fixed_parser_rejects_short_long_and_unknown_fields
    header_golden_bytes_are_big_endian_and_exactly_24_bytes
    payload_caps_and_empty_policy_apply_on_send_and_receive

test result: FAILED. 0 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p union-core --test wire`
```

### A4 header GREEN

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test wire
```

Exit: `0`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.15s
     Running tests/wire.rs (target/core/debug/deps/wire-c12cee0aaeebd702)

running 3 tests
test header_golden_bytes_are_big_endian_and_exactly_24_bytes ... ok
test payload_caps_and_empty_policy_apply_on_send_and_receive ... ok
test fixed_parser_rejects_short_long_and_unknown_fields ... ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

### A4 control RED

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test control
```

Exit: `101`

```text
Updating crates.io index
     Locking 11 packages to latest Rust 1.96 compatible versions
      Adding cobs v0.3.0
      Adding postcard v1.2.0
      Adding proc-macro2 v1.0.107
      Adding quote v1.0.47
      Adding serde v1.0.230
      Adding serde_core v1.0.230
      Adding serde_derive v1.0.230
      Adding syn v3.0.10
      Adding thiserror v2.0.21
      Adding thiserror-impl v2.0.21
      Adding unicode-ident v1.0.27
 Downloading crates ...
  Downloaded thiserror v2.0.21
  Downloaded thiserror-impl v2.0.21
  Downloaded postcard v1.2.0
  Downloaded cobs v0.3.0
   Compiling proc-macro2 v1.0.107
   Compiling unicode-ident v1.0.27
   Compiling quote v1.0.47
   Compiling thiserror v2.0.21
   Compiling serde_core v1.0.230
   Compiling serde v1.0.230
   Compiling syn v3.0.10
   Compiling thiserror-impl v2.0.21
   Compiling serde_derive v1.0.230
   Compiling cobs v0.3.0
   Compiling postcard v1.2.0
   Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 2.86s
     Running tests/control.rs (target/core/debug/deps/control-f067b533242eaaf4)

running 5 tests
test header_is_revalidated_and_must_match_body ... FAILED
test control_golden_bytes_pin_variant_and_field_order ... FAILED
test malformed_extra_and_attacker_length_bodies_are_rejected ... FAILED
test closed_control_subset_roundtrips_with_fixed_buffers ... FAILED
test semantic_limits_apply_to_send_and_receive ... FAILED

failures:

---- header_is_revalidated_and_must_match_body stdout ----

thread 'header_is_revalidated_and_must_match_body' (14969454) panicked at crates/union-core/tests/control.rs:82:5:
assertion `left == right` failed
  left: Err(MalformedControl)
 right: Err(WrongKind)

---- control_golden_bytes_pin_variant_and_field_order stdout ----

thread 'control_golden_bytes_pin_variant_and_field_order' (14969453) panicked at crates/union-core/tests/control.rs:34:56:
called `Result::unwrap()` on an `Err` value: MalformedControl
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- malformed_extra_and_attacker_length_bodies_are_rejected stdout ----

thread 'malformed_extra_and_attacker_length_bodies_are_rejected' (14969455) panicked at crates/union-core/tests/control.rs:50:52:
called `Result::unwrap()` on an `Err` value: MalformedControl

---- closed_control_subset_roundtrips_with_fixed_buffers stdout ----

thread 'closed_control_subset_roundtrips_with_fixed_buffers' (14969452) panicked at crates/union-core/tests/control.rs:25:52:
called `Result::unwrap()` on an `Err` value: MalformedControl

---- semantic_limits_apply_to_send_and_receive stdout ----

thread 'semantic_limits_apply_to_send_and_receive' (14969456) panicked at crates/union-core/tests/control.rs:70:9:
assertion `left == right` failed
  left: Err(MalformedControl)
 right: Err(InvalidControl)


failures:
    closed_control_subset_roundtrips_with_fixed_buffers
    control_golden_bytes_pin_variant_and_field_order
    header_is_revalidated_and_must_match_body
    malformed_extra_and_attacker_length_bodies_are_rejected
    semantic_limits_apply_to_send_and_receive

test result: FAILED. 0 passed; 5 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p union-core --test control`
```

### A4 control GREEN

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test control
```

Exit: `0`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.32s
     Running tests/control.rs (target/core/debug/deps/control-f067b533242eaaf4)

running 5 tests
test header_is_revalidated_and_must_match_body ... ok
test semantic_limits_apply_to_send_and_receive ... ok
test closed_control_subset_roundtrips_with_fixed_buffers ... ok
test control_golden_bytes_pin_variant_and_field_order ... ok
test malformed_extra_and_attacker_length_bodies_are_rejected ... ok

test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

### A4 ordering RED

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test sequence
```

Exit: `101`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
warning: fields `kind`, `generation`, and `last` are never read
  --> crates/union-core/src/wire.rs:76:27
   |
76 | pub struct ReceiveOrder { kind:Kind, generation:u64, last:Option<u64> }
   |            ------------   ^^^^       ^^^^^^^^^^      ^^^^
   |            |
   |            fields in this struct
   |
   = note: `ReceiveOrder` has a derived impl for the trait `Debug`, but this is intentionally ignored during dead code analysis
   = note: `#[warn(dead_code)]` (part of `#[warn(unused)]`) on by default

warning: `union-core` (lib) generated 1 warning
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.25s
     Running tests/sequence.rs (target/core/debug/deps/sequence-70390f6e3ca45ef2)

running 3 tests
test send_sequence_exhaustion_never_wraps ... FAILED
test stale_sequence_and_wrong_generation_or_stream_kind_are_rejected ... FAILED
test final_receive_sequence_does_not_accept_wraparound ... FAILED

failures:

---- send_sequence_exhaustion_never_wraps stdout ----

thread 'send_sequence_exhaustion_never_wraps' (14971104) panicked at crates/union-core/tests/sequence.rs:6:38:
assertion `left == right` failed
  left: Ok(0)
 right: Ok(1)

---- stale_sequence_and_wrong_generation_or_stream_kind_are_rejected stdout ----

thread 'stale_sequence_and_wrong_generation_or_stream_kind_are_rejected' (14971105) panicked at crates/union-core/tests/sequence.rs:19:5:
assertion `left == right` failed
  left: Ok(())
 right: Err(StaleSequence)

---- final_receive_sequence_does_not_accept_wraparound stdout ----

thread 'final_receive_sequence_does_not_accept_wraparound' (14971103) panicked at crates/union-core/tests/sequence.rs:39:5:
assertion `left == right` failed
  left: Ok(())
 right: Err(StaleSequence)
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    final_receive_sequence_does_not_accept_wraparound
    send_sequence_exhaustion_never_wraps
    stale_sequence_and_wrong_generation_or_stream_kind_are_rejected

test result: FAILED. 0 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p union-core --test sequence`
```

### A4 ordering GREEN

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test sequence
```

Exit: `0`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.19s
     Running tests/sequence.rs (target/core/debug/deps/sequence-70390f6e3ca45ef2)

running 3 tests
test final_receive_sequence_does_not_accept_wraparound ... ok
test send_sequence_exhaustion_never_wraps ... ok
test stale_sequence_and_wrong_generation_or_stream_kind_are_rejected ... ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

### A2 boundary regression RED

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test geometry
```

Exit: `101`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.11s
     Running tests/geometry.rs (target/core/debug/deps/geometry-bdf9427ff79ab241)

running 7 tests
test centered_landscape_and_closed_corners ... ok
test degenerate_intermediate_arithmetic_is_rejected ... ok
test one_pixel_and_frame_dimension_limits ... ok
test invalid_rects_points_and_overflowing_monitor_are_rejected ... ok
test portrait_nonzero_view_origin_and_scale_invariance ... ok
test reject_points_one_ulp_outside_original_view ... FAILED
test exact_binary_rational_reference_and_double_scale_property ... ok

failures:

---- reject_points_one_ulp_outside_original_view stdout ----

thread 'reject_points_one_ulp_outside_original_view' (14973535) panicked at crates/union-core/tests/geometry.rs:7:9:
assertion `left == right` failed: width=15
  left: Some((0, 0))
 right: None
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    reject_points_one_ulp_outside_original_view

test result: FAILED. 6 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

error: test failed, to rerun pass `-p union-core --test geometry`
```

### A2 limiting-axis regression RED

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test geometry aspect_fit_limiting_axis_stays_on_view_edges
```

Exit: `101`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.11s
     Running tests/geometry.rs (target/core/debug/deps/geometry-bdf9427ff79ab241)

running 1 test
test aspect_fit_limiting_axis_stays_on_view_edges ... FAILED

failures:

---- aspect_fit_limiting_axis_stays_on_view_edges stdout ----

thread 'aspect_fit_limiting_axis_stays_on_view_edges' (14974523) panicked at crates/union-core/tests/geometry.rs:7:9:
assertion `left == right` failed: left width=19
  left: None
 right: Some((0, 0))
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    aspect_fit_limiting_axis_stays_on_view_edges

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 7 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p union-core --test geometry`
```

### A2 boundary regressions GREEN

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test geometry
```

Exit: `0`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.18s
     Running tests/geometry.rs (target/core/debug/deps/geometry-bdf9427ff79ab241)

running 8 tests
test degenerate_intermediate_arithmetic_is_rejected ... ok
test centered_landscape_and_closed_corners ... ok
test invalid_rects_points_and_overflowing_monitor_are_rejected ... ok
test one_pixel_and_frame_dimension_limits ... ok
test portrait_nonzero_view_origin_and_scale_invariance ... ok
test exact_binary_rational_reference_and_double_scale_property ... ok
test reject_points_one_ulp_outside_original_view ... ok
test aspect_fit_limiting_axis_stays_on_view_edges ... ok

test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
```

### A3 ledger membership RED

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test lease ledger_membership_supports_native_release_filtering
```

Exit: `101`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
error[E0599]: no method named `is_held` found for struct `Lease` in the current scope
 --> crates/union-core/tests/lease.rs:9:20
  |
9 |     assert!(!lease.is_held(K));
  |                    ^^^^^^^ method not found in `Lease`

error[E0599]: no method named `is_held` found for struct `Lease` in the current scope
  --> crates/union-core/tests/lease.rs:11:19
   |
11 |     assert!(lease.is_held(K));
   |                   ^^^^^^^ method not found in `Lease`

error[E0599]: no method named `is_held` found for struct `Lease` in the current scope
  --> crates/union-core/tests/lease.rs:12:20
   |
12 |     assert!(!lease.is_held(B));
   |                    ^^^^^^^ method not found in `Lease`

error[E0599]: no method named `is_held` found for struct `Lease` in the current scope
  --> crates/union-core/tests/lease.rs:14:20
   |
14 |     assert!(!lease.is_held(K));
   |                    ^^^^^^^ method not found in `Lease`

error[E0599]: no method named `is_held` found for struct `Lease` in the current scope
  --> crates/union-core/tests/lease.rs:16:19
   |
16 |     assert!(lease.is_held(B));
   |                   ^^^^^^^ method not found in `Lease`

error[E0599]: no method named `is_held` found for struct `Lease` in the current scope
  --> crates/union-core/tests/lease.rs:18:20
   |
18 |     assert!(!lease.is_held(B));
   |                    ^^^^^^^ method not found in `Lease`

For more information about this error, try `rustc --explain E0599`.
error: could not compile `union-core` (test "lease") due to 6 previous errors
```

### A3 ledger membership GREEN

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test lease
```

Exit: `0`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.26s
     Running tests/lease.rs (target/core/debug/deps/lease-79c3bd6019ccc551)

running 8 tests
test duplicate_presses_and_releases_are_idempotent ... ok
test expired_release_does_not_discard_required_native_cleanup ... ok
test live_renewal_and_stale_id_are_independent ... ok
test exact_deadline_and_missed_timer_cannot_admit_input ... ok
test failed_heartbeat_preserves_cleanup_and_cannot_revive ... ok
test ledger_membership_supports_native_release_filtering ... ok
test time_regression_and_overflow_fail_closed_without_losing_releases ... ok
test typed_extended_keys_and_buttons_are_distinct_and_drained_once ... ok

test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

### A4 parser robustness GREEN

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test control
```

Exit: `0`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.56s
     Running tests/control.rs (target/core/debug/deps/control-f067b533242eaaf4)

running 6 tests
test semantic_limits_apply_to_send_and_receive ... ok
test closed_control_subset_roundtrips_with_fixed_buffers ... ok
test header_is_revalidated_and_must_match_body ... ok
test control_golden_bytes_pin_variant_and_field_order ... ok
test malformed_extra_and_attacker_length_bodies_are_rejected ... ok
test deterministic_hostile_bytes_are_bounded_and_do_not_panic ... ok

test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

### FORMAT

```sh
cargo fmt --all
```

Exit: `0`

```text

```

### A2 intermediate-overflow RED

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test geometry overflowing_content_product_is_not_hidden_by_clamping
```

Exit: `101`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.33s
     Running tests/geometry.rs (target/core/debug/deps/geometry-bdf9427ff79ab241)

running 1 test
test overflowing_content_product_is_not_hidden_by_clamping ... FAILED

failures:

---- overflowing_content_product_is_not_hidden_by_clamping stdout ----

thread 'overflowing_content_product_is_not_hidden_by_clamping' (14981937) panicked at crates/union-core/tests/geometry.rs:6:5:
assertion `left == right` failed
  left: Some((0, 0))
 right: None
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    overflowing_content_product_is_not_hidden_by_clamping

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 8 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p union-core --test geometry`
```

### A2 intermediate-overflow GREEN

```sh
CARGO_TARGET_DIR=target/core cargo test -p union-core --test geometry
```

Exit: `0`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.20s
     Running tests/geometry.rs (target/core/debug/deps/geometry-bdf9427ff79ab241)

running 9 tests
test centered_landscape_and_closed_corners ... ok
test degenerate_intermediate_arithmetic_is_rejected ... ok
test invalid_rects_points_and_overflowing_monitor_are_rejected ... ok
test overflowing_content_product_is_not_hidden_by_clamping ... ok
test one_pixel_and_frame_dimension_limits ... ok
test portrait_nonzero_view_origin_and_scale_invariance ... ok
test exact_binary_rational_reference_and_double_scale_property ... ok
test reject_points_one_ulp_outside_original_view ... ok
test aspect_fit_limiting_axis_stays_on_view_edges ... ok

test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
```

### FINAL toolchain

```sh
rustc --version && cargo --version
```

Exit: `0`

```text
rustc 1.96.0 (ac68faa20 2026-05-25)
cargo 1.96.0 (30a34c682 2026-05-25)
```

### FINAL fmt

```sh
cargo fmt --all && cargo fmt --all -- --check
```

Exit: `0`

```text

```

### FINAL check

```sh
CARGO_TARGET_DIR=target/core cargo check --workspace --all-targets --locked
```

Exit: `0`

```text
Checking serde_core v1.0.230
    Checking thiserror v2.0.21
    Checking cobs v0.3.0
    Checking serde v1.0.230
    Checking postcard v1.2.0
    Checking union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.80s
```

### FINAL clippy

```sh
CARGO_TARGET_DIR=target/core cargo clippy --workspace --all-targets --locked -- -D warnings
```

Exit: `0`

```text
Checking union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.25s
```

### FINAL test

```sh
CARGO_TARGET_DIR=target/core cargo test --workspace --locked
```

Exit: `0`

```text
Compiling union-core v0.1.0 (/Users/amitrajbudhu/Git/union/crates/union-core)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.33s
     Running unittests src/lib.rs (target/core/debug/deps/union_core-246e65cda59b3d1c)

running 1 test
test tests::protocol_version_is_one ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

     Running tests/control.rs (target/core/debug/deps/control-f067b533242eaaf4)

running 6 tests
test header_is_revalidated_and_must_match_body ... ok
test control_golden_bytes_pin_variant_and_field_order ... ok
test closed_control_subset_roundtrips_with_fixed_buffers ... ok
test semantic_limits_apply_to_send_and_receive ... ok
test malformed_extra_and_attacker_length_bodies_are_rejected ... ok
test deterministic_hostile_bytes_are_bounded_and_do_not_panic ... ok

test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

     Running tests/geometry.rs (target/core/debug/deps/geometry-bdf9427ff79ab241)

running 9 tests
test degenerate_intermediate_arithmetic_is_rejected ... ok
test centered_landscape_and_closed_corners ... ok
test invalid_rects_points_and_overflowing_monitor_are_rejected ... ok
test one_pixel_and_frame_dimension_limits ... ok
test overflowing_content_product_is_not_hidden_by_clamping ... ok
test portrait_nonzero_view_origin_and_scale_invariance ... ok
test exact_binary_rational_reference_and_double_scale_property ... ok
test reject_points_one_ulp_outside_original_view ... ok
test aspect_fit_limiting_axis_stays_on_view_edges ... ok

test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s

     Running tests/lease.rs (target/core/debug/deps/lease-79c3bd6019ccc551)

running 8 tests
test expired_release_does_not_discard_required_native_cleanup ... ok
test duplicate_presses_and_releases_are_idempotent ... ok
test failed_heartbeat_preserves_cleanup_and_cannot_revive ... ok
test ledger_membership_supports_native_release_filtering ... ok
test exact_deadline_and_missed_timer_cannot_admit_input ... ok
test live_renewal_and_stale_id_are_independent ... ok
test time_regression_and_overflow_fail_closed_without_losing_releases ... ok
test typed_extended_keys_and_buttons_are_distinct_and_drained_once ... ok

test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

     Running tests/sequence.rs (target/core/debug/deps/sequence-70390f6e3ca45ef2)

running 3 tests
test final_receive_sequence_does_not_accept_wraparound ... ok
test send_sequence_exhaustion_never_wraps ... ok
test stale_sequence_and_wrong_generation_or_stream_kind_are_rejected ... ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

     Running tests/wire.rs (target/core/debug/deps/wire-80c1e0eb148b5830)

running 3 tests
test header_golden_bytes_are_big_endian_and_exactly_24_bytes ... ok
test fixed_parser_rejects_short_long_and_unknown_fields ... ok
test payload_caps_and_empty_policy_apply_on_send_and_receive ... ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

   Doc-tests union_core

running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```
