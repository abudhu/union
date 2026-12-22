# Union roadmap

**Approved order · 2026-12-21:** Stability → closed-lid validation → text clipboard → productization → performance.

## What daily use should feel like

Leave the Surface plugged in with its lid closed. Open Union on the Mac and see the live Windows desktop in a normal, resizable window on the right half of the ultrawide. Move the pointer into the picture to work in Windows. Move it out to work in macOS. Copy text in either direction without thinking about the network. A routine workday shouldn't require a terminal, retyping connection details, restarting five-minute trials or reaching for the Surface.

Responsiveness and readable text matter together. Prioritize **Sharper Fit** with the whole desktop visible, a local cursor and a choice of borderless or titled windows. Pixel Perfect and panning are secondary. Rust, Metal, Direct3D and codec choices are means to that experience, not product requirements.

Teams runs on the Surface with the camera and microphone connected directly to it. No Mac camera or microphone forwarding is needed. Defer Teams-specific tuning and testing unless a problem appears in normal use.

## Development sequence

| Order | Work | What proves it |
| --- | --- | --- |
| 1 · Baseline passed | **Stability.** The supervised five-minute run completed with clean shutdown and no unresolved input. | Separately exercise interruptions: a neutral hover can recover on a fresh displayed picture and a new grant; a click, drag, held key, explicit pause or focus change cannot be silently replayed. Verify protected-desktop handling separately. |
| 2 · Passed | **Closed-lid validation.** The ARM64 Surface maintained 2496 × 1664 through both sessions. | The operator confirmed the lid stayed closed for the full 12-minute test, the reconnect and the one-minute follow-up. Both sessions completed cleanly. |
| 3 · Passed | **Clipboard.** Opt-in, bidirectional plain text between native Mac and Windows apps. | Operator confirmed text copy/paste. Both endpoints recorded one Mac → Windows and two Windows → Mac transfers with no rejections on `9930ffaa`. |
| 4 · Current | **Productization.** Make the Mac app and Windows host practical for everyday use. Review background host operation and saved pairing. | A normal launch needs no shell or repeated address entry. Verify reconnect, user-controlled disconnect, clear connection/input state and a full workday without a trial cutoff. Reconnection must not silently restore input permission. |
| 5 | **Performance.** Reduce total response time without sacrificing stability or small-text clarity. Keep collecting comparable measurements throughout stages 1–4. | Measure from physical input to the visible result on the Mac. The [original target and method](../.hermes/plans/2026-12-14_102846-lean-native-remote-desktop.md#latency-procedure) are p95 ≤75 ms over at least 100 interactions. Compare capture, encode, transport, decode and presentation separately; final RTT is not one-way delay. |

**Later, not part of the first clipboard milestone:** image clipboard, file and directory copy/paste, native Finder ↔ Explorer drag-copy, Windows playback audio, Mac menu-bar integration and adaptive resolution or scaling. File sharing needs separate controls for each direction; copies must leave originals intact.

## Decisions and open questions

- **UAC stays enabled.** The goal is to review the genuine Windows prompt and personally choose Yes or No **inside Union on the Mac**, without touching the closed Surface. No automatic approval, credential collection or substitute confirmation. The VM consent test exercised only the hypervisor's console. Remote consent through Union is unverified.
- **Stage 1 addresses continuity, not remote approval.** When the ordinary Windows desktop is unavailable, stop capture and input, make the pause visible and keep the viewer connected where safe. Resolve the prompt locally on the Surface. Resume video only after verifying the original desktop and obtaining a fresh picture. Require deliberate re-entry and a fresh grant for control. If safety or cleanup cannot be established, end the session. This fallback still requires physical access.
- **Windows installation.** The [ARM64 development MSI](../README.md#windows-installer-for-an-existing-pair-experimental) passed VM install, idle launch and removal, then a short installed Surface session. The package is unsigned; upgrades remain unverified. Installing as administrator does **not** grant the everyday streaming host control of elevated applications or secure-desktop prompts.
- **Test workflow:** after each verified trial build, stage the matched artifacts automatically and provide launch steps. Do not overwrite an outstanding attempt or start either endpoint. Live capture, input, clipboard use and device changes remain separate decisions.
- **Trial logs:** save Windows diagnostics in the same versioned folder as `commands.txt` on success or failure. For “read the latest logs”, compare that build's `Windows Trial.txt` with `~/Library/Application Support/Union/Last Trial.txt` on the Mac. Check times and frame counts before pairing them. Report missing or stale results rather than substituting an older trial.

## Evidence and next decision

**Closed-lid blocker — elevation.** Investigate before relying on the extended session for daily work. A red border or a successful reconnect does not count as recovery. With the lid shut, the operator must be able to return to ordinary work from the Mac when an elevated window has focus, without replaying stale input. Separately verify interaction with an already elevated app and the ability to review and personally approve or decline the real UAC prompt. The earlier lid endurance pass did not test these cases. Keep UAC and the secure desktop enabled.

- **Installed Surface host · `661129a0`:** The first 47.4-second session ended with a clean Mac disconnect (1,105 frames). The supervised reconnect check then produced two Mac sessions with fresh grants. In the last session both sides reported 275 frames and one text transfer each way. Windows Stop ended the next idle listener without capture or input, preserving the session report. The idle stop is still reported as a failure; distinguish it from an interrupted active session. Extended use and Stop during active control remain unverified.

- **Desktop return vs. elevated apps:** `9930ffaa` completed five minutes with one desktop pause and return, no video restart and working text clipboard. While elevated PowerShell had focus, the operator could not click even ordinary windows remotely. Selecting ordinary PowerShell on the Surface restored control; refocusing the elevated window reproduced the loss. In a VM comparison, Windows refused to bring the test window forward even from an ordinary app. After a manual switch, the receiver got all 11 events while the elevated program remained open. Mac-only recovery remains unresolved.
- **Performance:** local stage p95 bounds and [camera analysis](../README.md#mac-app-and-display-controls-experimental) are available. No physical latency result yet.
- **Codec comparison:** All 1,080 synthetic Surface H.264 and HEVC Main pictures passed the live producer's normalization and Mac hardware decoding. At 16 Mbps HEVC used 30% fewer bytes than H.264 at the same target. At 24 Mbps its slowest post-startup IDR took 66.7 ms to encode; a predicted picture also took 62.6 ms. Keep H.264 at 24 Mbps as the Windows app default pending a [supervised live comparison](../README.md#comparing-live-video). P010 input failed; Main10 is not a live option.

- **Working in supervised runs:** native Surface capture and Qualcomm hardware H.264 encoding, paired LAN video and input, Mac hardware decoding, Metal Sharper Fit and a local cursor. This is not evidence of all-day reliability or sustained 60 FPS.
- **Closed-lid baseline · `c659f6a0`:** after the five-minute baseline, the 12-minute session and fresh one-minute connection both completed. The Mac acquired a new input grant on reconnect. Neither session reported video restarts, focus losses, host picture expirations or unresolved input. The long run had an unexplained 11.18 s gap between Mac enqueues; the operator reported no disruption. Record whether it recurs during active use before attributing a cause.
- **Closed-lid evidence:** [Gate A](validation/gate-a.md#surface-closed-lid-qualcomm-probe--passed-user-reported-execution) proved one captured and hardware-encoded frame with the lid closed. The new results cover two supervised interactive sessions, not automatic reconnection, wake from sleep or all-day reliability.

Keep this page current when the order, a decision or a milestone changes. Keep raw trial records and operator handoffs private. Distinguish operator observations, measured results and untested proposals.
