//! Bound to the control thread. Windows owns these shared system cursors;
//! only hints from a fixed vocabulary cross the network, never handles.
use union_core::wire::CursorShape;
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetCursorInfo, HCURSOR, IDC_CROSS, IDC_HAND, IDC_IBEAM, IDC_SIZENS,
    IDC_SIZEWE, LoadCursorW,
};

pub(crate) struct SystemCursors([(Option<HCURSOR>, CursorShape); 5]);

impl SystemCursors {
    pub(crate) fn load() -> Self {
        Self(
            [
                (IDC_IBEAM, CursorShape::Text),
                (IDC_HAND, CursorShape::Hand),
                (IDC_CROSS, CursorShape::Cross),
                (IDC_SIZEWE, CursorShape::Horizontal),
                (IDC_SIZENS, CursorShape::Vertical),
            ]
            .map(|(resource, shape)| {
                // SAFETY: predefined MAKEINTRESOURCE names with a null module
                // return shared handles, never destroyed by the caller.
                (unsafe { LoadCursorW(None, resource) }.ok(), shape)
            }),
        )
    }

    pub(crate) fn shape(&self) -> CursorShape {
        let mut current = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: sized writable structure, synchronous call, no retained pointer.
        if unsafe { GetCursorInfo(&mut current) }.is_err() || current.flags != CURSOR_SHOWING {
            return CursorShape::Arrow;
        }
        self.0
            .iter()
            .find_map(|&(handle, shape)| (handle == Some(current.hCursor)).then_some(shape))
            .unwrap_or(CursorShape::Arrow)
    }
}
