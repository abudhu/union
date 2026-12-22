use super::{ClipboardPermission, OPEN, START, STOP, window_style};
use crate::session::{CODECS, DEFAULT_VIDEO, FRAME_RATE, Group, QUALITY, codec_label};
use windows::{
    Win32::{
        Foundation::{ERROR_SUCCESS, HINSTANCE, HWND, LPARAM, RECT, WPARAM},
        Graphics::Gdi::*,
        System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
        UI::{HiDpi::*, Input::KeyboardAndMouse::EnableWindow, WindowsAndMessaging::*},
    },
    core::{HSTRING, w},
};

const FAILED: &str = "Cannot create the Union controls.";

struct Choice {
    label: HWND,
    list: HWND,
}

impl Choice {
    fn fill(
        &self,
        items: impl Iterator<Item = impl AsRef<str>>,
        selected: usize,
    ) -> Result<(), &'static str> {
        // SAFETY: this non-editable, unsorted combo copies each string before
        // returning. Do not present a partial or misindexed set of options.
        unsafe {
            for (index, item) in items.enumerate() {
                let label = HSTRING::from(item.as_ref());
                let data = LPARAM(label.as_ptr() as isize);
                if SendMessageW(self.list, CB_ADDSTRING, None, Some(data)).0 != index as isize {
                    return Err(FAILED);
                }
            }
            if SendMessageW(self.list, CB_SETCURSEL, Some(WPARAM(selected)), None).0 < 0 {
                return Err(FAILED);
            }
        }
        Ok(())
    }
}

pub(super) struct Controls {
    pub status: HWND,
    pub detail: HWND,
    video: [Choice; 3],
    compatibility: HWND,
    access: HWND,
    scope: HWND,
    clipboard: ClipboardPermission,
    pub open: HWND,
    pub stop: HWND,
    pub start: HWND,
    fonts: Option<Fonts>,
}

