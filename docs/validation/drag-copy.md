# Experimental drag-copy feasibility

**Not enabled in Union.** The experimental branch exercises authenticated drag authority and native adapter pieces without wiring a handoff into the viewer or host. Dragging into the live picture or out of it behaves as before. File clipboard keeps its existing wire format and now bounds an approved copy by a 30-second progress timeout and a four-hour overall limit.

## What the isolated checks cover

- Separate, directional drag consent on the existing optional paired file lane. Mixed clipboard/drag consent cannot start a transfer. The ordinary file clipboard uses its original wire format; there is still only one file lane per session.
- Socket-free authenticated transfers of a temporary file and a directory with a nested file, in both directions. The engine does not create staging before approval. A premature release retires the drag lane and removes incomplete staging without changing the originals. The file-count, directory-depth and size limits are unchanged.
- The drag-only wire binds the authenticated admission, displayed generation, source gesture serial and offer. The receiver separately binds its own current local gesture. For Finder → Explorer, Windows cannot signal readiness until it has applied a position from the current offer, and the Mac must see an acknowledgment of its latest sent position. Later motion invalidates readiness. For Explorer → Finder, readiness comes from the Mac's live local gesture, not a remote position. A wrong generation, mismatched offer or gesture, duplicate release, or late readiness after cancellation does not grant a drop.
- Offscreen AppKit checks use only an isolated drag board and Copy. The authenticated, socket-free test cancels before the first promise, cancels between requests, and completes both requests. Revocation stops outstanding items without deleting an item already delivered or reporting a complete drop. A separate local test withdraws permission before final publication and checks that no partial file remains. The adapter also rejects early writes, foreign providers and duplicate requests. These tests create neither a Finder drag nor a native drag session.
- **Windows ARM64 guest evidence (coordinator):** the `3cd1610` offscreen adapter run on union-baseline exited `0` with **4 passed, 0 failed, 1 filtered**. The release `UnionDragProbe.exe` built from `40ba900b`, with its SHA-256 verified inside the same guest, ran `--skip live:: --nocapture` and exited `0` with **5 passed, 0 failed, 1 filtered**, including scroll feedback and offscreen OLE registration. Neither run exercised a live Explorer gesture. The `40ba900b` interactive source diagnostic rerun is still outstanding. These native VM runs do not establish native publication into either shell or paired D1/D2.
- **Windows ARM64, `b37700f4`:** On `union-baseline`, the release probe verified by SHA-256 in the guest ran `--skip live:: --nocapture` and exited `0` with **6 passed, 0 failed, 1 filtered**. The new `lane::drag_copy_authenticated_lane_to_offscreen_ole_objects` test passed a file and nested directory through the authenticated, socket-free lane to the real COM source and data object on an STA. It checked the exact release, applied position, Copy feedback, cancellation before data access and revocation after owner teardown. The target was a hidden fixture window. No `DoDragDrop` or Explorer delivery occurred.
- **Mac and portable checks, `b37700f4`:** The seven core gesture tests, four socket-free lane tests, two offscreen Mac probe tests and two Mac native file tests all exited `0`. These include the authenticated AppKit file-promise path. The live shell tests below remain separate; neither direction is enabled in the viewer.

## Operator-only local probes

These probes are not built into the host or viewer. Run them **only** as an ordinary user, with time to complete a local gesture, and use only the two disposable folders the probe prints. Every invocation creates a new fixture: `Source/Union-Drag-File.txt`, `Source/Union-Drag-Folder/inside.txt`, and an initially empty `Destination`. Open the specified folder yourself; the probes do not open Explorer or Finder, press keys, sample the general clipboard, start a listener, or use paired input. Leave the fixture intact until you have checked the result, then remove the printed disposable parent. Each probe gives the gesture 120 seconds and exits without a success receipt on a 125-second hard timeout. If a probe times out during a native drag, press Escape before releasing the button; inspect the folders, since a copy already accepted by the shell cannot be undone by the probe.

### Windows ARM64 — Explorer and OLE

From the repository root in unelevated PowerShell, build **only** the `drag` integration-test binary:

