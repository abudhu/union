#![cfg(windows)]

#[path = "../src/drag.rs"]
mod drag;
#[path = "../src/file_drop.rs"]
mod file_drop;
#[path = "drag/gesture.rs"]
mod gesture;
#[path = "drag/lane.rs"]
mod lane;
#[path = "drag/live.rs"]
mod live;

use std::{cell::RefCell, path::PathBuf, rc::Rc};
use windows::Win32::{
    Foundation::{DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DV_E_LINDEX, E_FAIL, HWND, POINTL, S_OK},
    System::{Com::DATADIR_GET, Ole::*, SystemServices::MK_LBUTTON},
    UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, IsWindowVisible, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_POPUP,
    },
};
use windows_core::w;

struct Window(HWND);
impl Window {
    fn offscreen() -> Self {
        // SAFETY: creates an unshown built-in STATIC class window on this STA.
        Self(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("Union Offscreen Drag"),
                WS_POPUP,
                0,
                0,
                64,
                64,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        })
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: this test owns the window and stays on its thread.
        unsafe {
            DestroyWindow(self.0).unwrap();
        }
    }
}

#[test]
fn drag_copy_offscreen_ole_objects() {
    // Only an owned, never-visible window; no OLE modal loop, shell window,
    // native clipboard, or pointer input.
    let sta = drag::OleSta::enter().unwrap();
    let window = Window::offscreen();
    let roots = vec![
        PathBuf::from(r"C:\Synthetic\résumé.txt"),
        PathBuf::from(r"C:\Synthetic\資料"),
    ];
    let intent = drag::Intent::new();
    let data = drag::data(&roots, &intent).unwrap();
    let source = drag::source(&intent);
    let format = drag::format();
    // SAFETY: live test objects and initialized caller-owned FORMATETC.
    unsafe {
        let enumerator = data.EnumFormatEtc(DATADIR_GET.0 as u32).unwrap();
        let mut formats = [format; 2];
        let mut fetched = 0;
        assert_eq!(
            enumerator.Next(&mut formats, Some(&mut fetched)),
            windows::Win32::Foundation::S_FALSE
        );
        assert_eq!(fetched, 1);
        assert_eq!(formats[0].cfFormat, CF_HDROP.0 as u16);
        assert_eq!(data.QueryGetData(&format), S_OK);
        let wrong_index = windows::Win32::System::Com::FORMATETC {
            lindex: 0,
            ..format
        };
        assert_eq!(data.QueryGetData(&wrong_index), DV_E_LINDEX);
        assert_eq!(
            data.GetData(&wrong_index).err().unwrap().code(),
            DV_E_LINDEX
        );
        assert_eq!(drag::paths(&data).unwrap(), roots);

        let portal = Rc::new(RefCell::new(drag::Portal::default()));
        let target = drag::target(&portal);
        let registration = sta.register(window.0, &target).unwrap();
        assert!(!IsWindowVisible(window.0).as_bool());
        assert!(sta.register(window.0, &target).is_err());
        drop(registration);
        let _registration = sta.register(window.0, &target).unwrap();
        let pt = POINTL::default();
        let mut effect = DROPEFFECT_COPY;
        target
            .DragEnter(&data, MK_LBUTTON, pt, &mut effect)
            .unwrap();
        assert_eq!(effect.0, DROPEFFECT_NONE.0);
        assert!(portal.borrow_mut().take().is_none());
        portal.borrow_mut().arm();
        effect = DROPEFFECT_MOVE;
        target
            .DragEnter(&data, MK_LBUTTON, pt, &mut effect)
            .unwrap();
        assert_eq!(effect.0, DROPEFFECT_NONE.0);
        assert!(portal.borrow_mut().take().is_none());
        portal.borrow_mut().arm();
        effect = DROPEFFECT_COPY;
        target
            .DragEnter(&data, MK_LBUTTON, pt, &mut effect)
            .unwrap();
        target.DragLeave().unwrap();
        assert!(portal.borrow_mut().take().is_none());
        portal.borrow_mut().arm();
        effect = DROPEFFECT_COPY;
        target
            .DragEnter(&data, MK_LBUTTON, pt, &mut effect)
            .unwrap();
        assert_eq!(effect.0, DROPEFFECT_NONE.0);
        assert_eq!(portal.borrow_mut().take().unwrap(), roots);
        assert!(portal.borrow_mut().take().is_none());
        effect = DROPEFFECT_MOVE;
        target.Drop(&data, MK_LBUTTON, pt, &mut effect).unwrap();
        assert_eq!(effect.0, DROPEFFECT_NONE.0);
        assert_eq!(source.QueryContinueDrag(false, MK_LBUTTON), S_OK);
        assert!(intent.commit());
        assert_eq!(source.QueryContinueDrag(false, MK_LBUTTON), DRAGDROP_S_DROP);
        intent.cancel();
        assert_eq!(
            source.QueryContinueDrag(false, MK_LBUTTON),
            DRAGDROP_S_CANCEL
        );
        assert_eq!(data.QueryGetData(&format), E_FAIL);
        assert!(drag::paths(&data).is_none());
        assert!(!intent.commit());
        let escaped = drag::Intent::new();
        let escape_source = drag::source(&escaped);
        assert_eq!(
            escape_source.QueryContinueDrag(true, MK_LBUTTON),
            DRAGDROP_S_CANCEL
        );
        assert!(!escaped.commit());
    }
}
