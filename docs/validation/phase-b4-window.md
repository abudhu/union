# B4 Mac window validation

**Placement and window chrome passed the Mac-only functional check. Close responsiveness did not pass and is deferred for this development checkpoint.** The checks used a solid blue reference in an owned test window, exercising the native viewer constructor and menu/close code without a Surface, live capture, credentials, network connection, or video decoder. They do not prove responsiveness during a paired session or exercise the focus lease.

## Functional evidence

- The right test window opened on the intended half; two chrome toggles preserved the content rectangle and layer, and Cmd+W closed it normally. The harness then opened a separate left window.
- The focused left window opened on the intended half. One toggle preserved the content rectangle and layer; Close Viewer while titled reached normal cleanup and returned exit `0`.
- The package tests and independent spec/quality review passed on the reviewed chrome candidate. `target/probes/phase-b4-window-chrome-parent-gates.json` identifies the exact build and test outputs. Native test artifacts and receipts are local, ignored files.

## Known issue: Close Viewer can beachball

**Reproduction in the owned-window probe:** Open the left window, choose **Union → Toggle Window Chrome** once, then choose **Union → Close Viewer** with the title bar visible. The operator saw the macOS spinning wait cursor after selecting Close Viewer on two runs. The window eventually closed both times; there was no confirmed permanent deadlock. Not yet reproduced in a live Surface-to-Mac session.

**What is known:** The close handler took about 11–14 ms once entered. The long span was in AppKit's `nextEventMatchingMask:…` before action entry, but it may include time spent tracking the menu. It is not a measurement from the click. Both exact-PID `/usr/bin/sample` attempts hit their internal time limit without emitting a stack, and sampling ended before close. There is no confirmed blocking call or verified fix.

**Local evidence:** `target/probes/b4-chrome-smoke-sh2ctv7f/timing/left-only/window-smoke-left-run01.json` and `stack-run01/receipt.json` under the same directory. Separate operator-observation receipts retain the beachball reports without rewriting the clean exit receipts.

**Disposition:** Proceed with the next focus-lease development slice without changing the existing view-only endpoint. Keep close responsiveness open for integrated Mac validation. If resumed, use a test that can distinguish menu tracking from a post-selection stall or capture the main thread during the actual close interaction. Do not repeat the same profiler attempt or modify the close handler based on these timings alone.

## Mac-only hover focus handoff

**Passed for one owned-window run.** The reviewed ARM64 `union-client-macos --probe-focus-window --hover` used only in-process peers on IPv4 localhost and disposable identities. Run 03 exited `0` in 8.761276 s without triggering the 55 s watchdog. It reported the matching client acknowledgement and host grant, an ordered local release, host lease clearance before expiry, and an accepted macOS activation request. Separately, the operator confirmed the chat regained focus without a click and before the test panel closed. The software report measures acceptance of the request, not the foreground observation.

Local ignored evidence: `target/probes/phase-b4-focus-hover-mac-run03.json` and `target/probes/phase-b4-focus-hover-mac-run03-operator.json`. The reviewed executable's SHA-256 is `5d41e80381fbe6cbf59df230ad3fef537d30eb25c2097ecafa6d91f56213dda3`; build and no-window gates are in `target/probes/phase-b4-focus-veto-diagnostics-gates.json`.

Run 02's intermittent focus veto did not recur; its cause is unknown. This does not verify the paired viewer, actual keyboard or mouse forwarding, every focus interruption, or the Close Viewer responsiveness issue above. `--connect-view` stays view-only. A later input milestone requires separate scope and opt-in for actual device/input tests.
