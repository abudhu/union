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

- **UAC stays enabled.** The goal is to review the genuine Windows prompt and personally choose Yes or No **inside Union on the Mac**, without touching the closed Surface. No automatic approval, credential collection or substitute confirmation. The operator has declined one prompt and approved one through Union, in the ARM64 VM and then on the Surface with its lid open. A closed lid is unverified.
- **Stage 1 addresses continuity, not remote approval.** When the ordinary Windows desktop is unavailable, stop capture and input, make the pause visible and keep the viewer connected where safe. Resolve the prompt locally on the Surface. Resume video only after verifying the original desktop and obtaining a fresh picture. Require deliberate re-entry and a fresh grant for control. If safety or cleanup cannot be established, end the session. This fallback still requires physical access.
- **Windows installation.** The [ARM64 development MSI](../README.md#windows-installer-for-an-existing-pair-experimental) passed VM install, idle launch and removal, then a short installed Surface session. The package is unsigned. Installing `2bfea12` over an older version broke the app on the Surface; 0.3.1 fixes the cause: installed over `2bfea12` in the VM, it left all 407 files in place and Union opened. That upgrade is untested on the Surface. Installing as administrator does **not** by itself grant the everyday streaming host control of elevated applications or secure-desktop prompts.
- **Test workflow:** after each verified trial build, stage the matched artifacts automatically and provide launch steps. Do not overwrite an outstanding attempt or start either endpoint. Live capture, input, clipboard use and device changes remain separate decisions.
- **Trial logs:** choosing `Union Desktop.json` enables shared diagnostics in its folder for that launcher run. Relaunching with a saved Mac alone keeps reports local. For “read the latest logs”, compare that folder's `Windows Trial.txt` with `~/Library/Application Support/Union/Last Trial.txt` on the Mac. Check times and frame counts before pairing them. `Windows Listener.txt` covers attempts without admission. Report missing or stale results rather than substituting an older trial.

### Top priority · genuine Windows consent with the Surface closed

**Host decision:** An optional Windows service is in scope. Keep the current
fast path for ordinary work. Do not run the whole network-facing host as
SYSTEM. A separately installed, signed service may manage local session
lifetime and revocation; it has no network listener, clipboard or permission
to approve prompts. Installing it does not itself provide secure-desktop UI.
[Windows isolates services from the interactive desktop](https://learn.microsoft.com/en-us/windows/win32/services/interactive-services).

Validate three capabilities separately. A successful install, a visible elevated
window and control of that window are different results. [Windows restricts input across
integrity levels](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput);
a returned count isn't proof the target processed an event.

1. **Ordinary interactive host (current).** Keep the WinUI launcher, pairing,
   transport, codec, clipboard and diagnostics unelevated. Pause on desktop
   switches. Never infer elevation solely from missed cursor movement. With
   the lid open, verify that both declining and accepting a local prompt
   return video; separately check typing in an ordinary editor.
2. **Administrator applications on the ordinary desktop (passed in the VM, not yet tested on the Surface).**
   Evaluate a separately installed, signed, local-only component for an
   explicitly authorized session, not elevation of the network host. No arbitrary
   commands, paths, credentials, clipboard or remote listener in that component.
   Bind any authorization to the approved user, interactive session, peer,
   desktop and current lease. Fail closed on lock, desktop change, stale picture,
   disconnect, process loss or incomplete release. Require a new local decision
   after any such loss. [Services live in session 0](https://learn.microsoft.com/en-us/windows/win32/services/interactive-services);
   a service interacting directly with the desktop is not the design.
   Before shipping, test in the disposable VM with two owned receiver windows
   (ordinary and elevated): deliberate switch both ways from the Mac, button and
   keyboard receipts in the intended window only, disconnect mid-drag, no replay
   after reconnect. Compare the receiver's observations, not just host counters.
3. **Windows consent desktop (separate unsolved requirement).** [UAC consent and
   credential prompts are distinct](https://learn.microsoft.com/en-us/windows/security/application-security/application-control/user-account-control/how-it-works).
   Do not change policy, synthesize approval or transmit credentials. Remain
   paused unless an officially supported, organization-authorized interactive
   path can preserve Windows' consent boundary. An administrator-app pass is
   not a remote-consent pass. Until then resolve prompts on the Surface.

**Acceptance gate:** From the Mac, read the actual Windows publisher and action,
personally decline once and approve once with the Surface closed, then verify
ordinary input returns with a fresh grant. Do not treat a desktop switch as proof
of UAC; lock and other interruptions can look the same. Minimize or quit during
the pause must not reveal stale video or replay input.

**Assessment · 2026-12-22:** [Findings, design and evidence](windows-consent-assessment.md).
An optional LocalSystem service now shows the genuine prompt in Union. The
operator declined and approved prompts from the Mac, in the ARM64 VM and on the
Surface with its lid open. After **Yes**, the elevated window kept the focus and
blocked all input from Union. Control–Escape then worked there to get back to
ordinary windows. An off-by-default switch to work in the elevated window itself
passed in the VM on 2026-12-23. Next: test it on the Surface, then a closed lid.

**Windows support check:** [Microsoft's secure desktop guidance](https://learn.microsoft.com/en-us/windows/security/application-security/application-control/user-account-control/how-it-works#securing-the-elevation-prompt)
rules out gaining access by simply elevating the viewer's host.
[UIAccess](https://learn.microsoft.com/en-us/windows/win32/winauto/uiauto-securityoverview)
is not a general remote-control entitlement. [Intune Remote Help's support matrix](https://learn.microsoft.com/en-us/intune/remote-help/plan#helper-and-client-modes)
lists attended Windows elevation from a native Windows helper, not a Mac.

**Union is the only Mac interface.** A separately installed Windows component
is acceptable. Switching to another remote desktop app, starting a second
stream or requiring a second sign-in is not. Any proposed component must
support the existing Windows 11 ARM64 console session, direct LAN operation
and personal consent under unchanged policy. The optional consent service has
done this in the ARM64 VM and on the Surface with its lid open.

**Embedded SDK assessment:** [RealVNC's SDK overview](https://www.realvnc.com/en/developer/docs/latest/overview.html)
explicitly distinguishes a user desktop that stops at elevation from a
console that includes Windows UAC screens. This is SDK documentation, not
a claim about the standalone viewer. Its [platform matrix](https://www.realvnc.com/en/developer/docs/latest/overview.html#supported-platforms)
lists Windows x64 for the server and macOS on Arm through Ventura, not
native Windows 11 ARM64 or the current Mac OS version. Its documented
[direct connection](https://www.realvnc.com/en/developer/docs/latest/overview.html#direct-tcp)
uses TCP, not Union's paired QUIC session. Don't adopt it on this evidence.
Before a trial, require confirmation that the supported SDK works on both
target platforms, permits personal Yes and No inside Union, and does not
require another remote session or extend access to lock or sign-in screens.

Test on the ARM64 VM first. The operator must read and answer the genuine
prompt in Union, not through the hypervisor console. Verify both outcomes,
switching between ordinary and elevated apps, and disconnecting while paused
without replaying input. Repeat on the Surface with its lid closed before
claiming success.

## Evidence and next decision

**Closed-lid blocker — elevation.** Investigate before relying on the extended session for daily work. A red border or a successful reconnect does not count as recovery. With the lid shut, the operator must be able to return to ordinary work from the Mac when an elevated window has focus, without replaying stale input. Separately verify interaction with an already elevated app and the ability to review and personally approve or decline the real UAC prompt. The earlier lid endurance pass did not test these cases. Keep UAC and the secure desktop enabled.

- **Desktop 0.3.0 · `8902e3a8`:** ARM64 Windows VM install and removal both exited 0. The installed Start shortcut opened WinUI with the cached synthetic Mac after the Downloads certificate was removed. Controller loss during review, relaunch and Forget were exercised without starting sharing. The Mac launcher and offscreen Metal scaling were checked separately. Verify the Surface upgrade, active Stop, idle Stop, shared reports, reconnect and extended use with the new pair. The VM run establishes none of those live results.
- **Installed Surface host · `661129a0`:** The first 47.4-second session ended with a clean Mac disconnect (1,105 frames). The supervised reconnect check then produced two Mac sessions with fresh grants. In the last session both sides reported 275 frames and one text transfer each way. Windows Stop ended the next idle listener without capture or input, preserving the session report. This older build reported idle Stop as a failure.

- **Desktop return vs. elevated apps:** `9930ffaa` completed five minutes with one desktop pause and return, no video restart and working text clipboard. While elevated PowerShell had focus, the operator could not click even ordinary windows remotely. Selecting ordinary PowerShell on the Surface restored control; refocusing the elevated window reproduced the loss. In a VM comparison, Windows refused to bring the test window forward even from an ordinary app. After a manual switch, the receiver got all 11 events while the elevated program remained open. Mac-only recovery remains unresolved.
- **Performance:** local stage p95 bounds and [camera analysis](../README.md#mac-app-and-display-controls-experimental) are available. No physical latency result yet.
- **Codec decision:** All 1,080 synthetic Surface pictures passed the live producer and hardware decoder. In live comparisons the operator could not distinguish text, scrolling or responsiveness. H.264 24, HEVC 16 and HEVC 24 closed normally; slowest recurring keyframes took 25.6, 73.1 and 68.7 ms respectively. Workloads differed. Keep H.264 at 24 Mbps and 60 fps as default. Six recurring IDRs consumed 22.7% of H.264 bytes but only 6/416 pictures. Even eliminating three at the peak cost would save at most 0.185 ms of observed encode work per picture before replacement costs. Keep the current schedule and recovery limits. Only reconsider after measuring actual longer-GOP output and latency on the Surface. P010 input failed; Main10 is not a live option.

- **Working in supervised runs:** native Surface capture and Qualcomm hardware H.264 encoding, paired LAN video and input, Mac hardware decoding, Metal Sharper Fit and a local cursor. This is not evidence of all-day reliability or sustained 60 FPS.
- **Closed-lid baseline · `c659f6a0`:** after the five-minute baseline, the 12-minute session and fresh one-minute connection both completed. The Mac acquired a new input grant on reconnect. Neither session reported video restarts, focus losses, host picture expirations or unresolved input. The long run had an unexplained 11.18 s gap between Mac enqueues; the operator reported no disruption. Record whether it recurs during active use before attributing a cause.
- **Closed-lid evidence:** [Gate A](validation/gate-a.md#surface-closed-lid-qualcomm-probe--passed-user-reported-execution) proved one captured and hardware-encoded frame with the lid closed. The new results cover two supervised interactive sessions, not automatic reconnection, wake from sleep or all-day reliability.

Keep this page current when the order, a decision or a milestone changes. Keep raw trial records and operator handoffs private. Distinguish operator observations, measured results and untested proposals.
