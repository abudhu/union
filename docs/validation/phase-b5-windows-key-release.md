# B5 Windows ARM64 Shift-release validation

**Passed once inside the disposable MacVisor Windows ARM64 guest `windows11`, under the local Standard account `union`.** The reviewed developer example used a local in-process `HostSession`, not a paired client. It did not capture the desktop, send network traffic, or change the view-only shipping modes. Nothing ran on the work Surface for this check.

## Observed result

The operator pasted output from the reviewed PowerShell supervisor: `exit=0 watchdog=False`, one `owned_key_release` JSON record, and `PASS: owned-window Shift down/up witnessed, release debt clear and teardown complete`. The [validated transcript](../../target/probes/phase-b5-owned-key-release-r2-macvisor-result.json) preserves the complete report (SHA-256 `d12f2707b0c14b1ed3e81bf6566815aeaa133ba71e07b9a593aa31b4e1d55081`). All 18 typed fields matched the reviewed success schema. This is operator-pasted supervisor output, not a direct Mac read of the Windows receipt or executable. Passing the supervisor implies that its local binary hash preflight passed.

1. One eligible F8 armed the probe. It obtained a lease, inserted one Left Shift down, and recorded that insertion.
2. The local session retired and yielded exactly that key as a release obligation before the up attempt. One matching up was inserted; no emergency up was used.
3. The owned window received the ordered down/up pair. Teardown succeeded with no reported error, clear emergency custody, and zero releases owed.

The receipts were collected after the accepted up; this establishes insertion order around retirement, not that down was dispatched before retirement. This run does **not** validate release on a network disconnect or watchdog expiry, Mac-to-Windows keyboard/mouse forwarding, timing or input delivery on the physical Surface, or atomic focus containment. The earlier [Surface desktop eligibility check](phase-b5-windows-desktop.md) used a logical lease only and remains separate evidence. No rerun or broader native test is authorized by this result.

## Exact build and supervisor

- Reviewed R2 image: `owned-key-release-7a3298f20b429a87d771f01d02074a4dcbdf5b1eb9134e101e5d0057abc2e446.exe` (272,896 bytes, PE32+ ARM64, SHA-256 equal to the filename suffix). [Local build and integration receipt](../../target/probes/phase-b5-owned-key-release-r2-integration.json); independent review `deleg_f58035f1`. The two earlier builds remain withheld.
- Reviewed [PowerShell 7.7.1 supervisor](../../target/probes/phase-b5-owned-key-release-r2-supervisor/run-line-7.7.1.ps1) SHA-256 `8d0bd58d3787323da922dbaf7a32cadb526aa1e5af24200ddf21734694e57197`; [review approval](../../target/probes/phase-b5-owned-key-release-r2-supervisor/review-approval.json), `deleg_dd4f310a`. The supervisor validates the exact build, holds the child process handle and reads the final result after exit. The watchdog does not release a held key.
- The original [MacVisor transfer](../../target/probes/phase-b5-owned-key-release-r2-macvisor-handoff/completed-transfer.json) reported two files completed, but the operator found them on the setup administrator's Desktop. The alternative [read-only media](../../target/probes/phase-b5-owned-key-release-r2-macvisor-handoff/offline-media/attached-media.json) contained only the same executable and command text. The agent did not independently verify which copy route the operator ultimately used.
