# B5 Windows desktop eligibility validation

**Passed for one supervised Windows ARM64 Surface run with input forwarding disabled.** The reviewed v2 image was copied to the approved share and verified by SHA-256 readback. The operator's subsequent PowerShell transcript reports a clean native grant and release of one logical lease. The earlier [Surface lock result](phase-b5-windows-lock.md) is separate evidence; that check never requests a lease.

## Reviewed candidate

- Mode: `--check-host-desktop` on the Windows ARM64 `union-host` executable. Do not use v1.
- Local image: `target/phase-b5-desktop-check-v2/union-host-check-host-desktop-v2-2022072e95b5cdb492aa81d63c78223ff02c192a087fb5e29c6ecb478974700b.exe`
- SHA-256: `2022072e95b5cdb492aa81d63c78223ff02c192a087fb5e29c6ecb478974700b`
- Verified share handoff: `/Volumes/Shared_Drive/union-host-b5-desktop-v2.exe`. [Handoff receipt](../../target/probes/phase-b5-desktop-check-v2-share-handoff.json), SHA-256 `f099845f293b9e743c7308516dcc772682d6f484fbdfd0285cf21a2f35af53fe`. Only the reviewed executable was staged; use the approved supervisor after separate run approval.
- [Local build and test receipt](../../target/probes/phase-b5-desktop-check-v2-parent-gates.json), SHA-256 `233a47d19951b15550fab81c484c341afc9fc0930d437151b4913947a76b004e`. Exact source manifest SHA-256: `d17691af6b0ba9a9495f0709d7982d1ae9f8efbb23c393e47ef56dc49854ac6f`. Independent spec and quality review: `deleg_985eda47`.
- [Local PowerShell 7.7.1 supervisor rev 1](../../target/probes/phase-b5-desktop-supervisor-v2-r1/run-line-7.7.1.ps1), SHA-256 `7e74d5ca5049cad796927e73f9e08439cb9d0e7fd49cca86e15ffd20ccf10da7`. [Rehearsal receipt](../../target/probes/phase-b5-desktop-supervisor-v2-r1/receipt.json), SHA-256 `9702249c7ea66a581e2a65fa4fa4548bf17e3569f68d919b8243853b363174d9`. Independent spec and quality review: `deleg_9b0eea8a`. This revision rejects non-exact decoded reason strings and passed 11 local parser cases and a disposable-process run. These rehearsal tests did not exercise Windows receipt collection. Do not use the unrevised supervisor.

The exact release cross-linked as PE32+ ARM64 (`0xaa64`). The parent verified 94 distinct local cases, including the same ten repair tests with six expected modeled failures on the old ordering, and both platforms' strict Clippy. macOS returned the expected unsupported-platform exit 2. Neither the cross-link nor the local tests exercised the Windows APIs.

## Observed result

The operator reported `exit=0 watchdog=False`, one `desktop_eligible` record with all six evidence booleans `true`, and `PASS: guarded desktop lease granted and released; host and endpoints cleaned up`. The [validated operator transcript](../../target/probes/phase-b5-windows-desktop-surface-v2.json) has SHA-256 `eaab88cf421cfc834225c85cc0c8faa6cd22f546694c7130d6082c24d0465412`. This is evidence from the pasted supervisor output, not a direct Mac read of the Surface files or a separate hash of the Surface-local copy. The supervisor's hash gate is a prerequisite to the reported pass.

## Acceptance contract

The supervisor checks the copied image hash, uses fresh local stdout and stderr files, watches the exact process, and reads back the result after exit. This check needs no lock gesture, Mac viewer, or `READY` marker. Require exit 0, no watchdog expiry, and exactly one final stdout JSON record with these values (the flags must be JSON booleans; property order does not matter):

```json
{
  "reason": "desktop_eligible",
  "matched_guarded_lease": true,
  "ordered_release_observed_before_expiry": true,
  "native_cleanup_clean": true,
  "client_shutdown": true,
  "listener_shutdown": true,
  "releases_clear": true
}
```

`matched_guarded_lease` means the disposable localhost client received an ACK that matched the live lease issued through the actual guarded Windows owner. `ordered_release_observed_before_expiry` requires host clearance before the original exclusive cutoff while the same session was still live; cancellation, lock, expiry, or generic close do not qualify. `native_cleanup_clean` covers unregister, window destruction, and class unregister. The shutdown flags attest endpoint idle, not peer receipt. `releases_clear` means no releases were owed, not that keys or buttons were released on Windows.

The pass establishes the positive desktop decision for one ordinary Windows session. It does **not** establish secure-desktop refusal, revocation latency, paired control, screen capture, or keyboard/mouse injection. The viewer remains view-only and forwarding remains disabled. This run does not authorize a repeat or an input trial.
