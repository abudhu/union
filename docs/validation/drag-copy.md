# Experimental drag-copy feasibility

**Not enabled in Union.** The experimental branch exercises the file-transfer and native adapter pieces in isolation. It does not expose a drag-copy toggle in the viewer or host. Dragging into the live picture or out of it behaves as before. File clipboard is unchanged.

## What the isolated checks cover

- Separate, directional drag consent on the existing optional paired file lane. Mixed clipboard/drag consent cannot start a transfer. The ordinary file clipboard uses its original wire format; there is still only one file lane per session.
- Socket-free authenticated transfers of a temporary file and a directory with a nested file, in both directions. The engine does not create staging before approval. A premature release retires the drag lane and removes incomplete staging without changing the originals. The file-count, directory-depth and size limits are unchanged.
- Ticket decisions scoped to the admission, displayed generation and original gesture. A wrong generation, mismatched offer or gesture, duplicate release, or late readiness after cancellation does not grant a drop.
- The macOS adapter reads only a provided, isolated drag board and requires a copy operation. An offscreen AppKit check exercises file and directory promises to synthetic destination URLs, including collision refusal and cancellation without modifying the source.
- The Windows ARM64 test cross-links OLE `IDataObject`, `IDropSource` and `IDropTarget` adapters and offscreen portal registration. It is not a Windows execution result.

## Native gates still required

**Finder → Explorer:** Verify an actual Finder file-and-directory drag into the viewer updates the visible Explorer destination without granting ordinary input or using the clipboard. The Windows STA must run the native copy operation, observe the exact live drop rather than a generic button release, and cancel before accepting a stale drop. Check that the selected Explorer folder, not Union's staging folder, contains the copies.

**Explorer → Finder:** Verify an owned, nonactivating Windows portal receives the original Explorer data object and owns that drag before input releases the original Windows button. Verify AppKit starts a native drag from the still-live original viewer gesture and Finder requests both file and directory promises. Check the actual Finder folder and contents. A saved mouse event, a delayed synthetic drop, and manually dragging out of Union's staging folder do not satisfy this gate.

For both directions, separately check unchanged local drags, leave before readiness, Escape, pause or disconnect before release, and the absence of a delayed side effect. Do not enable either handoff from the offscreen results alone. No Explorer/Finder windows, live clipboard, input injection, capture, network listeners, Surface or VM were used in these checks.
