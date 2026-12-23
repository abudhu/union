# Windows consent and elevated apps: assessment

**2026-12-22, branch `feat/opus-windows-consent`.** Answers the three questions in the [handoff](opus-windows-consent.md).

| Question | Answer | State |
| --- | --- | --- |
| 1. Recover from an elevated window | Yes, without new privilege | Built. Windows calls passed in the VM; not yet used through Union. The Surface session below got stuck here |
| 2. Control the elevated app | Yes, with a signed UIAccess helper | Not built |
| 3. Read and answer the real UAC prompt | Yes, with an optional LocalSystem service. Microsoft does not document remote consent as a supported scenario | Built. The operator declined one prompt and approved one through Union, in the VM and on the Surface with its lid open |

## 1. Recovery

**Cause.** While a higher-integrity window has focus, Windows drops all input from the ordinary host, including moves and clicks aimed at ordinary windows. `SendInput` still reports success. Microsoft documents the [integrity limit](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput) and says the return value does not reveal it. That the focused window decides, not the window under the pointer, is our observation.

**Change.** Control–Escape from the Mac now asks Windows to open Start through [`WM_SYSCOMMAND` / `SC_TASKLIST`](https://learn.microsoft.com/en-us/windows/win32/menurc/wm-syscommand) instead of injecting the keys. Start takes focus and ordinary input works again. The documentation covers the command, not this use of it, so a Windows update could change the behavior.

**Lost releases.** A key or button released while the elevated window has focus stays down for ordinary windows. The next press of that key would be refused and end control. The host now remembers its own releases and, once the foreground accepts input, repeats the release only for inputs Windows still reports down. It never repeats a press. The repeat is cleanup, so it can follow the end of a control lease. If you hold a remembered key on the Surface itself at that moment, the host can release it once.

### VM evidence

`union-baseline`, Windows 11 ARM64 build 26300.10251, default UAC settings, unelevated test program (integrity `0x2000`), elevated PowerShell (`0x3000`) in front. The program compiled the host's own `start.rs` and `foreground.rs`.

| Check | Result |
| --- | --- |
| Pointer moves under the elevated window | 3 of 3 reported inserted, 0 of 3 moved the pointer |
| Click and key aimed at an ordinary window | 5 of 5 reported inserted, 0 received |
| `SetForegroundWindow`, touch injection, `ToggleDesktop` | None restored input |
| `SC_TASKLIST` | Start took focus; 3 of 3 moves landed; the ordinary window received the click and key |
| `SC_TASKLIST` with Explorer suspended for 4 s | Returned in 1.7 ms; Start opened after Explorer resumed |
| Shift released under the elevated window | Reported up there, then down again once Start had focus |
| One repeated release | Cleared it; the next Shift press and release worked |
| Cost of the foreground check | 14 µs per input frame or heartbeat, only while a release is outstanding |

**Not tested:** the assembled host on Windows, a paired session, the Surface, a closed lid, or a disconnect while the elevated window has focus. In that last case the release cannot be delivered. The report counts it as `unconfirmed_releases`, and Windows may keep the key down until it is pressed again locally.

## 2. Elevated apps

An ordinary process cannot do this. The documented route is [UIAccess](https://learn.microsoft.com/en-us/windows/win32/winauto/uiauto-securityoverview): a signed program in Program Files with `uiAccess="true"`. It does not need to run as administrator, but Microsoft intends it for assistive technology and it does not reach the UAC prompt. It would be a small input-only helper; the network host stays ordinary.

## 3. The genuine UAC prompt

**What Microsoft documents**

- The UAC dialog appears on the [Winlogon desktop](https://learn.microsoft.com/en-us/windows/win32/winstation/desktops), whose security descriptor admits a very restricted set of accounts, including LocalSystem.
- [Desktop Duplication](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutput1-duplicateoutput) says only an application running as LocalSystem can access the secure desktop. An elevated or UIAccess host is not enough.
- The [UAC overview](https://learn.microsoft.com/en-us/windows/security/application-security/application-control/user-account-control/how-it-works) says only Windows processes can access it. These statements conflict.
- Microsoft's own [Mouse Without Borders](https://learn.microsoft.com/en-us/windows/powertoys/mouse-without-borders) has an optional System service for the lock screen and elevated apps, with a security warning. Its [source](https://github.com/microsoft/PowerToys/blob/main/src/modules/MouseWithoutBorders/App/Service/Worker.cs) starts a process on the Winlogon desktop. Its documentation does not mention UAC prompts.

**What Microsoft does not promise**

- In [November 2026](https://learn.microsoft.com/en-us/answers/questions/6079966/supported-windows-11-integration-for-remote-assist) Microsoft support staff said there is no special API or partner program for the sign-in screen, and described a LocalSystem helper that follows the input desktop. In [December](https://learn.microsoft.com/en-us/answers/questions/6092977/supported-api-for-remote-interaction-with-windows) another said that design should not be considered officially validated. Both threads concern sign-in, not UAC consent.
- Since January 2026, [credential dialogs restrict remote input](https://support.microsoft.com/en-us/servicing/os/windows/docs/2026/01/new-behavior-restricting-certain-applications-to-autofill-credentials-introduced-by-the-windows-janu). Elevated senders are a temporary exception. The article does not mention Yes/No consent prompts. Prompts that ask for a password or PIN stay out of scope.

**Conclusion.** A LocalSystem helper can show the prompt and deliver the operator's answer. Remote consent is not a documented, supported scenario, and a Windows update could block it.

### What was built

- **Service.** `union-consent.exe` starts with Windows and waits on a local pipe. It admits only `union-host.exe` from its own Program Files folder, in the console session, and starts one helper per connection. It never reads the caller's messages.
- **Helper.** It runs as LocalSystem on the Winlogon desktop and acts only while a window of Windows' own `consent.exe` is in front there. It copies the picture into memory shared read-only with the host. It accepts pointer moves, the left button and nine navigation keys, checked again for every record. No network, clipboard, files, commands, text or stored decisions.
- **Host.** Network, pairing, encoding and ordinary input stay unelevated and unchanged. The host contacts the service only while the ordinary desktop is unavailable, and checks that LocalSystem owns the pipe.
- **Authority.** Each prompt needs a new picture and a new grant. A lock screen, another dialog in front, a stale picture, a disconnect or a helper exit ends it. A held button is released in the screen corner, so a disconnect cannot complete a click.
- **Without the service** the picture pauses and the prompt waits on the Surface, as before.

**Main risk.** Anyone who controls the paired Mac, or takes over the ordinary host process, could approve an administrator prompt during a session. The service identifies the host by its installed file, not by a signature, and cannot tell whether other code of the same user has tampered with that process. Without the service, approval takes someone at the Surface.

### VM evidence

`union-baseline`, 2026-12-22, default UAC settings, service installed by the MSI. The VM has no hardware encoder, so the test host used Windows' software H.264 encoder and throwaway identities. The Mac viewer had extra logging. Everything else was the branch's code.

| Check | Result |
| --- | --- |
| Prompt picture on the Mac | Same prompt, program and publisher as on the VM's own display |
| Operator chooses No, then Yes, in Union | Both worked and returned to the desktop. Windows report: 2 prompts shown, 153 records inserted into them, 0 unresolved, 0 unconfirmed |
| Viewer killed while a prompt is showing | 0 records inserted; the prompt was still unanswered 111 s later |
| Uninstall | Exit 0; service and program folder gone |

An earlier attempt the same day failed and led to three fixes: the prompt's picture did not reach the encoder, the pause cover never lifted in Fit mode, and the pause text was cut off.

### Surface evidence

Build `2bfea12`, 2026-12-22, H.264, 60 fps, lid open, service installed by the MSI. One session of about 54 s; host exit 0.

| Check | Result |
| --- | --- |
| Open PowerShell as administrator, choose **No** in Union | Passed. The operator kept using Union |
| Repeat and choose **Yes** | Passed. PowerShell opened as administrator |
| Windows report | 2 prompts shown, 225 records inserted into them, no error, 0 unresolved, 0 unconfirmed |
| Mac report | 4 pauses, 4 reveals, longest reveal wait 63 ms, 0 video restarts |
| Work on after **Yes** | **Failed.** The elevated window had focus, so nothing in Windows responded to Union. The operator clicked an ordinary window on the Surface to recover. `start_requests` was 0, so Control–Escape was not used |
| Install over the previous version | **Failed.** The service ran but the Union window never appeared. Uninstalling and installing again fixed it. Cause not established |

While Windows ignored the pointer, the Mac showed the "not allowed" cursor. That is Union's own warning, not a Windows cursor.

**Not tested:** a closed lid, disconnecting from the Surface during a prompt, HEVC, locking Windows during a prompt, or a second prompt replacing the first.

### Before relying on it

1. **Surface test.** Control–Escape recovery first, then the steps below with the lid closed.
2. **Work device approval.** The Surface is a work machine. Its administrator should agree to a LocalSystem component that can answer UAC prompts.
3. **Code signing.** The MSI is unsigned, so Windows shows an unknown publisher and policy may block it.

## Surface check for permission prompts

Install the MSI built with `--consent-service` and use the matching Mac app.

1. Lid open: connect, start an app that needs administrator approval, and choose **No** in Union. Repeat with **Yes**.
2. After each answer, confirm the desktop returns and you can type in Notepad.
3. Raise a prompt and disconnect without answering. It must still be waiting on the Surface.
4. Repeat steps 1 and 2 with the lid closed.
5. In the Windows report, `consent.prompts_shown` should match the prompts you saw, `consent.error` should be absent, and `unresolved` and `unconfirmed_releases` should be 0.

## Surface check for recovery

With the lid open and only the updated Windows host installed:

1. From the Mac, confirm typing works in Notepad. Open an elevated PowerShell on the Surface and approve it there.
2. From the Mac, confirm the pointer no longer moves in Windows. Press **Control–Escape**. Start should open.
3. Select Notepad from the Mac and type, including capitals.
4. Repeat while holding Shift as the elevated window takes focus, then release it before Control–Escape.
5. Disconnect. `start_requests` should match the presses. `unresolved` and `unconfirmed_releases` should be 0.

Repeat with the lid closed only after this passes.
