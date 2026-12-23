//! One record into the input stream of this process's desktop. Compiled into
//! both the ordinary host and its optional elevated input helper, so both
//! insert exactly the same record.
use union_core::{
    geometry::NormalizedPointer,
    lease::{HeldInput, MouseButton},
};
use union_host_windows::elevated::Action;
use windows::Win32::UI::{
    Input::KeyboardAndMouse::*,
    WindowsAndMessaging::{XBUTTON1, XBUTTON2},
};

/// GetAsyncKeyState is observational, not ownership proof. Never start a new
/// hold over an observed local down. Repeats already have a ledger entry.
pub(crate) fn available(input: HeldInput) -> bool {
    let vk = match input {
        HeldInput::Key(key) => {
            let code = u32::from(key.scan) | if key.extended { 0xe000 } else { 0 };
            // SAFETY: validated make code with an optional E0 prefix.
            unsafe { MapVirtualKeyW(code, MAPVK_VSC_TO_VK_EX) }
        }
        HeldInput::Button(button) => u32::from(
            match button {
                MouseButton::Left => VK_LBUTTON,
                MouseButton::Right => VK_RBUTTON,
                MouseButton::Middle => VK_MBUTTON,
                MouseButton::X1 => VK_XBUTTON1,
                MouseButton::X2 => VK_XBUTTON2,
            }
            .0,
        ),
    };
    // SAFETY: query the high bit of one valid virtual key on this desktop.
    (1..=255).contains(&vk) && unsafe { GetAsyncKeyState(vk as i32) } >= 0
}

/// Accepted by Windows, which is not proof that an application received it.
pub(crate) fn send(action: Action) -> bool {
    // SAFETY: one initialized INPUT with its exact ABI size. SendInput is
    // desktop-wide, not HWND-scoped, and its count proves insertion only.
    (unsafe { SendInput(&[encode(action)], size_of::<INPUT>() as i32) }) == 1
}

fn keyboard(scan: u16, mut flags: KEYBD_EVENT_FLAGS, down: bool) -> INPUT {
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn mouse(at: Option<NormalizedPointer>, flags: MOUSE_EVENT_FLAGS, data: u32) -> INPUT {
    let mut mi = MOUSEINPUT {
        dwFlags: flags,
        mouseData: data,
        ..Default::default()
    };
    if let Some(point) = at {
        mi.dx = i32::from(point.x);
        mi.dy = i32::from(point.y);
        mi.dwFlags |= MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    }
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi },
    }
}

fn encode(action: Action) -> INPUT {
    match action {
        Action::Move(at) => mouse(Some(at), MOUSE_EVENT_FLAGS::default(), 0),
        Action::Wheel {
            at,
            horizontal,
            delta,
        } => mouse(
            Some(at),
            if horizontal {
                MOUSEEVENTF_HWHEEL
            } else {
                MOUSEEVENTF_WHEEL
            },
            i32::from(delta) as u32,
        ),
        Action::Unicode { unit, down } => keyboard(unit, KEYEVENTF_UNICODE, down),
        Action::Key { key, down } => {
            let mut flags = KEYEVENTF_SCANCODE;
            if key.extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            keyboard(key.scan, flags, down)
        }
        Action::Button { button, down, at } => {
            let (press, release, data) = match button {
                MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                MouseButton::X1 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON1),
                MouseButton::X2 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON2),
            };
            mouse(at, if down { press } else { release }, u32::from(data))
        }
    }
}
