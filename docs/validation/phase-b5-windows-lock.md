# B5 Windows lock validation

**Passed for one supervised Windows ARM64 run with input forwarding disabled.** The Surface ran the reviewed `union-host-b5-lock-attribution-v1.exe --check-host-lock` in an ordinary user session. The check used one authenticated IPv4 loopback session with disposable in-memory identities and no Mac connection, screen capture, or input injection.

## Observed result

The operator returned the PowerShell 7.7.1 supervisor transcript. The supervisor verified the copied executable's SHA-256 before launch, printed the cue to lock Windows manually only after reading `READY`, and read the final stdout file after the same process exited. It reported `exit=0 watchdog=False`, exactly one `READY` and a `lock_retired` record with all six evidence fields true:

| Evidence | What it establishes for this run |
| --- | --- |
| `lock_observed`, `local_stop` | The Windows lock handler took the stop signal for the admitted host session, and the driver reported a local stop. A transport close already recorded by the host would not qualify. |
| `native_cleanup_clean` | WTS notification unregister, window destruction, and class unregister each succeeded. |
| `client_shutdown`, `listener_shutdown`, `releases_clear` | Both local endpoints shut down successfully and no input releases were owed. No input was injected. |

## Evidence and limits

- Exact executable SHA-256: `adc833bf765ecc72f8c73e7e162aa706783aee4e2d473f72777099a09b952bae`. Cross-link, artifact inspection, and local regression evidence: `target/probes/phase-b5-host-lock-attribution-parent-gates.json`. Independent spec and quality review: `deleg_aa6c5961`.
- Operator transcript and parsed result: `target/probes/phase-b5-host-lock-surface-v1.json`, SHA-256 `53ada7e3772aeec1043e148efd8d4e89a5ea16b8100d3d5bb65bc8d40be563d5`. This is a local ignored receipt of the pasted supervisor output, not a direct read of the Windows files by the development machine.
- This check does not establish peer acknowledgement, lock-to-stop latency, other interruption modes, secure-desktop admission, release of held input, or paired Mac-to-Surface control. Input forwarding stays disabled and `--connect-view` stays view-only.
