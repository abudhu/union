# Windows consent and elevated apps: assessment

**2026-12-22, branch `feat/opus-windows-consent`.** Answers the three questions in the [handoff](opus-windows-consent.md).

| Question | Answer | State |
| --- | --- | --- |
| 1. Recover from an elevated window | Yes, without new privilege | Built. Windows calls passed in the VM; not yet run through Union or on the Surface |
| 2. Control the elevated app | Yes, with a signed UIAccess helper | Not built |
| 3. Read and answer the real UAC prompt | Windows documents access for LocalSystem only. Microsoft does not document remote consent as a supported scenario | Not built. Needs the experiment and approvals below |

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

**Conclusion.** Capture and input by a LocalSystem helper are plausible and use documented interfaces. Remote consent is not a documented, supported scenario, and a Windows update could block it.

### Smallest design worth testing

- An on-demand Windows service starts one LocalSystem helper in the console session, only while a paired session has control and the operator has enabled the feature locally.
- The helper captures the consent desktop and accepts only pointer moves, clicks and a few navigation keys. No network, clipboard, files, commands, text entry or stored decisions.
- The ordinary host keeps the network, pairing and encoding. It talks to the helper over a local pipe restricted to the exact user, session and signed host program.
- Every prompt needs a fresh picture and a fresh grant. Nothing held or queued crosses the desktop switch. Disconnect, lock, a stale picture, lost focus or helper exit ends its authority. If the helper cannot tell a consent prompt from another secure screen, it sends no input.
- Remove the service and today's behavior returns: the picture pauses and the prompt waits on the Surface.

**Main risk.** Anyone who controls the paired Mac, or compromises the ordinary host while the feature is on, could approve an administrator prompt. Today that takes someone at the Surface.

### Before building it

1. **VM experiment.** Show the prompt through a temporary LocalSystem helper, then have the operator decline one prompt and approve one through it. This needs permission to elevate and install a temporary service in the disposable VM. Failure of either picture or input ends this route.
2. **Work device approval.** The Surface is a work machine. Its administrator must agree to a LocalSystem component that can answer UAC prompts.
3. **Code signing.** The MSI is currently unsigned.

## Surface check for recovery

With the lid open and only the updated Windows host installed:

1. From the Mac, confirm typing works in Notepad. Open an elevated PowerShell on the Surface and approve it there.
2. From the Mac, confirm the pointer no longer moves in Windows. Press **Control–Escape**. Start should open.
3. Select Notepad from the Mac and type, including capitals.
4. Repeat while holding Shift as the elevated window takes focus, then release it before Control–Escape.
5. Disconnect. `start_requests` should match the presses. `unresolved` and `unconfirmed_releases` should be 0.

Repeat with the lid closed only after this passes.