impl Controls {
    pub fn new(hwnd: HWND, instance: HINSTANCE) -> Result<Self, &'static str> {
        // SAFETY: controls are created on their parent's thread, in tab order.
        // Each label immediately precedes its control for keyboard navigation.
        let child = |class, id: usize, label: &str, style| unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                &HSTRING::from(label),
                WS_CHILD | WS_VISIBLE | style,
                0,
                0,
                0,
                0,
                Some(hwnd),
                Some(HMENU(id as *mut _)),
                Some(instance),
                None,
            )
            .map_err(|_| FAILED)
        };
        let label = |name| child(w!("STATIC"), 0, name, WINDOW_STYLE::default());
        let button = |id, name, style: i32| {
            child(
                w!("BUTTON"),
                id,
                name,
                WS_TABSTOP | WINDOW_STYLE(style as u32),
            )
        };
        let choice = |id, name| {
            Ok::<_, &'static str>(Choice {
                label: label(name)?,
                list: child(
                    w!("COMBOBOX"),
                    id,
                    "",
                    WS_TABSTOP | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
                )?,
            })
        };
        let mut controls = Self {
            status: label("")?,
            detail: label("")?,
            video: [
                choice(105, "&Video codec")?,
                choice(106, "&Quality")?,
                choice(107, "&Frame rate")?,
            ],
            compatibility: label("H.264 works with older versions. HEVC needs hardware support.")?,
            access: label("Mac permissions")?,
            scope: label("View the built-in display and control the keyboard and pointer.")?,
            clipboard: ClipboardPermission {
                checkbox: button(
                    104,
                    "Share &clipboard both ways (plain text)",
                    BS_AUTOCHECKBOX,
                )?,
                hint: label("")?,
            },
            open: button(OPEN, "Choose &profile…", BS_PUSHBUTTON)?,
            stop: button(STOP, "&Stop", BS_PUSHBUTTON)?,
            start: button(START, "&Review && share…", BS_PUSHBUTTON)?,
            fonts: None,
        };
        let [codec, quality, rate] = &controls.video;
        codec.fill(CODECS.into_iter().map(codec_label), DEFAULT_VIDEO[0])?;
        quality.fill(
            QUALITY.into_iter().map(|q| format!("{q} Mbps")),
            DEFAULT_VIDEO[1],
        )?;
        rate.fill(
            FRAME_RATE.into_iter().map(|r| format!("{r} fps")),
            DEFAULT_VIDEO[2],
        )?;
        controls.layout(hwnd)?;
        Ok(controls)
    }

    pub fn review(&self) -> Result<Group, &'static str> {
        // SAFETY: these controls live on the UI thread. CB_ERR is outside
        // every option table, so a missing selection cannot grant approval.
        let indices = self.video.each_ref().map(|choice| unsafe {
            SendMessageW(choice.list, CB_GETCURSEL, None, None).0 as usize
        });
        Group::review(indices, self.clipboard.selected())
    }

    pub fn permissions(&self, group: Option<Group>) {
        for choice in &self.video {
            // SAFETY: the owning window outlives this update.
            unsafe {
                let _ = EnableWindow(choice.list, group.is_none());
            }
        }
        self.clipboard.show(group.map(|g| g.clipboard));
    }

    pub fn layout(&mut self, hwnd: HWND) -> Result<(), &'static str> {
        // SAFETY: all handles belong to the UI thread. No Rust pointers are
        // stored by the controls. The old fonts live until all are replaced.
        unsafe {
            if IsIconic(hwnd).as_bool() {
                return Ok(());
            }
            let dpi = GetDpiForWindow(hwnd);
            let dp = |n: i32| (n * dpi as i32 + 48) / 96;
            let mut monitor = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                &mut monitor,
            )
            .as_bool()
            {
                return Err(FAILED);
            }
            let work = monitor.rcWork;
            let mut border = RECT::default();
            AdjustWindowRectExForDpi(
                &mut border,
                window_style(),
                false,
                WINDOW_EX_STYLE::default(),
                dpi,
            )
            .map_err(|_| FAILED)?;
            let max_width = work.right - work.left - (border.right - border.left);
            let max_height = work.bottom - work.top - (border.bottom - border.top);

            // Windows scales GDI for DPI but not the accessibility text slider.
            // Grow the form with the text, tightening whitespace on short work
            // areas before limiting the type size to keep Stop on screen.
            let requested = (14 * dpi as i32 * text_scale() + 4800) / 9600;
            let em = requested
                .min((max_width - dp(24)) / 33)
                .min((max_height - dp(110)) / 16)
                .max(dp(12));
            let line = (em * 4 + 2) / 3;
            let width = 33 * em;
            let gap = dp(4)
                .min((max_width - width) / 12)
                .min((max_height - 2 * em - 10 * line - dp(30)) / 35)
                .max(1);
            let margin = 6 * gap;
            let fonts = Fonts::new(dpi, em)?;
            let place = |child, font: HFONT, x, y, w, h| {
                SendMessageW(
                    child,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
                let _ = MoveWindow(child, x, y, w, h, true);
            };
            let row = |child, font, y, height| place(child, font, margin, y, width, height);
            let mut y = margin;
            row(self.status, fonts.heading, y, 2 * em);
            y += 2 * em + gap;
            row(self.detail, fonts.body, y, line * 2);
            y += 2 * line + 5 * gap;

            let column = (width - 6 * gap) / 3;
            let item = line + dp(6);
            for (i, choice) in self.video.iter().enumerate() {
                let x = margin + i as i32 * (column + 3 * gap);
                place(choice.label, fonts.label, x, y, column, line);
                // A dropdown's window height includes its expanded list.
                place(choice.list, fonts.body, x, y + line + gap, column, 5 * item);
                for index in [0, usize::MAX] {
                    SendMessageW(
                        choice.list,
                        CB_SETITEMHEIGHT,
                        Some(WPARAM(index)),
                        Some(LPARAM(item as isize)),
                    );
                }
            }
            y += 2 * line + dp(14) + 2 * gap;
            row(self.compatibility, fonts.body, y, line);
            y += line + 5 * gap;
            row(self.access, fonts.label, y, line);
            y += line + gap;
            row(self.scope, fonts.body, y, line);
            y += line + 2 * gap;
            row(self.clipboard.checkbox, fonts.body, y, line);
            y += line + gap;
            let indent = dp(20);
            place(
                self.clipboard.hint,
                fonts.body,
                margin + indent,
                y,
                width - indent,
                line,
            );
            y += line + 6 * gap;

            let button = line + dp(16);
            let right = margin + width;
            place(self.open, fonts.body, margin, y, 10 * em, button);
            place(
                self.stop,
                fonts.body,
                right - 17 * em - 3 * gap,
                y,
                6 * em,
                button,
            );
            place(self.start, fonts.label, right - 11 * em, y, 11 * em, button);
            let first = self.fonts.replace(fonts).is_none();
            let w = width + 2 * margin + border.right - border.left;
            let h = y + button + margin + border.bottom - border.top;
            let mut rect = RECT::default();
            GetWindowRect(hwnd, &mut rect).map_err(|_| FAILED)?;
            let (x, y) = if first {
                (
                    (work.left + work.right - w) / 2,
                    (work.top + work.bottom - h) / 2,
                )
            } else {
                (
                    rect.left.min(work.right - w).max(work.left),
                    rect.top.min(work.bottom - h).max(work.top),
                )
            };
            if (rect.left, rect.top, rect.right, rect.bottom) != (x, y, x + w, y + h) {
                SetWindowPos(hwnd, None, x, y, w, h, SWP_NOACTIVATE | SWP_NOZORDER)
                    .map_err(|_| FAILED)?;
            }
        }
        Ok(())
    }
}