```powershell
$env:CARGO_BUILD_JOBS = '2'
cargo test --offline --locked --manifest-path crates/union-host-windows/Cargo.toml --target aarch64-pc-windows-msvc --test drag --no-run --message-format=json
```

The `compiler-artifact` record for target `drag` identifies the runnable `drag-<hash>.exe` in `executable`. This is the binary to package, not `union-host.exe`. Set `$Probe` to that printed or packaged path. On Windows ARM64, run the offscreen suite (including `lane::drag_copy_authenticated_lane_to_offscreen_ole_objects`) without launching either Explorer gesture mode:

```powershell
& $Probe --skip live:: --nocapture
```

The isolated gate covers explicit release, premature/raw button-up, peer cancellation after release (including between the OLE drop receipt and a later data read), Escape, old generation, revoked admission, destroyed target, changed position, loss of Copy feedback, expired release and late COM callbacks after owner teardown. It reports no destination outcome. The standalone Explorer gate remains ignored by default; when a real native run is approved, run one mode at a time from a normal interactive Windows session:

```powershell
$env:UNION_DRAG_PROBE = 'source'
& $Probe live::drag_copy_live_windows --ignored --exact --nocapture
```

- **D1, local Windows half:** Open the printed `Destination` in Explorer and expose empty space in the folder beside the probe window. Press in the probe's client area, hold the primary button, drag into `Destination`, wait for the copy cursor, then release there. Do not hold modifiers. The probe starts from its own original press and calls `DoDragDrop` on an OLE STA with **only COPY**; release without the same last copy-capable window, Escape, conflicting button/modifier state, or an expired deadline cancels. `OLE_RECEIPT` and `OLE_EFFECT` report the API outcome, not proof of a copy. Require `DESTINATION_BYTES_MATCH SOURCE_BYTES_UNCHANGED`, and inspect the file and nested file in Explorer. On a separate invocation, repeat and press Escape over `Destination` before release: expect `CANCELLED_NO_DESTINATION_WRITE`, not a destination pass.

**Operator evidence (`3cd1610`, Windows ARM64 union-baseline VM):** two targeted background source drags launched OLE and returned `OLE_RECEIPT=0x00040101 OLE_EFFECT=0 CANCELLED_NO_DESTINATION_WRITE`. The disposable destination stayed empty both times. These runs show cancellation, not a local D1 pass. They do not establish why OLE cancelled.

