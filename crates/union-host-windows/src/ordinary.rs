use windows::Win32::{
    Foundation::{CloseHandle, HANDLE},
    Security::{
        GetTokenInformation, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TokenElevation, TokenSessionId,
        TokenUIAccess,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

// No elevation, privileged UI access or service session. Query our own token only.
pub(crate) fn ordinary_process() -> bool {
    let mut token = HANDLE::default();
    // SAFETY: the process pseudo-handle is borrowed; the out handle is owned.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let scalar = |class: TOKEN_INFORMATION_CLASS| {
        let mut value = u32::MAX;
        let mut bytes = 0;
        // SAFETY: TokenSessionId and TokenUIAccess are DWORDs. TOKEN_ELEVATION
        // is a single DWORD (TokenIsElevated). Require the exact return size.
        unsafe {
            GetTokenInformation(
                token,
                class,
                Some((&mut value as *mut u32).cast()),
                size_of::<u32>() as u32,
                &mut bytes,
            )
        }
        .ok()?;
        (bytes as usize == size_of::<u32>()).then_some(value)
    };
    let ordinary = scalar(TokenElevation) == Some(0)
        && scalar(TokenUIAccess) == Some(0)
        && scalar(TokenSessionId).is_some_and(|id| id != 0 && id != u32::MAX);
    // SAFETY: the single owned handle from OpenProcessToken, no further use.
    unsafe { CloseHandle(token) }.is_ok() && ordinary
}