fn text_scale() -> i32 {
    let mut percent = 0u32;
    let mut bytes = size_of::<u32>() as u32;
    // SAFETY: read only the current user's optional accessibility DWORD.
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Accessibility"),
            w!("TextScaleFactor"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut percent).cast()),
            Some(&mut bytes),
        )
    };
    if result == ERROR_SUCCESS {
        percent.clamp(100, 225) as i32
    } else {
        100
    }
}

struct Fonts {
    body: HFONT,
    label: HFONT,
    heading: HFONT,
}

impl Fonts {
    fn new(dpi: u32, em: i32) -> Result<Self, &'static str> {
        let mut metrics = NONCLIENTMETRICSW {
            cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        // SAFETY: the metrics buffer is sized for this target. Font creation
        // copies the system message font's family, charset and rendering flags.
        unsafe {
            SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS.0,
                metrics.cbSize,
                Some((&raw mut metrics).cast()),
                0,
                dpi,
            )
            .map_err(|_| FAILED)?;
            let font = |height: i32, weight| {
                CreateFontIndirectW(&LOGFONTW {
                    lfHeight: -height,
                    lfWeight: weight,
                    ..metrics.lfMessageFont
                })
            };
            let fonts = Self {
                body: font(em, 400),
                label: font(em, 600),
                heading: font(em * 3 / 2, 600),
            };
            if fonts.body.is_invalid() || fonts.label.is_invalid() || fonts.heading.is_invalid() {
                return Err(FAILED);
            }
            Ok(fonts)
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for font in [self.body, self.label, self.heading] {
            if !font.is_invalid() {
                // SAFETY: all children have switched fonts or were destroyed.
                unsafe {
                    let _ = DeleteObject(font.into());
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
#[ignore = "creates private Win32 controls; run only in the disposable ARM64 guest"]
fn video_controls_lock_until_the_approved_group_ends() {
    use windows::Win32::{
        System::LibraryLoader::GetModuleHandleW, UI::Input::KeyboardAndMouse::IsWindowEnabled,
    };
    use windows::core::PCWSTR;

    // SAFETY: hidden, thread-owned controls. No profile, app session, input,
    // network, clipboard or capture is used by this test.
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(PCWSTR::null()).unwrap().0);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!(""),
            window_style(),
            0,
            0,
            1,
            1,
            None,
            None,
            Some(instance),
            None,
        )
        .unwrap();
        let mut controls = Controls::new(hwnd, instance).unwrap();
        assert_eq!(
            controls.review().unwrap().to_string(),
            "H.264  ·  24 Mbps  ·  60 fps"
        );
        for (choice, index) in controls.video.iter().zip([1, 0, 0]) {
            SendMessageW(choice.list, CB_SETCURSEL, Some(WPARAM(index)), None);
        }
        let group = controls.review().unwrap();
        assert_eq!(group.to_string(), "HEVC  ·  12 Mbps  ·  30 fps");
        for approved in [Some(group), group.reconnect(false), None] {
            controls.permissions(approved);
            controls.layout(hwnd).unwrap();
            for choice in &controls.video {
                assert_eq!(IsWindowEnabled(choice.list).as_bool(), approved.is_none());
            }
            assert_eq!(controls.review().unwrap().to_string(), group.to_string());
        }
        DestroyWindow(hwnd).unwrap();
    }
}