For the diagnostic rerun, capture `OLE_RECEIPT` and the single `OLE_DIAGNOSTICS` line: saturated callback counts, last raw feedback effect, whether any Copy feedback was seen, whether the source asked OLE to drop, and the first cancellation reason. The diagnostic line contains no paths, coordinates, or window handles. Per the [OLE `DROPEFFECT` contract](https://learn.microsoft.com/en-us/windows/win32/com/dropeffect-constants), `SCROLL` is a feedback flag that can accompany Copy. The probe ignores only `SCROLL` when evaluating feedback; it still rejects Move, Link, mixed or unknown effects, rechecks the same target on release, and requires a final Copy receipt **and** matching destination bytes for a pass.

```powershell
$env:UNION_DRAG_PROBE = 'portal'
& $Probe live::drag_copy_live_windows --ignored --exact --nocapture
```

- **D2, local Windows half:** Open only the printed `Source` in Explorer, select the two published items together, and drag into the nonactivating portal. Do not hold modifiers. Keep holding until `EXPLORER_DATA_OBJECT_MATCHED WHILE_HELD`; then press Escape **before** releasing. The portal reads the actual `IDataObject` through OLE, never accepts a local drop, and writes nothing. Require `PORTAL_GESTURE_ENDED SOURCE_BYTES_UNCHANGED NO_LOCAL_DROP`. It does not distinguish an Escape-driven leave from a pointer-driven leave. A receipt is not a Finder transfer. Do not drop on another window or release before the receipt.

### macOS — Finder and AppKit

From the repository root, build the standalone executable:

```sh
mkdir -p target/drag-gate
xcrun clang -fobjc-arc -fobjc-arc-exceptions -fblocks -Wall -Wextra -Werror \
  -mmacosx-version-min=14.4 crates/union-client-macos/tests/drag/live.m \
  -framework AppKit -o target/drag-gate/union-drag-gate-macos
```

```sh
target/drag-gate/union-drag-gate-macos receive
```

- **D1, local Mac half:** Open the printed `Source` in Finder, select both items, and drag them into the blue synthetic picture. Move **within** the blue area before releasing there. Require `FINDER_DROP_IMAGE_X`/`Y` in the 640 × 360 image and `MAPPED_MOVES` greater than zero, then `FINDER_DROP_RECEIPT_ONLY SOURCE_BYTES_UNCHANGED`. This verifies AppKit's local destination callback and coordinate mapping, not a Windows drop. Repeat separately and leave blue (or the window) before dropping. Re-entering with the same held gesture must not allow a drop; press Escape and check that no drop receipt appeared. Start a fresh drag or close the probe to end a canceled run.

```sh
target/drag-gate/union-drag-gate-macos promise
```

- **D2, local Mac half:** Open the printed `Destination` in Finder alongside the probe. Press in blue, begin moving **inside** blue to start the native drag, keep holding the same primary button, and release over empty space in `Destination`. `APPKIT_SESSION_STARTED_FROM_CURRENT_LEFT_DRAG` reports only an AppKit session start. Require two successful promise completions and `FINDER_PROMISES_COMPLETED DESTINATION_BYTES_MATCH SOURCE_BYTES_UNCHANGED`, and inspect the actual destination in Finder. The promise refuses any URL other than the two expected paths in this run's `Destination`; neither item may overwrite an existing item. On a separate invocation, press Escape before release: expect `APPKIT_CANCELLED_NO_DESTINATION_WRITE`, not a destination pass.

### Offline evidence and boundary

The Mac `--test drag` selector compiles the runnable probe and runs its mapping and path checks without creating a window, plus the isolated drag-board/file-promise test. The probe recognizes the macOS `/var` and `/private/var` (or `/tmp` and `/private/tmp`) spellings for the exact generated fixture; unrelated files, duplicates, network URLs and symlink substitutions are rejected. The Windows package's `--test drag_gesture` selector runs the local gesture decisions without Windows UI. The Windows ARM64 `--test drag --no-run` selector cross-links the executable, including the ignored Explorer modes; it does not execute them. The real Finder/Explorer modes above were not run in this worktree.

No local receipt authorizes a remote side effect. Drag-only `UD/1` carries the source serial, offer, normalized position, position-bound destination readiness, explicit release, cancellation, and native outcome on the existing optional paired file grant. The sender queues an explicit release only after a matching readiness receipt; `DragCopy::release_source` does not report staging or copying success. `progress()` distinguishes verified staging, and `take_outcome()` reports the destination's separately confirmed result. A live adapter must revoke the drag on leave, Escape, pause or disconnect and validate the still-owned gesture at the synchronous native effect boundary.

D1 still needs to connect actual Finder drag callbacks and the displayed layout to a position-only Windows adapter, verify the live Explorer target, and apply the authenticated release without using ordinary input. D2 still needs to prove portal ownership before ending the Windows gesture and start AppKit with the still-held original Mac event, without replay. The local commands above remain the operator's next hardware checks; there is no paired acceptance command until those native adapters are wired. They do not join the local halves or change the D1/D2 acceptance criteria.

## Native gates still required

**Finder → Explorer:** Verify an actual Finder file-and-directory drag into the viewer updates the visible Explorer destination without granting ordinary input or using the clipboard. The Windows STA must run the native copy operation, observe the exact live drop rather than a generic button release, and cancel before accepting a stale drop. Check that the selected Explorer folder, not Union's staging folder, contains the copies.

**Explorer → Finder:** Verify an owned, nonactivating Windows portal receives the original Explorer data object and owns that drag before input releases the original Windows button. Verify AppKit starts a native drag from the still-live original viewer gesture and Finder requests both file and directory promises. Check the actual Finder folder and contents. A saved mouse event, a delayed synthetic drop, and manually dragging out of Union's staging folder do not satisfy this gate.

For both directions, separately check unchanged local drags, leave before readiness, Escape, pause or disconnect before release, and the absence of a delayed side effect. Do not enable either handoff from the offscreen results alone.
