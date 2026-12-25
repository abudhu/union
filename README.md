# Union

A lean native remote-desktop project for a **Windows 11 ARM64** work PC and an **Apple Silicon Mac**: a half-screen bordered/borderless Windows view, one keyboard/mouse, and native text/file clipboard and drag-copy integration.

See the [Union roadmap](docs/roadmap.md) for the approved development order, latest Surface trial, closed-lid acceptance test and open design decisions.

## Status: paired video and supervised interactive control verified at a 30 FPS ceiling

[Phase A native feasibility](docs/validation/gate-a.md), [B1 loopback pairing](docs/validation/phase-b1-pairing.md), and [B2 loopback session transport](docs/validation/phase-b2-session.md) have passed. Control, text, images, files and Windows playback have separate opt-ins on both devices. See the [implementation plan](.hermes/plans/2026-12-14_102846-lean-native-remote-desktop.md) for what remains.

In a five-minute GPU control trial, the Surface published 4,077 frames at
2496 × 1664. The Mac hardware-decoded and enqueued all of them. The operator
confirmed input resumed after an interruption without leaving the picture.
Both endpoints exited `0` with no outstanding Windows input. This was a mix
of motion and idle time, not a sustained frame-rate or latency test.

[Revised B3 paired video trial](docs/validation/phase-b3-local-video.md#paired-pipeline-live-view) passed with both endpoints exiting `0`. At 2496×1664, the Surface published 1,666 hardware-encoded H.264 frames in 60.000632 seconds (27.77 frames/s on average). The Mac hardware-decoded and enqueued all 1,666. This was view-only; it did not measure display or input latency, exercise recovery, or establish sustained closed-lid operation.

[B4 Mac window checks](docs/validation/phase-b4-window.md) verified half-screen placement, chrome toggling without moving the content, and eventual close in a Mac-only probe. The [Close Viewer beachball](docs/validation/phase-b4-window.md#known-issue-close-viewer-can-beachball) remains open; paired-view responsiveness was not tested.

[B5 Windows lock check](docs/validation/phase-b5-windows-lock.md) verified that a real Windows lock stopped one authenticated localhost session and completed native cleanup. Capture and input forwarding were disabled for that check.

[B5 Shift-release check](docs/validation/phase-b5-windows-key-release.md) passed once in a Windows ARM64 VM: its test window received one Left Shift down/up pair and the local session finished with no keys owed. This was not a network disconnect or paired input test. A subsequent isolated Windows test window received a drag, right click, scroll, Shift+A and the final Shift release on session retirement (11/11 events, exit 0). That local test used a fixed script, not the live viewer.

[B5 paired Shift tap](docs/validation/phase-b5-paired-shift-tap.md) passed in the isolated Windows ARM64 VM both from the Mac lab button and, in a [separate run](docs/validation/phase-b5-paired-shift-tap.md#paired-physical-tap-unionkey2), from the physical Mac Left Shift key. Windows matched the ordered press and release at the exact test window; both sides shut down cleanly. The normal viewer stays view-only. Held-key release after an abrupt disconnect remains unverified on the Surface.

## Plain-text clipboard (experimental)

Sharing is **off for every new session**. Use it only with approved devices and
disposable text. While enabled, new plain-text copies from **any app** in an
allowed direction automatically replace the receiving clipboard, even with
the pointer outside the viewer. This can include passwords. The last write
stays on the receiving device after disconnect. Union does not keep a history
or include clipboard contents in reports. Other clipboard apps can still
observe the system clipboard.

- On Windows, add `--clipboard to-mac`, `--clipboard to-windows` or
  `--clipboard both` before `--seconds` or `--until-disconnect` on
  `--serve-control`. The host sets the maximum permission.
- In Union.app select **Interactive**, check only the desired directions
  (**Mac → Windows**, **Windows → Mac**), then review and confirm. For the
  CLI use the same direction names with `--connect-control` before `--json`.
  Only directions selected on **both** machines are enabled.
  Neither view-only command accepts a clipboard option.
- Connect first, then copy. Old clipboard contents are not published on
  connection or resume. Use **Command–C/V** in Mac apps and **Control–C/V**
  inside the green Windows picture. If an immediate Control–V is blocked
  while a copy is being acknowledged, release it and press it again. Union
  never types the clipboard into the foreground app for you.
- **Control–Option–Escape** in the active viewer pauses input and sharing.
  Move out and back in, wait for green and make a fresh copy. Leaving the
  picture by itself releases input, not clipboard permission.
- This option shares plain text only, up to 32 KiB of UTF-8 including line
  breaks. No formatted text, embedded NUL or truncation. If two copies race,
  make a fresh copy in the intended direction.

For a supervised check, start with different disposable text on each side.
Confirm it stays local on connection. Copy multiline Unicode twice from
TextEdit to Notepad, then reverse the direction. Check that neither copy
echoes. Pause, change the Mac clipboard and verify the change did not
cross during pause or on resume. Copy again after green, then let the
session end. Check `live_view.clipboard` on Windows and the Mac Clipboard
summary: sent counts acknowledged offers, received counts native writes,
not application pastes. A successful video trial alone does not prove text
sharing. Test reconnect and each one-way setting in new approved sessions.

## File clipboard (experimental)

File clipboard is off by default and independent of plain text. In **Interactive**,
select the same **File clipboard** direction on both devices before approving.
Both builds must support it. A reconnect needs fresh approval on both devices.
For the CLI, add `--file-clipboard to-mac`, `--file-clipboard to-windows`, or
`--file-clipboard both` after any `--clipboard` option and before the duration
or `--json`. View only does not support it.

1. Copy files or folders in Finder or Explorer. On that same device, choose
   **Send copied files** in the Union File Clipboard panel. No clipboard file
   selection is sampled or sent automatically.
2. In the receiving panel, review the count and size and choose **Accept incoming
   files**. The receiver saves copies to its local Union Received Files folder.
   **Cancel receiving** declines the offer or cancels an incomplete copy.
3. After verification, choose **Put received files on clipboard**, switch to a
   destination folder in Finder or Explorer, then press **Command–V** or
   **Control–V**. Union does not paste or inject keys. Use Copy, not Cut.

The limit is 1,024 entries including folders, up to 32 levels deep and 1 GiB
per offer. Links, special files, reparse points, network paths and nonportable
names are rejected. Nothing is silently renamed or overwritten by Union.
Cancel, a lost connection, a Windows desktop interruption, a video restart
or the Mac pause chord stops an incomplete copy; sharing does not resume in
that session after an interruption. Complete copies stay in
`~/Library/Application Support/Union/Received Files` on Mac or
`%LOCALAPPDATA%\Union\Received Files` on Windows. Remove them manually only after
pasting and when nothing still references them. Ordinary Finder or Explorer
collision handling applies to the eventual native paste. Live two-device
Finder↔Explorer paste is not verified by the offline checks.

## Image clipboard (experimental)

Select the desired **Images** directions in both launchers before starting
Interactive. The Windows launcher requires a new review after disconnect.
For CLI sessions add
`--image-clipboard to-mac`, `to-windows` or `both` to the control commands;
on Windows place it before the duration option. Only matching directions
opted into on both devices work. Plain-text
sharing is a separate choice. An older peer can still share text but not images.

Copy after both ends have joined, wait for the receiving clipboard to update,
then paste in an image-capable app. New supported images copied from any app,
including screenshots, can replace the receiving clipboard even when the
pointer is outside the viewer. Use nonsensitive images. **Control–Option–Escape**
pauses sharing; after a fresh input grant, copy again. Preexisting images and
copies made during a pause are not sent on resume. Disconnect drops transfers,
not the last clipboard contents. Union does not store or log the images.
Other apps can still observe the receiving system clipboard.

Supported sources: PNG or single-image TIFF on Mac; registered PNG or common
24/32-bit DIB on Windows. Union sends a single metadata-free PNG, limited to
512 KiB encoded, 4,096 pixels on either side and 4,194,304 total pixels.
Unsupported or oversized images are skipped, not resized. This is not file
transfer, and receiving an image is not proof that an application pasted it.
If copies race, make a fresh copy in the intended direction.

A copied file selection is never treated as image or text; a clip advertising
supported image formats and text follows only the image path. No automatic
fallback publishes the text representation if image sharing is off.

## Windows playback audio (experimental)

Off by default. In the Windows launcher enable **Share Windows playback**
before **Review sharing**. In Union.app select **Interactive** and enable
**Play Windows audio on this Mac** before confirming. Both endpoints must
opt in. A matched build can also use `--playback-audio` on both paired
control commands: on Windows put it after any `--clipboard` option and
before the session duration; on Mac specify it before `--json`, optionally
with `--audio-volume 0..100` and `--audio-muted`.

This mirrors the Windows default playback output, including playback from
other apps, calls and notifications. Windows local playback is unchanged.
There is no Mac microphone, camera or device forwarding. Mac **Mute Windows
audio** and **Volume** apply to Union only; mute does not stop Windows
from sending. To stop audio sharing, end the session. Audio ends on
Windows desktop loss or disconnect, stays off on reconnect and requires a
new explicit approval on both endpoints. On Windows stop and review sharing
again before opting in. An incompatible peer or unsupported endpoint mix
format leaves the session silent without interrupting video. Supported mixes
are mono or stereo, 8–48 kHz, signed 16-bit or 32-bit float PCM.

Validation uses synthetic samples and offline rendering only. Real endpoint
latency, native capture and audible output are unverified.

## Paired control (experimental)

`--serve-view` and `--connect-view` remain read-only. For a supervised
five-minute trial use the existing paired identities, independently checked
certificate pins, distinct private IPv4 addresses and an approved port.
Start Windows first, then connect from the Mac within 120 seconds:

```text
union-host.exe --serve-control <HOST_IPV4:PORT> <MAC_IPV4> <MAC_PUBLIC_CERT> <MAC_SHA256> --monitor-index 0 --seconds 300 --json
union-client-macos --connect-control <MAC_IPV4> <HOST_IPV4:PORT> <HOST_PUBLIC_CERT> <HOST_SHA256> --placement right-half --json
```

`--serve-control` accepts `--seconds 1` through `--seconds 720`. Omit the
option for 60 seconds. Admission time is separate from capture time. Runs
under 60 seconds are diagnostics, not full trials. View-only capture remains
limited to 60 seconds.

For the supervised closed-lid check, use matching builds on AC and the
existing approved power settings. The 720-second option leaves two minutes
to establish video and close the lid around a ten-minute working interval.
Note when the lid closes. Check typing, scrolling, idle, resumed motion
and clean shutdown. A reconnect is a **new** authorized host session and
Mac confirmation, never a continuation of the old input grant. Do not
change sleep, display or security settings to force a pass.

For a GPU input trial, insert `--gpu-input` immediately after the monitor
index on `--serve-control`. This requires the capture device to convert
BGRA to limited-range BT.709 NV12 and the hardware encoder to accept DXGI
surfaces. It fails rather than switching to CPU conversion. Without the
flag, conversion uses CPU staging. Both paths default to hardware H.264.
For HEVC Main, use `--gpu-input --codec hevc --fps 60 --mbps 16` and
the updated Mac viewer. The Mac selects its hardware decoder from the
stream; an unsupported codec fails rather than falling back to software.
The Surface completed a five-minute 2496 × 1664 GPU trial with 3,795
hardware H.264 frames decoded and enqueued on the Mac. This is not a
measurement of end-to-end latency or proof of support on other devices.

For the experimental 60 FPS ceiling, use
`--monitor-index 0 --gpu-input --fps 60 --seconds 300 --json` on the host.
Use the matching Mac build with the same `--connect-control` command.
Omit `--fps` to retain the 30 FPS ceiling. The 60 FPS mode requires both
encoder media types to confirm 60 Hz. It does not silently switch to 30.
With `--gpu-input`, add `--mbps 8`, `12`, `16`, `24` or `40` after the frame
rate. The default is 8 Mbps. A higher target must be confirmed by the
encoder; it is not a guarantee of measured bandwidth. In the 60 FPS GPU
mode, `live_view.pipeline_prefetches` counts copies of the next picture
completed while the encoder was busy, not additional frames displayed.
Use `--local-cursor` after the bitrate to omit the captured pointer and use
the Mac pointer with Windows system shape hints. Custom cursors use the arrow.

During a sustained drag or scroll, compare `live_view.timing.publish_cadence`
on the host and `viewer_timing.enqueue_cadence` on the Mac.
`peak_frames_in_one_second` reports the busiest completed one-second window;
`longest_run_ge_55_fps_seconds` counts consecutive full seconds with at least
55 frames each. Windows start independently at each endpoint's first frame.
A later frame closes each interval; the unfinished tail is excluded.
Neither `verified_encoder_fps` nor a successful run proves sustained
throughput or physical display rate.

The Windows command authorizes **desktop-wide keyboard and mouse input** from
that Mac. The monitor selects the picture and pointer bounds, not a keyboard
recipient: typing goes to the current Windows foreground app. Use an ordinary
non-elevated session, a trusted Mac and disposable text in a blank editor.
Keep sensitive windows closed and leave the Windows keyboard and mouse idle.
Do not change security or firewall settings to make the trial work.

Start with the pointer outside the picture. Move in and wait for green, then
click, type, scroll or drag. Control shortcuts go to Windows; Command stays on
the Mac. Moving out releases input without closing the video. Returning focus
to the previous Mac app is best effort; click it if necessary.
Control–Option–Escape pauses until you leave and re-enter. Command–W ends the
trial early. A video restart releases control. If you were hovering in
the focused picture with no buttons or keys held, keep the pointer
inside and wait for green. Otherwise leave and re-enter the new picture.

If the pointer stays inside the focused picture and no keys or buttons
are down, an orange border means input is paused. Union waits for a newer
picture and a new Windows grant before returning to green automatically.
Keystrokes and clicks during a pause are never replayed. If you click,
type, change focus or leave during the pause, move out and back in to
request control again. `hover_resume_requests` counts automatic requests,
not Windows grants.

**Windows desktop interruptions are different.** If the ordinary desktop
stops accepting input (for example, when a UAC prompt appears), the
interactive host suspends capture and input. The matched Mac viewer covers
the picture with a pause message, even when the pointer is outside the
window. Handle the prompt **on the Surface**, unless the optional
[permission prompt service](#windows-permission-prompts-in-union-optional)
is installed. Leave UAC enabled.

The trial clock keeps running. Once the original desktop returns and a
fresh picture appears, move the mouse inside the already focused picture
or click once to request control. A stationary pointer never resumes input.
If focus changed, move out and back in. Wait for green before clicking or
typing. The old grant cannot resume automatically. Test with an ordinary
window such as Notepad. While an elevated app has focus, Windows ignores
all input from Union. Press **Control–Escape** on the Mac to open Start,
then select an ordinary window. To work in the elevated app itself, see
[administrator windows](#administrator-windows-optional).
The trial report separates requests, grants and input frames sent after
the last desktop pause. Compare with Windows `inserted_after_return`;
insertion is not proof that a particular app received an event.
`return_effects` separates Windows move, button-down and keyboard-down
records. A later check compares a recent settled move with the Windows
cursor (within two pixels per axis). Only totals are reported. Pause briefly
after moving; continuous motion can leave no settled samples. An application
that confines the cursor or local mouse activity can change the result.
`Max reveal wait` measures from the first eligible replacement submission
to the Mac observing and uncovering it, excluding time spent at UAC.
The session can still end if Windows closes the capture item, eligibility
is uncertain, a key or button cannot be safely released, or a deadline
expires. Use the matching host and viewer builds for this test.

If a picture goes stale during a drag, Windows releases held input rather
than continuing the drag blind. Video can continue. Release the mouse,
move outside the picture and re-enter after motion resumes. Check
`live_view.input.picture_expirations` for observed stale pictures.

After the first picture, the interactive session can wait for changes on
a still desktop. No stopwatch is required. A quiet interval prompts a
fresh capture request for the same display. Neither that request nor a
network keepalive authorizes input. Only a new picture can restore picture
freshness. If the video stream restarts while the desktop is still, Union
keeps requesting a new capture within the recovery deadline. The trial
still ends at its original deadline.

If an established video frame exceeds its 250 ms age limit while being
written, the host can abandon the stream and restart with a fresh keyframe.
The same bounded recovery applies whether the timer or the writer detects
expiry. If the hardware encoder accepted an input but its picture expired
before output was reported, the host can instead discard that input and
restart. There are at most two replacement streams. Normally the second
requires at least one second of published frame intervals on the first
replacement and either a pending write timeout or the same encoder expiry.
In Interactive mode, if the first replacement's initial keyframe expires
during the write, Union can spend the remaining stream within the **original**
five-second recovery deadline. The Mac must have accepted the interrupted
stream without receiving a complete picture, retire it, and verify the next
notice before accepting the last stream. If the replacement
encoder's first input expires before any output or configuration is sent,
Windows can close that encoder and start a fresh one **once** on the same
stream. This uses a newer capture within the original five-second recovery
deadline. No picture is replayed, and neither a failed connection nor a
partially written keyframe is retried.

In Interactive Sharper Fit, the Mac can decode the next picture while Metal
works on the previous one. `decoded_ahead_of_enqueue` counts pictures decoded
without waiting for that prior enqueue acknowledgment on the final stream.
Compare it with `viewer_timing.receive_to_submit` to check decoder queueing;
neither measures display latency. If a menu or another Mac UI operation
blocks playback, Interactive can skip displaying older decoded pictures to
catch up, but still decodes the video in order. `replaced_completed_images`
counts those replacements on the final stream. View only still requires
every picture to be enqueued.

To check idle behavior, leave a nonsensitive desktop unchanged for three
minutes during a five-minute run, then resume moving windows and typing.
Compare `live_view.timing` on Windows (capture gaps, copy, input preparation,
encoding and local publication) with `viewer_timing` on the Mac (receive
queue, decode, enqueue spacing and final QUIC round trip). Windows averages are `total_us`
divided by `count` when nonzero. Idle gaps include time without motion;
compare active work separately. These local measurements are not
input-to-display latency or proof of visible frames.

Check that Windows responds, the Mac regains local typing on exit, and no
key stays down. `live_view.input` reports Windows insertion and cleanup counts,
not delivery to an app. A nonzero `unresolved` means a release could not be
confirmed; stop and check the Windows keyboard and buttons locally. A clean
video run with zero input does not establish remote control.

## Mac app and display controls (experimental)

Use a matched host and viewer. In Union.app enter the Windows address and
port, this Mac's wired IPv4 address, the Windows public certificate and
its independently verified fingerprint. A remembered peer does not grant
control. Select Interactive and confirm each session for `--serve-control`;
View only requires `--serve-view`. Each host process accepts one session.

For a foreground interactive session with no five-minute trial cutoff, use
`--until-disconnect` **instead of** `--seconds N` with Union.app. Disconnect
in the launcher or close the viewer with Command–W. Ctrl+C on Windows is an
emergency stop. A disconnect is not a successful timed video trial. The
CLI viewer keeps its timed limit. Do not leave control running unattended.

### Windows installer for an existing pair (experimental)

The ARM64 MSI installs **Union** in the Start menu and the WinUI 3 app,
its private runtime, the desktop controller and the streaming host in
Program Files. Approve installation only on a device that permits this build.
The development MSI is unsigned. It does not open a
firewall port, start sharing or change UAC. The primary **Consent** package
includes the Windows permission prompt service. The separate **Standard**
package omits it and removes it when upgrading a Consent installation.
The new executable path may need separate network approval. If
Windows or policy blocks it, stop. Do not change protections to continue.

1. Close any old Windows host and Union itself. Install
   `Union-Setup-arm64-Consent.msi`. From 0.3.1 it can replace an older version directly.
   If Union does not open afterwards, uninstall it and install again;
   uninstalling keeps the pairing. Then open
   **Union** normally, not as administrator. Use the Windows account that
   paired with the Mac. Put the existing `mac.union-peer` in
   `%USERPROFILE%\Downloads` for import. No private key belongs in the setup folder.
2. **Choose profile** → `Union Desktop.json`. Check both addresses and
   independently compare the entire Mac fingerprint before saving.
   The profile has only `bind` (private IPv4:port), `mac` (another private
   IPv4) and `pin` (64 hex digits). It grants no permissions.
   The verified public certificate and connection are saved locally. Subsequent
   launches do not need Downloads or the share. **Connection details** shows
   the pin and report destination. **Forget this Mac** on the connection card
   clears the cached peer and video settings, not your original certificates
   or reports.
3. With only the built-in panel active and no sensitive content visible,
   choose H.264 or HEVC (H.265 Main), 12/16/24 Mbps and 30/60 fps. The
   launcher defaults to H.264, 24 Mbps, 60 fps. These settings stay fixed
   through reconnects. **Stop sharing** to change them. Both codecs
   require GPU conversion and hardware encoding and decoding. Leave
   **Plain text**, **Images**, **File clipboard** and **Windows playback** off unless
   opting into each separately. Choose the exact clipboard directions, then
   **Review sharing**. Review the desktop, clipboard and report destinations.
   Approved video settings are remembered. Clipboard and playback permissions
   apply only to the first admitted session, and only if the Mac also opts in.
   **While Union is open** is selected by default. Start sharing once per
   Windows launch. Connect at any time, even when Union is minimized. After
   disconnecting, wait for **Waiting for Mac** and reconnect as often as needed.
   **Bounded sessions** still limits sharing to eight sessions and two minutes
   to connect each time. Confirm only while supervising both devices.
   Wait for **Waiting for Mac**
   before connecting in Union.app. A paired Mac can control the entire desktop.
4. **Stop sharing** or close the Windows window to end the group. Minimizing is not
   stopping. The title bar and notification-area tooltip distinguish waiting,
   sharing, retrying, saving and stopping. Click the Union notification icon,
   or focus it with **Windows–B** and press Enter, to restore the window. Press
   Alt to show access keys: **S** reviews or stops sharing, **P** chooses a
   profile, **D** opens connection details and **F** reviews forgetting the Mac.
   Each connection needs fresh approval on the Mac. To enable any clipboard
   format or audio again, stop and review on Windows. An unresolved input
   release, desktop change, failed authentication or failed local report save
   prevents automatic recovery. While open, verified network interruptions
   retry with a delay of up to eight seconds. A failed shared report copy
   switches to local reports only. Check any unconfirmed exit on Windows before
   retrying. Without the optional permission prompt service, respond to UAC
   on the Surface.
5. `%LOCALAPPDATA%\Union` holds the profile, `Last Trial.txt` (last admitted
   session), `Previous Trial.txt` and `Last Listener.txt` (no admission). Choosing a profile also
   enables `Windows Trial.txt` and `Windows Listener.txt` in the selected
   folder for this app launch only, as shown at confirmation. Select the
   profile again after relaunch for shared logs. Idle waits cannot overwrite
   the last admitted report. Uninstall through **Settings → Apps → Installed
   apps**. Per-user files and existing pairing credentials are not removed.

See the [daily endurance gate](docs/validation/daily-endurance.md) for the
virtual workday checks and how to compare paired stall and shutdown reports
from a later supervised session.

To package on a build machine, use the [ARM64 cross-build environment](docs/validation/windows-cross-build.md#rebuild-from-reviewed-source)
with `--bins`. When cross-building from macOS, add
`--config 'profile.release.build-override.strip="none"'` to keep the host
procedural macros loadable. Put `union-desktop.exe`, `union-host.exe` and `union-consent.exe` in a
fresh `PAYLOAD_DIR`. On macOS with Xcode, a .NET 10 or newer SDK and NuGet
access, run from the repo root:

```sh
xcrun --sdk macosx swift apps/icon.swift target/branding
dotnet publish apps/windows/Union.csproj --artifacts-path target/windows-dotnet -c Release -o PAYLOAD_DIR/UI
cargo test --locked --manifest-path tools/union-msi/Cargo.toml --test package
cargo run --locked --release --manifest-path tools/union-msi/Cargo.toml -- PAYLOAD_DIR Union-Setup-arm64-Consent.msi --consent-service
```

Use a new output file. This command builds an unsigned development MSI, not
an approved release. Keep the profile separate from the MSI. See
[Package and verify Union releases](docs/packaging.md) for signing, ARM64
MSI upgrade checks and the manual update workflow.

### Windows permission prompts in Union (Consent package)

With this service installed, a Windows Yes/No permission prompt appears in the
Union picture and you answer it from the Mac. **Yes and No both passed in the
ARM64 VM and on the Surface with its lid open. A closed lid is untested.**

For the separate `Standard/Union-Setup-arm64.msi` build, omit both
`union-consent.exe` and `--consent-service`. Choose the intended package
before installing: a different variant at the same version is not an upgrade.
Upgrading to the standard package or uninstalling Union removes the service.

- The picture is covered while Windows switches to the prompt. When the prompt
  appears, move or click inside the picture and wait for green, then answer.
  The previous grant does not carry over, in either direction.
- Only the pointer, the left button, Enter, Escape, Tab, Shift and the arrow
  keys reach a prompt. **Prompts that ask for a password or PIN cannot be
  completed from the Mac.** The lock and sign-in screens are never shown.
- Disconnecting never answers. The prompt stays on Windows until you answer it
  there or it expires, normally after two minutes.
- An approved app runs as administrator. Use **Control–Escape** to get back to
  an ordinary window, or turn on the option below to work in it.

The service runs as LocalSystem. It has no network access of its own, accepts
only the installed `union-host.exe` in the signed-in session, and never answers
by itself. **Installing it is the security decision.** Anyone who controls the
paired Mac during a session could approve an administrator prompt. So could
malware running as you on the PC, by misusing the host program, even while
sharing is off. Install it only on a PC whose administrator allows that. See the
[assessment](docs/windows-consent-assessment.md).

### Administrator windows (optional)

**Control administrator windows** on the Windows app lets the Mac type and click
in apps that already run as administrator, such as an elevated PowerShell. It
needs the permission prompt service. **Passed in the ARM64 VM with a test
window running as administrator. Not yet tested on the Surface.**

- It is off for each new approval. Turn it on before **Review sharing**. It
  resets after the first admitted session, like the other optional permissions. On the command
  line, add `--administrator-windows` before the duration.
- If the service is missing or stops, control pauses briefly and then continues
  in ordinary windows only. A key or button held in an administrator window at
  that moment can stay down until the service is back or an ordinary window has
  focus. Press **Control–Escape** to get to one.
- It works only while UAC dims the screen for prompts, the Windows default.
- **The switch is not a security boundary.** Once the service is installed,
  malware running as you could use this route without a permission prompt,
  even with the switch off.

On the Mac, **Change…** opens the pairing editor. A desktop build keeps its
packaged Windows fingerprint pinned. Changes are remembered only after
admission; resetting returns to the packaged peer. The toolbar includes session
details and report location. On macOS 26 and later, AppKit supplies Liquid
Glass for session controls, never over the remote picture.

The macOS menu bar shows Union's connection state and Windows address.
Choose **Connect…** (or **Reconnect…** for a previously used pairing) to
open the same confirmation as the launcher; nothing connects until you
confirm. **Disconnect** also works while Union is connecting. The launcher
steps aside when a viewer is admitted. Use **Open Launcher** from the menu
bar, or click Union in the Dock, to see it again. Closing the launcher does
not close the viewer or quit Union. Choose **Quit Union** from the menu bar
to quit the launcher and disconnect its viewer.

### Supervised desktop sessions

The installed Windows app starts a foreground host without a five-minute
cutoff. **While Union is open** keeps the approved, paired listener available
while you stay present. This is not unattended access. The Mac starts
each connection with both clipboard directions off.

- Union for macOS defaults to **View only**. After you select **Interactive**,
  approve it, and Windows admits the session, **Reconnect…** (in the launcher
  or Session menu) disconnects first, then asks for fresh approval with
  clipboard off. No packaged pairing is required. **Cancel Reconnect**
  cancels the follow-up, not the disconnect. To choose clipboard sharing
  again, start a new approval on Windows and select directions on the Mac.
- With the Mac title bar on, use the yellow button or Command–M to minimize.
  The session stays connected and clipboard settings stay in effect. Keyboard
  and mouse control are released. Restore from the Dock and move back into
  the picture or click to request control again.
- **Disconnect**, closing the viewer, or quitting it normally (Command–Q or
  Dock → Quit) never starts another viewer. Reopen Union to reconnect.
  Mac sleep requests disconnect and cancels pending reconnects. After a
  verified transport timeout, the launcher can offer a fresh confirmation;
  it never dials on its own. Wait for **Waiting for Mac** before confirming.
  In **While Union is open** mode, Windows can reopen the listener after a
  verified transport timeout or resume, with at most five retries (1, 2, 4,
  8 and 8 seconds) without a clean disconnect. The Windows app must remain
  open and the original ordinary desktop and built-in display must be
  available. A forced host exit is not verified teardown. The sharing host
  does not start at login or run as a service. Long idle, Wi-Fi interruption,
  abrupt exit, and sleep/resume with the Surface lid shut still need a
  supervised check on the matched builds.
- Test past both the five- and twelve-minute marks, with movement and idle
  stretches. Reconnect once and verify the old session cannot send input,
  the selected display mode and window return, and clipboard is off.
  End with Disconnect and check that Windows has no held inputs. A simulated
  workday does not establish all-day native reliability.

In the viewer's **Display** menu (or switch directly with Command–1 for
Fit, Command–2 for Pixel Perfect and Command–3 for Sharper Fit):
- **Fit** shows the whole panel. **Pixel Perfect** maps each source pixel
  to one Mac backing pixel; use Command–arrow keys to pan a cropped picture.
- **Sharper Fit** fits the whole desktop. It uses Metal to resize and sharpen
  directly from the decoded video. It cannot recover detail lost during
  encoding. A mode switch may wait for another picture.
- Check the source and window pixel sizes, or enter full screen. Changing
  geometry pauses input. Move out and back in. If the focused viewer has
  a fresh picture but no border, a single click with no keys held can
  request control instead. That click and its double-click continuation
  stay local. **Green means control is granted**, not that the foreground
  app received input. **Red with a prohibited pointer** means repeated
  Windows cursor samples did not match. Input is still sent. Stop typing.
  If an elevated app has focus, press **Control–Escape** to open Start and
  select an ordinary window. This worked on the Surface with its lid open.
  The warning cannot identify elevation and may also follow
  local mouse movement. After Control–Option–Escape,
  leave and re-enter or choose **Resume Control on Next Move** and move over
  the picture within five seconds with all buttons and modifiers released.
- **Union → Toggle Window Chrome** changes between bordered and borderless.
  In the interactive viewer, Fit and Sharper Fit trim unused space from
  the selected half once the desktop size is known. Toggling the title
  bar fits the picture inside the same area without progressively shrinking
  it. Floating windows keep the picture in place when there is enough room.
  The app remembers the last window and mode. Choosing the other half
  overrides the saved window position.

For a **local-only** capability report, with the host stopped, run
`union-host.exe --video-capabilities --json` on Windows. It checks hardware
H.264/HEVC encoder formats at 1920 × 1080, 60 Hz and 16 Mbps plus separate
GPU conversion capabilities. It captures nothing and sends no frames.
`scripts/video_decode_capabilities.swift` queries codec support on Mac.
Neither proves HEVC streaming, 4:4:4 output or native-panel throughput.

### Comparing live video

Use the same display, Sharper Fit, 60 fps, and nonsensitive workload for
H.264 at 24 Mbps, HEVC at 16 Mbps, then HEVC at 24 Mbps. In each session
scroll the same text, drag a window over motion, type, then pause on
small text. Disconnect on the Mac, wait for the Windows report, then
stop the group. Save each result before the next session replaces it.
The Mac trial summary identifies the stream codec after configuration.
Check Windows `live_view.codec`, `verified_encoder_fps`, and
`verified_bitrate_bps`. Compare `encoded_bytes` **per second**, gaps,
restarts, and perceived text sharpness and input lag, not just target rates.
`live_view.pictures` separates first pictures of new streams (`bootstrap`),
later keyframes (`recurring_idr`) and predicted pictures (`inter`).
The maxima for size and encode time can come from different frames.
A validated picture can still expire in transit.

### Hardware codec comparison (offline, synthetic only)

For an optional keyframe comparison run `union-host.exe --h264-gop-benchmark`
on Windows ARM64. It requests the driver default then a 120-picture interval
on identical synthetic sequences at 24 Mbps, 60 fps. Compare observed IDR
indices, bytes and encode times after startup. An unsupported encoder request
fails explicitly. This does not change the live stream.

This benchmark does **not** change the live codec selection or require an
installation. Stop sharing first. Use a release build on the ARM64 Windows
machine, with AC connected. In a normal PowerShell window:

```powershell
.\union-host.exe --codec-benchmark .\results
```

Use a new directory on a fixed local drive each time, not a share or
redirected folder. The hardware-only encoder trials run in
separate processes with a 45-second watchdog each. `windows.jsonl` records
success or a reason per case. A failed case gives a nonzero final exit
without discarding the others. Both 16 Mbps HEVC rows also include a
`system_memory_check`: a separate, single synthetic frame from CPU-packed
NV12 or P010 into the hardware encoder, without the D3D manager. A nonempty
output here is diagnostic only, not a successful GPU trial or a decoded
picture. These checks never change the nine-case result. The two known
Qualcomm encoders must retain CameraRecord through format negotiation.
Copy the **whole** results folder to the Mac
after the tool exits. Only synthesized pictures are encoded: no
desktop capture, clipboard, pairing, input or Union network session.

On Apple Silicon, from the repo root, point the reader at those results:

```sh
cargo run --offline --locked --release --manifest-path crates/union-client-macos/Cargo.toml \
  --bin union-codec-compare -- /path/to/results > target/codec-comparison.jsonl
```

Use only recordings from your own benchmark. The reader reports one JSON
row per case, including errors for missing or invalid files. Exit 0 requires
all nine cases. Neither program falls back to software. To check the Mac
decoder independently of Windows, use the opt-in local synthetic test:

```sh
cargo test --offline --locked --manifest-path crates/union-client-macos/Cargo.toml \
  --bin union-codec-compare decoder::tests::synthetic_hardware_round_trip -- --ignored --exact --nocapture
```

- Each case has the same 180 pictures at 2496 × 1664, nominal 60 Hz:
  fine light/dark text, scrolling, a moving panel, textured motion, then a
  cut to a still desktop. H.264 Baseline and HEVC Main use NV12. HEVC Main10
  uses P010. Each targets 12, 16 and 24 Mbit/s. All start from the same
  8-bit BGRA source; this does not test HDR or 4:4:4.
- Compare **actual payload**, keyframe sizes, p95/p99 delays, counts above
  one frame period and text-edge luma error (RMSE in 8-bit steps, lower
  is better). Compare both the first picture and the rest. Luma error
  does not measure color fringing or replace looking at real text.
- Preparation includes the synthetic texture upload and GPU blit submission.
  Encode includes input-credit wait through output; decode ends at the
  VideoToolbox callback. Serial active-time rates exclude pattern generation,
  file access and quality scoring. They aren't sustained live FPS. The codec
  sum is **not** network or input-to-screen latency. A switch requires
  Windows output, Mac decode and a separate supervised live comparison.

To exercise the live producer and Mac decoder without a network session,
put the six H.264 and HEVC Main `.ucb` recordings in a fresh scratch
directory. The first test creates `.wire` files there without overwriting;
the second uses VideoToolbox on Apple Silicon. No desktop is captured.

```sh
export UNION_CODEC_RESULTS=/path/to/scratch
cargo test --offline --locked --manifest-path crates/union-host-windows/Cargo.toml --test live_recordings -- --ignored --nocapture
cargo test --offline --locked --release --manifest-path crates/union-client-macos/Cargo.toml --lib surface_live_hardware_decode -- --ignored --nocapture
```

To test Sharper Fit with synthetic images on an Apple Silicon Mac, without
opening a viewer or capturing a desktop, run
`cargo test --offline --locked --manifest-path crates/union-client-macos/Cargo.toml --test native_exception_cleanup -- --ignored --exact metal_sharper_fit --nocapture`.
This checks offscreen rendering, not window presentation or input latency.

`apps/macos/package.sh check` checks the launcher with offscreen AppKit and
an offline child process; it does not open the remote viewer.
`dotnet run --project apps/windows/checks/LauncherChecks.csproj` checks
Windows launcher state and tray callback decoding without starting WinUI
or the host. Set `DOTNET_ROLL_FORWARD=Major` if only a newer runtime is installed.
`apps/macos/package.sh build PATH/union-client-macos EXPECTED_SHA256 OUTPUT_DIRECTORY`
packages a validated Apple Silicon client into an **ad-hoc development app**.
For Developer ID signing, notarization requirements and manual updates, see
[Package and verify Union releases](docs/packaging.md).
For a **local test build only**, append `--interactive-test PEER_JSON`.
The JSON file contains string fields `host`, `port`, `local`, `certificate`
(absolute path to the Windows public certificate), `pin` (independently
verified SHA-256) and `placement` (`right-half` or `left-half`). The app
embeds those public details, preselects Interactive and still requires
confirmation. Interactive trials start in Sharper Fit on the requested
half; view-only trials start in Fit. The test build ignores saved peers
and window settings and does not save edits. Keep that app and settings
file private; never put passwords or keys in them.
For the staged workday variant, use `--interactive-desktop PEER_JSON`
instead. It keeps the prefilled peer and local reports, remembers the
selected half after admission, and restores window geometry, chrome and
display mode. Interactive starts in Sharper Fit when there is no saved mode.

The test launcher shows **Last trial** after the viewer exits, not as an
overlay. It replaces `~/Library/Application Support/Union/Last Trial.txt`
with the outcome and available per-mode timings. Starting with the second
result in the same app launch, it also writes the preceding result to
`Previous Trial.txt` in that folder. Keep the app open across a reconnect.
**Show in Finder** opens the file's location. An interrupted run can include partial timings if
the viewer produced a valid final report; a crash may leave no timings.
No screenshots, typed content, addresses or raw errors are saved in it.

For supervised Surface builds, open the versioned `Union Surface Update …`
folder in Explorer, type `powershell` in its address bar and run the line
from `commands.txt` there. If asked, paste that folder's path. After the
one-use attempt, the launcher saves **Windows Trial.txt** beside the command.
It includes the build, UTC times, exit status and, when available, the
host's full JSON diagnostics, including hardware details and errors. Keep
the folder private. No console transcript or clipboard text is collected.
If the share is unavailable or the file already exists, check the printed
fallback path in Downloads. Keep PowerShell open until it reports the save.
Subsequent desktop sessions use `Windows Trial 2.txt` through
`Windows Trial 8.txt`. A listener stopped while waiting for a connection
can have its own report without any matching Mac admission.

**Video restarts** counts replacement streams that reached their first
Mac enqueue. **Restart waits** counts eligible hovers paused across a
stream change; **Post-restart resumes requested** counts requests for
fresh control, not approvals. **Leases acquired** covers the whole session.
**Final QUIC RTT** is a transport estimate at the end of the run, not the
average time between a click and a visible response.
On a failed trial, each attempted restart also shows whether the Mac
observed a reset, verified the notice, retired the decoder, flushed the
renderer, accepted the new lane and enqueued its first frame. The reset
and notice can arrive independently. A notice alone is not a restart.
**Desktop pauses** counts desktop-loss notices received by the Mac,
not UAC prompts. A prompt shown in Union counts twice: once when it appears
and once when it closes. Windows `live_view.input.consent` counts prompts shown
and input records sent to them, never the answer, and holds the latest reason a
prompt could not be shown. `live_view.input.elevated` appears only with control
of administrator windows on. It counts helper connections and the records sent
through it, and holds the latest reason it was missing. Windows
`live_view.input.desktop_pauses` and
`desktop_returns` record detected switches away and back, including when
the Mac had no grant. **Hover waits canceled** counts interrupted automatic
recovery attempts; **Grant timeouts** counts initial grant responses that
missed the local deadline, not missed heartbeat renewals.
Windows `start_requests` counts Control–Escape requests, not proof that
Start opened. `repeated_releases` counts keys or buttons Windows still held
after ignoring the first release. Nonzero `unconfirmed_releases` means a key
may still be down on Windows; press and release it there.
**Focus losses** counts key-window resignations while the Mac owned the
picture or was waiting to renew control. It excludes normal handoffs and
does not identify why focus changed. **Picture waits** counts neutral hovers
waiting for a fresh picture outside a video restart. Gaps over 250 ms are
between successful enqueues and can include idle time and deliberate pauses.

Use matching host and viewer builds for Interactive. **Host releases**
counts host-initiated lease losses. **Picture refusals** counts requests
declined because Windows had no fresh picture. Only an uninterrupted
neutral hover can retry automatically, on a newer displayed picture.
**Resume grants** counts accepted automatic requests, not border changes.
A lost grant never replays a held key, click or drag.

**Receipt** starts when the Mac
receives the video record; **decode** starts when its decoded image is ready.
Both stop when the viewer submits the picture for display. Each pair is
average/peak milliseconds; **slow** counts receipt-to-submit intervals over
33 ms. These exclude the Windows and network path and aren't measurements
of keystroke-to-screen latency.

**Seen** gives the number of distinct pictures identified by the renderer
and average/peak milliseconds from receipt to first observation on the Mac.
It is not a physical display measurement. **Busy polls** counts waits for
the renderer, not dropped frames. **Drawable misses** counts times Metal
could not supply a drawing surface.

The Mac's **p95 ≤** is a bucket upper bound for receipt to enqueue in that
mode. Windows reports separate bounds in `live_view.timing` for
`source_to_publish_p95_upper_ms`, `encode_p95_upper_ms` and
`publish_p95_upper_ms` on successful local publications. Do not add
percentiles or treat local writes as network delivery.
`capture_gap_without_refresh` separates capture gaps without a quiet
refresh or desktop switch. `quiet_refresh_to_copy` measures the last
successful quiet refresh through the next copy, before encode and publish.
On an interactive restart, Windows checks both capture slots and skips
pictures that have already spent the first third of their 250 ms lifetime
before encoder reservation. `capture_source_time_rejected.insufficient_bootstrap_time`
counts these skips before copying. `recovery.bootstrap` reports the age of
the chosen picture at dequeue and reservation, and output age and size when
available. A null dequeue age means the compositor timestamp led dequeue.
`discarded_bootstrap` preserves the expired first reservation separately
if the host replaced an encoder on an unpublished stream.
`timing.submitted_expiries` separates time spent in the hardware input
call from elapsed time after it returned until expiry. The latter includes
driver polling, scheduling and any capture work, not just hardware time.

For physical latency, record only synthetic content with physical input
and the Mac result visible in one constant-rate camera recording. Use
`python3 scripts/verify_latency.py observations.csv --fps 240` with the
actual camera rate. CSV header: `trial,input_frame,visible_frame` or
`trial,input_frame,visible_frame,source_frame` with the Windows result
also in shot. Use unique interaction and input frame numbers. The target
is nearest-rank p95 ≤75 ms over at least 100 observations. Preserve the
reported CSV hash, not a recording of work data.

## Local input rehearsal

The offline tests use synthetic events. The separate opt-in
`--probe-input-window` takes no arguments or peer addresses. Run it from
the repo root with the pinned `target/probes/LOCAL_MAC_SYNTHETIC_640x360_30.h264`
fixture. It opens a 60-second synthetic video and can change the foreground
Mac app. Use only disposable test text. No keystrokes go to Windows: the
receiver is a logical desktop on an in-memory authenticated QUIC pair.

Start outside the picture, then move into it. A green border indicates an
acknowledged input lease. Try typing, clicking and scrolling. Command shortcuts
stay local. Move out to release control; on a clean exit Union requests the
previous app only after the logical receiver releases the matching lease.
Control–Option–Escape stops the current episode; leave and re-enter to start
another. Command–W closes early. The report contains counts, not typed text.
`entries_with_prior_app` counts entries with an eligible previous app.
`clean_exits` counts exits eligible for release, `settled_exits` those with
matching cleanup, and `restore_attempts` those that reached the macOS request.
Even an accepted request does not prove the app came forward.

The runtime design does not retain Sunshine, RustDesk or RDP and does not add a browser, cloud, streaming framework or virtual display driver. The only privileged component is the optional permission prompt service.

## Requirements

- Rust 1.96.0 with rustfmt/clippy.
- Mac development: Apple Silicon macOS and the Apple development SDK.
- Windows probe: Windows 11 ARM64 and an ordinary interactive user session. Build tools can stay on the Mac; see the [ARM64 cross-build instructions](docs/validation/windows-cross-build.md).
- Approval to run screen-sharing software and exchange work data. The application cannot bypass managed-device policy or create a missing active display after the lid closes.

## What has actually run

The parent reran the portable core tests, Mac package tests, PE-parser tests and strict Rust lint/format gates. It also ran the native Mac probe against a locally generated synthetic H.264 fixture: hardware-required decoding and 90/90 frame enqueues succeeded, with balanced image ownership and quiescent decoder shutdown. This is a local capability result, **not** Windows interoperability or a completed remote-desktop session.

The first connected prototype will retain the Mac probe's tested, compiler-checked Objective-C SDK bridge for video decoding and presentation. The `objc2` migration is deferred. The video path uses Apple system frameworks only; FFmpeg was used only to generate development test input.

See the [Gate A checkpoint](docs/validation/gate-a.md), [portable core report](docs/validation/phase-a-core.md), [Mac report](docs/validation/phase-a-macos.md) and [Windows report](docs/validation/phase-a-windows.md). **Single-frame native feasibility passed:** the Surface captured and hardware-encoded a frame both open- and closed-lid; the Mac hardware-decoded and displayed a separate Surface-encoded text card, with slight blur on the smallest readable text judged acceptable for this phase. This does not establish sustained streaming performance or complete the planned Mac bindings migration. B2 verified authenticated session ownership, control progress under bulk backpressure, and teardown using synthetic loopback traffic, not a native desktop stream.

## Run the core and loopback tests

```sh
CARGO_TARGET_DIR=target/core cargo test --locked -p union-core
CARGO_TARGET_DIR=target/phase-b2-net-parent cargo +1.96.0 test --offline --locked --workspace
```

The native capability crates are temporarily standalone during Phase A. Unit tests do not capture a desktop or initialize the Mac display probe:

```sh
CARGO_TARGET_DIR=target/macos-probe cargo test --locked --manifest-path crates/union-client-macos/Cargo.toml
python3 -m unittest discover -s scripts/tests -p test_verify_pe_arm64.py -v
```

## Repeat the existing Mac native probe

For the already-built Phase A artifact and the development fixture generated in this checkout:

```sh
target/macos-probe/debug/union-client-macos --probe-decode target/probes/LOCAL_MAC_SYNTHETIC_640x360_30.h264 --seconds 3 --json --source LOCAL_MAC_SYNTHETIC
```

This opens only the probe's own test-pattern window for three seconds. Add `--headless` to exercise decoding without opening a window. The fixture and binary are build artifacts, not tracked distribution files; generation commands and hashes are in the Mac report. No production screen content is needed.

## Validation evidence

Reports distinguish portable tests, cross-target type checking, native execution, and real two-device interoperability. Build/probe artifacts remain under `target/`; no work-document screen captures or credentials belong in Git. Developer constraints and gate behavior are in [AGENTS.md](AGENTS.md).
