# Experimental drag-copy feasibility

**Not enabled in Union.** The experimental branch exercises the file-transfer and native adapter pieces in isolation. It does not expose a drag-copy toggle in the viewer or host. Dragging into the live picture or out of it behaves as before. File clipboard is unchanged.

## What the isolated checks cover

- Separate, directional drag consent on the existing optional paired file lane. Mixed clipboard/drag consent cannot start a transfer. The ordinary file clipboard uses its original wire format; there is still only one file lane per session.
- Socket-free authenticated transfers of a temporary file and a directory with a nested file, in both directions. The engine does not create staging before approval. A premature release retires the drag lane and removes incomplete staging without changing the originals. The file-count, directory-depth and size limits are unchanged.
- Ticket decisions scoped to the admission, displayed generation and original gesture. A wrong generation, mismatched offer or gesture, duplicate release, or late readiness after cancellation does not grant a drop.
- The macOS adapter reads only a provided, isolated drag board and requires a copy operation. An offscreen AppKit check exercises file and directory promises to synthetic destination URLs, including collision refusal and cancellation without modifying the source.
- The Windows ARM64 test cross-links OLE `IDataObject`, `IDropSource` and `IDropTarget` adapters and offscreen portal registration. It is not a Windows execution result.

## Operator-only local probes

These probes are not built into the host or viewer. Run them **only** as an ordinary user, with time to complete a local gesture, and use only the two disposable folders the probe prints. Every invocation creates a new fixture: `Source/Union-Drag-File.txt`, `Source/Union-Drag-Folder/inside.txt`, and an initially empty `Destination`. Open the specified folder yourself; the probes do not open Explorer or Finder, press keys, sample the general clipboard, start a listener, or use paired input. Leave the fixture intact until you have checked the result, then remove the printed disposable parent. Each probe gives the gesture 120 seconds and exits without a success receipt on a 125-second hard timeout. If a probe times out during a native drag, press Escape before releasing the button; inspect the folders, since a copy already accepted by the shell cannot be undone by the probe.

### Windows ARM64 — Explorer and OLE

From the repository root in unelevated PowerShell, build **only** the `drag` integration-test binary:

```powershell
$env:CARGO_BUILD_JOBS = '2'
cargo test --offline --locked --manifest-path crates/union-host-windows/Cargo.toml --target aarch64-pc-windows-msvc --test drag --no-run --message-format=json
```

The `compiler-artifact` record for target `drag` identifies the runnable `drag-<hash>.exe` in `executable`. This is the binary to package, not `union-host.exe`. Its Explorer gate is ignored by default. From a normal interactive Windows session, set `$Probe` to that printed or packaged path, then run one mode at a time:

```powershell
$env:UNION_DRAG_PROBE = 'source'
& $Probe live::drag_copy_live_windows --ignored --exact --nocapture
```

- **D1, local Windows half:** Open the printed `Destination` in Explorer and expose empty space in the folder beside the probe window. Press in the probe's client area, hold the primary button, drag into `Destination`, wait for the copy cursor, then release there. Do not hold modifiers. The probe starts from its own original press and calls `DoDragDrop` on an OLE STA with **only COPY**; release without the same last copy-capable window, Escape, conflicting button/modifier state, or an expired deadline cancels. `OLE_RECEIPT` and `OLE_EFFECT` report the API outcome, not proof of a copy. Require `DESTINATION_BYTES_MATCH SOURCE_BYTES_UNCHANGED`, and inspect the file and nested file in Explorer. On a separate invocation, repeat and press Escape over `Destination` before release: expect `CANCELLED_NO_DESTINATION_WRITE`, not a destination pass.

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

The Mac `--test drag` selector compiles the runnable probe, checks its mapping without creating a window, and runs the isolated drag-board/file-promise test. The Windows package's `--test drag_gesture` selector runs the local gesture decisions without Windows UI. The Windows ARM64 `--test drag --no-run` selector cross-links the executable, including the ignored Explorer modes; it does not execute them. The real Finder/Explorer modes above were not run in this worktree.

No local receipt authorizes a remote side effect. D1 still needs paired position-only authority tied to the currently displayed generation, plus a verified target and an explicit authenticated release. D2 still needs proof of portal ownership before ending the Windows gesture, and a live still-held Mac event to start the Finder drag without replay. The UF lane carries admission generation and offer ID, not either endpoint's native gesture serial. `DragCopy::release_source` reports verified staging only. These probes do not join the local halves or change the D1/D2 acceptance criteria.

## Native gates still required

**Finder → Explorer:** Verify an actual Finder file-and-directory drag into the viewer updates the visible Explorer destination without granting ordinary input or using the clipboard. The Windows STA must run the native copy operation, observe the exact live drop rather than a generic button release, and cancel before accepting a stale drop. Check that the selected Explorer folder, not Union's staging folder, contains the copies.

**Explorer → Finder:** Verify an owned, nonactivating Windows portal receives the original Explorer data object and owns that drag before input releases the original Windows button. Verify AppKit starts a native drag from the still-live original viewer gesture and Finder requests both file and directory promises. Check the actual Finder folder and contents. A saved mouse event, a delayed synthetic drop, and manually dragging out of Union's staging folder do not satisfy this gate.

For both directions, separately check unchanged local drags, leave before readiness, Escape, pause or disconnect before release, and the absence of a delayed side effect. Do not enable either handoff from the offscreen results alone.
