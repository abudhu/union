# Windows consent and elevated apps: assessment

**2026-12-22, updated 2026-12-23, branch `feat/opus-windows-consent`.** Answers the three questions in the [handoff](opus-windows-consent.md).

| Question | Answer | State |
| --- | --- | --- |
| 1. Recover from an elevated window | Yes, without new privilege | Built. Control–Escape worked for the operator on the Surface with its lid open |
| 2. Control the elevated app | Yes, through the same LocalSystem service as question 3 | Built, off by default. Passed in the VM. **Not yet tested on the Surface** |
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

On the Surface with its lid open, the operator reported that Control–Escape worked and that every window except the elevated one could then be selected. This rests on that report alone: the one Windows record from that day has `start_requests` 0, so it covers a different session.

**Not tested:** a closed lid, or a disconnect while the elevated window has focus. In that last case the release cannot be delivered. The report counts it as `unconfirmed_releases`, and Windows may keep the key down until it is pressed again locally.

## 2. Elevated apps

An ordinary process cannot do this. The documented route is [UIAccess](https://learn.microsoft.com/en-us/windows/win32/winauto/uiauto-securityoverview): a signed program in Program Files with `uiAccess="true"`. Microsoft intends it for assistive technology, and it needs a code-signing certificate that Windows trusts.

Union has no such certificate and already has the LocalSystem service from question 3, so the service now also starts an input helper on the ordinary desktop.

- **Off by default.** The operator turns it on for each sharing approval. Without it the host inserts input itself, as before.
- **Input only.** The host sends one 8-byte record at a time, and the helper checks and inserts it. It has no text beyond keystrokes, files, commands, windows or network.
- **Everything goes through it while it is connected,** so the host does not have to guess whether the front window is elevated. The host still decides who may send input and when.
- **Not on the UAC or lock screen.** The helper checks before every record that the ordinary desktop has the input. It does not run at all when UAC is set not to dim the screen, because a prompt would then appear on the ordinary desktop.
- **If it stops,** the current grant ends and control continues in ordinary windows. The host cannot release a key held in an elevated window without the helper. It repeats the release once the helper is back or an ordinary window has focus. If the host disappears, the helper releases what the host held.

### VM evidence

`union-baseline`, 2026-12-23, default UAC settings, service installed by the MSI. Two test windows, one running as administrator and one ordinary, logged every input they received. The host was this branch's code with Windows' software H.264 encoder added, because the VM has no hardware encoder. A scripted client stood in for the Mac app.

| Check | Result |
| --- | --- |
| Switch off, click and type in the administrator window | It received nothing |
| Switch on: text including "é", Enter, Shift for a capital, wheel, click | All received by the administrator window |
| Then the ordinary window, then back | Each window received its own text |
| Disconnect while Shift and the left button are held in the administrator window | Both released |
| Client killed while both are held | Both released about 1 s later |
| Host killed while both are held | The helper released both at once |
| Service stopped while both are held, started again 6 s later | The grant ended. The administrator window got the releases only once the service was back; typing and clicking there then worked. 0 unresolved, 0 unconfirmed |
| Service restarted while typing in the ordinary window | One new grant, then control continued |
| UAC prompt with the switch on | 1 prompt shown, 0 records inserted into it. Someone answered it on the VM's display. Control of the administrator window then resumed |
| 20 pointer moves plus one heartbeat reply, median | Switch on 17–20 ms, switch off 28 ms. No added delay seen; the VM is too noisy to compare them further |

With the Mac heavily loaded, the VM's software encoder fell behind and control was granted again several times. This also happened with the switch off.

**Not tested:** the Surface, a closed lid, dragging in an elevated window, HEVC, or a real elevated app such as PowerShell.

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

- **Service.** `union-consent.exe` starts with Windows and waits on two local pipes, one per kind of helper. It admits only `union-host.exe` from its own Program Files folder, in the console session, and starts one helper per connection. It never reads the caller's messages.
- **Helper.** It runs as LocalSystem on the Winlogon desktop and acts only while a window of Windows' own `consent.exe` is in front there. It copies the picture into memory shared read-only with the host. It accepts pointer moves, the left button and nine navigation keys, checked again for every record. No network, clipboard, files, commands, text or stored decisions.
- **Host.** Network, pairing, encoding and ordinary input stay unelevated and unchanged. The host contacts the service only while the ordinary desktop is unavailable, and checks that LocalSystem owns the pipe.
- **Authority.** Each prompt needs a new picture and a new grant. A lock screen, another dialog in front, a stale picture, a disconnect or a helper exit ends it. A held button is released in the screen corner, so a disconnect cannot complete a click.
- **Without the service** the picture pauses and the prompt waits on the Surface, as before.

**Main risk: installing the service is the trust decision.**

- Anyone who controls the paired Mac during a session could approve an administrator prompt.
- Malware running as the same user could do the same at any time. The service identifies the host by its installed file. It cannot tell whether other code started that file or tampered with the process.
- The input helper adds a route without any prompt: such malware could type into a window that already runs as administrator. **The switch in the app does not prevent this,** because the service cannot tell the operator from other code of the same user.

Without the service, approval takes someone at the Surface.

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
| Work on after **Yes** | **Failed.** The elevated window had focus, so nothing in Windows responded to Union. The operator clicked an ordinary window on the Surface to recover. `start_requests` was 0, so Control–Escape was not used in this session |
| Install over the previous version | **Failed.** The service ran but the Union window never appeared. Uninstalling and installing again fixed it. Reproduced in the VM and fixed in 0.3.1, below |

While Windows ignored the pointer, the Mac showed the "not allowed" cursor. That is Union's own warning, not a Windows cursor.

**The failed upgrade.** Windows Installer ranked the installed WinUI DLLs above identical ones in the new package and skipped them. Removing the old version then deleted the only copies. The package now always writes its files (`REINSTALLMODE=amus`). In the VM on 2026-12-23, the 0.3.1 package with its service replaced the same `2bfea12` package that failed on the Surface: exit 0, all 407 files matched the new package, the service was running and the Union window opened. Stopping the service reported success, and uninstalling removed the service and the program folder. If Union is open, Windows Installer asks to close it first.

**Not tested:** a closed lid, disconnecting from the Surface during a prompt, HEVC, locking Windows during a prompt, or a second prompt replacing the first.

### Before relying on it

1. **Tests.** Administrator windows on the Surface. Then the steps below with the lid closed.
2. **Work device approval.** The Surface is a work machine. Its administrator should agree to a LocalSystem component that can answer UAC prompts.
3. **Code signing.** The MSI is unsigned, so Windows shows an unknown publisher and policy may block it.

## Surface check for permission prompts

Install the MSI built with `--consent-service` and use the matching Mac app.

1. Lid open: connect, start an app that needs administrator approval, and choose **No** in Union. Repeat with **Yes**.
2. After each answer, confirm the desktop returns and you can type in Notepad.
3. Raise a prompt and disconnect without answering. It must still be waiting on the Surface.
4. Repeat steps 1 and 2 with the lid closed.
5. In the Windows report, `consent.prompts_shown` should match the prompts you saw, `consent.error` should be absent, and `unresolved` and `unconfirmed_releases` should be 0.

## Surface check for administrator windows

1. Lid open: on Windows, turn on **Control administrator windows**, choose **Review sharing** and confirm. Connect from the Mac.
2. Open PowerShell as administrator and choose **Yes** in Union. Type a harmless command such as `whoami` in it and press Enter.
3. Click Notepad and type, including capitals. Return to PowerShell and type again.
4. Hold Shift with PowerShell in front, disconnect, then check on the Surface that Shift is not stuck.
5. In the Windows report, `elevated.inserted` should be above 0, `elevated.error` should be absent, and `unresolved` and `unconfirmed_releases` should be 0.

Repeat with the lid closed only after this passes.

## Surface check for recovery

With the lid open and only the updated Windows host installed:

1. From the Mac, confirm typing works in Notepad. Open an elevated PowerShell on the Surface and approve it there.
2. From the Mac, confirm the pointer no longer moves in Windows. Press **Control–Escape**. Start should open.
3. Select Notepad from the Mac and type, including capitals.
4. Repeat while holding Shift as the elevated window takes focus, then release it before Control–Escape.
5. Disconnect. `start_requests` should match the presses. `unresolved` and `unconfirmed_releases` should be 0.

Repeat with the lid closed only after this passes.
