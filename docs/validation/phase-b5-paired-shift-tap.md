# B5 paired Left Shift tap — native VM validation

**Passed two separate one-shot tests from an Apple Silicon Mac to the exact Union test window in the isolated Windows ARM64 VM `union-baseline`: one lab-button tap and one physical Left Shift tap.** This is a lab-only input path. The normal viewer stays view-only.

## What changed

The Windows owner used to stop processing ordinary queued input as soon as the test window became focused, even while it was still waiting for the remote request. A waiting mouse event could then reach the strict key-verification path. Earlier attempts inserted both records but stopped on a competing callback during Windows input lookup; those results did not show where both records were delivered. The local regression reproduced that failure with a queued click tail. This does not establish which event caused an earlier native callback.

The repair separates ordinary message processing while waiting from the strict tap boundary. A full bounded dispatch batch defers the waiting driver without consuming its wake. It does not reset focus, extend the deadline, relax input provenance, or change the ordered same-window collector. A continuously full queue may still defer the tap to the original cutoff.

## Lab-button tap (`UNIONTAP6`)

| Side | `UNIONTAP6` evidence |
| --- | --- |
| Mac | The lab button triggered one locally accepted request; the peer closed normally; the viewer shut down and the endpoint went idle. The exact Mac child exited `0` and was reaped. This does not attest Windows delivery. |
| Windows | The supervisor reported `exit=0 watchdog=False`. Two inserted records were matched as the ordered Left Shift down/up at the exact owned test window. Admission retired, registration and window cleanup succeeded, and the endpoint went idle. |

- Windows ARM64 image: `b8862c11eea7dc2f612250167dae96a68da91d1daefa0dfcd52eea3aaf27d732`.
- Mac ARM64 image: `0d91d0ef38ed4fda9efccec066dad31bc2ab48972c391d0e672bdb5c43c985f0`.
- [Paired receipt](../../target/probes/union-overnight-20261219/approved-native/paired-run-20261220/paired-tap-pump-fix/operator-handoff/operator-result/result.json), SHA-256 `56a76762a59c7b767893cd72d748ddf70006262ebda8efda2ce12d9b9897560e`: direct Mac log readback and a Windows console transcription corroborated against the current invocation and the exact supervisor contract. No shared wire attempt ID is claimed.
- [Settlement](../../target/probes/union-overnight-20261219/approved-native/paired-run-20261220/paired-tap-pump-fix/operator-handoff/operator-result/settlement.json), SHA-256 `8cd37d646b8a4000210017f51e3f9d1f9d28b12b26b520bffd115352ec751c91`: test media detached, exact Mac launcher copy disarmed, isolation unchanged, and the prior Windows build retained for rollback.

This paired run used the lab button, not a physical Mac Shift key. It does not validate ordinary keyboard or mouse forwarding, a remotely held key's release after disconnect, or input delivery on the Surface. No test reuse or broader execution follows from this result.

## Separate Mac-only physical gesture

The earlier Mac-only diagnostic recorded the physical viewer rejecting an auxiliary mouse-release report before it could accept the content click. The repair allows that exact report during an admitted press, but still requires the next dequeued event to be the ordinary matching mouse-up. Only the complete Left Shift press/release can then publish local readiness.

On the reviewed ARM64 standalone build `b2c18b0d819ca41f33edd157e48591cec224d937acf20be34b5a4b60fd93be57`, the operator clicked inside the borderless viewer, saw the Left Shift prompt, and pressed Left Shift. The local runner reported `result=recognized turn=ready veto_flags=0 cleanup=ok trace=0`; the exact child exited `0` and was reaped without a watchdog. The viewer closing immediately afterward was normal teardown.

- [Local recognition receipt](../../target/probes/union-overnight-20261219/approved-native/paired-run-20261220/physical-shift-followthrough/aux-click-repair/serialized-revision/held-local-successor/operator-result/result.json), SHA-256 `8de66f0d1a5766006542579c72c569b2c8736f8e1f3714a5225676615d45419d`.
- [Settlement](../../target/probes/union-overnight-20261219/approved-native/paired-run-20261220/physical-shift-followthrough/aux-click-repair/serialized-revision/held-local-successor/operator-result/settlement.json), SHA-256 `a0157077c6e279d8e09910796315c1583c234f77b19d4252dd9349ffb4d9fe55`: raw logs and spent claim retained; authorization withdrawn and the image returned to non-executable mode.

The successful trace does not record whether the auxiliary report occurred. This run had no Windows peer, Acquire, or forwarding and proves local recognition only. Delivery was verified separately below.

## Paired physical tap (`UNIONKEY2`)

| Side | Verified result |
| --- | --- |
| Mac | The physical-key path accepted one tap, observed a normal peer close, shut down the viewer, and returned the endpoint to idle. The exact child exited `0` and was reaped. The Mac receipt deliberately does not claim Windows delivery. |
| Windows | The current PowerShell launcher reported `exit=0 watchdog=False` and `inserted: 2, delivery: Some(Matched)`. The exact owned window matched Left Shift down then up. The trial admission was retired, window and registration cleanup succeeded with no fault, and the endpoint returned to idle. |

- Mac ARM64 image: `f44861116e6f5fbb5e6bf9d2415119a05c2591094275960595004e46736b935f`. Windows reused `b8862c11eea7dc2f612250167dae96a68da91d1daefa0dfcd52eea3aaf27d732`.
- [Paired result](../../target/probes/union-overnight-20261219/approved-native/paired-run-20261220/physical-shift-followthrough/aux-click-repair/serialized-revision/paired-physical-trial/operator-result/result.json), SHA-256 `26abf4705412d51d6de6e06bfe7717e22b0b8516f936ebca111c4f189528e7e9`. The Mac logs were read directly. The current Windows console result was read beneath its exact staged command and corroborated by the operator screenshot and the reviewed success predicate. No common wire attempt ID is claimed.
- [Settlement](../../target/probes/union-overnight-20261219/approved-native/paired-run-20261220/physical-shift-followthrough/aux-click-repair/serialized-revision/paired-physical-trial/operator-result/settlement.json), SHA-256 `35007806fd653d309535e67677ae34bdd6c02ea05eb23b399cca66371eca3e18`: the read-only command media was detached and the staged Mac launcher disarmed. Logs, spent claims, backing files and VM isolation were preserved.

This verifies one fixed tap with clean teardown, not general input forwarding, sustained input, a held key's release after disconnect, or input delivery on the Surface.
