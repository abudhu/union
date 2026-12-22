//! Whether Windows currently delivers this process's injected input. With a
//! window of higher integrity in front it drops every record, and
//! GetAsyncKeyState reads as up even for a key that is still down.
use std::sync::LazyLock;
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE},
    Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
        TOKEN_QUERY, TokenIntegrityLevel,
    },
    System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    },
    UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
};

fn integrity(process: HANDLE) -> Option<u32> {
    let mut token = HANDLE::default();
    // SAFETY: the process handle is live for this call; the out handle is owned.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.ok()?;
    // TOKEN_MANDATORY_LABEL and its single-authority SID, suitably aligned.
    let mut label = [0u64; 8];
    let mut bytes = 0;
    // SAFETY: the buffer outlives the call and its exact size is passed.
    let read = unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(label.as_mut_ptr().cast()),
            size_of_val(&label) as u32,
            &mut bytes,
        )
    };
    // SAFETY: the single owned handle, no further use.
    let _ = unsafe { CloseHandle(token) };
    read.ok()?;
    // SAFETY: success initialized the label; its SID points into the buffer.
    unsafe {
        let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let last = u32::from(*GetSidSubAuthorityCount(sid)).checked_sub(1)?;
        Some(*GetSidSubAuthority(sid, last))
    }
}

/// False also covers no foreground window and a process we cannot query.
/// Reads one integrity level; no title, path or identity is retained.
pub(crate) fn accepts_input() -> bool {
    // SAFETY: the pseudo-handle is borrowed.
    static OWN: LazyLock<Option<u32>> = LazyLock::new(|| integrity(unsafe { GetCurrentProcess() }));
    let Some(own) = *OWN else {
        return false;
    };
    let mut pid = 0;
    // SAFETY: a stale or null window yields zero. The process handle is owned.
    let process = unsafe {
        if GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid)) == 0 {
            return false;
        }
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
    };
    let Ok(process) = process else {
        return false;
    };
    let level = integrity(process);
    // SAFETY: the single owned handle, no further use.
    let _ = unsafe { CloseHandle(process) };
    level.is_some_and(|level| level <= own)
}
