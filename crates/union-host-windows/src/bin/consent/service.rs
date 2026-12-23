//! Session 0. Admits one caller at a time on each pipe and starts its helper.
//! Parses nothing from a pipe: the helper reads the first message.
use super::{helper, input};
use std::{
    ffi::c_void,
    io::Write,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::atomic::{AtomicPtr, Ordering},
    time::Duration,
};
use union_host_windows::{
    consent::{self, HOST, Refusal, Reply},
    elevated,
};
use windows::{
    Win32::{
        Foundation::{
            E_ACCESSDENIED, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, LocalFree,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            DuplicateTokenEx, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, SecurityImpersonation,
            SetTokenInformation, TOKEN_ALL_ACCESS, TokenPrimary, TokenSessionId,
        },
        Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, PIPE_ACCESS_DUPLEX,
        },
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId,
                GetNamedPipeClientSessionId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
            },
            RemoteDesktop::WTSGetActiveConsoleSessionId,
            Services::{
                RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
                SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_STATUS,
                SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOPPED,
                SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
                StartServiceCtrlDispatcherW,
            },
            Threading::{
                CREATE_NO_WINDOW, CreateProcessAsUserW, GetCurrentProcess, INFINITE,
                OpenProcessToken, PROCESS_INFORMATION, STARTUPINFOW, WaitForSingleObject,
            },
        },
    },
    core::{Error, HSTRING, PCWSTR, PWSTR, Result, w},
};

// Own-process service: SCM ignores this name.
const NAME: PCWSTR = w!("UnionConsent");
// LocalSystem, and signed-in users with read, write and nothing else. In
// particular no right to create another instance of the pipe. The host checks
// the owner, so it is explicit.
const ACCESS: PCWSTR = w!("O:SYD:P(A;;GA;;;SY)(A;;0x12018b;;;IU)");

/// Each pipe leads to one kind of helper on one desktop. A host can hold both:
/// the input helper stays for the session, the consent helper for a prompt.
#[derive(Clone, Copy)]
struct Lane {
    pipe: &'static str,
    desktop: &'static str,
}

const CONSENT: Lane = Lane {
    pipe: consent::PIPE,
    desktop: helper::DESKTOP,
};
const ELEVATED: Lane = Lane {
    pipe: elevated::PIPE,
    desktop: input::DESKTOP,
};

pub(super) fn owned(handle: HANDLE) -> OwnedHandle {
    // SAFETY: callers pass a valid handle that they alone own.
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

pub(super) fn raw(handle: &impl AsRawHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

static STATUS: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

fn report(state: SERVICE_STATUS_CURRENT_STATE) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP
        } else {
            0
        },
        ..Default::default()
    };
    // SAFETY: the registered handle is process-lived; the status is copied.
    let _ = unsafe {
        SetServiceStatus(
            SERVICE_STATUS_HANDLE(STATUS.load(Ordering::Acquire)),
            &status,
        )
    };
}

unsafe extern "system" fn control(code: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    match code {
        SERVICE_CONTROL_STOP => {
            // The dispatcher returns once this is answered and the process
            // exits. Exiting here would leave the caller without an answer.
            // Helpers watch this process; there is no other state to unwind.
            report(SERVICE_STOPPED);
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => 120, // ERROR_CALL_NOT_IMPLEMENTED
    }
}

unsafe extern "system" fn main(_: u32, _: *mut PWSTR) {
    // SAFETY: a static callback without context, on the SCM's service thread.
    let Ok(status) = (unsafe { RegisterServiceCtrlHandlerExW(NAME, Some(control), None) }) else {
        return;
    };
    STATUS.store(status.0, Ordering::Release);
    report(SERVICE_RUNNING);
    std::thread::spawn(|| ELEVATED.run());
    CONSENT.run();
}

pub(super) fn run() -> Result<()> {
    let mut name = [0u16];
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: a null-terminated table that outlives this blocking call. It
    // fails unless the service manager started this process.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
}

impl Lane {
    fn run(self) -> ! {
        let mut pipe = self.listen(FILE_FLAG_FIRST_PIPE_INSTANCE);
        loop {
            self.serve(&pipe);
            // Before the old instance closes, so that the name is never free.
            pipe = self.listen(Default::default());
        }
    }

    fn listen(self, first: FILE_FLAGS_AND_ATTRIBUTES) -> OwnedHandle {
        loop {
            match create(self.pipe, first) {
                Ok(pipe) => return pipe,
                // Another program has the name, or memory is short.
                Err(_) => std::thread::sleep(Duration::from_secs(1)),
            }
        }
    }

    fn serve(self, pipe: &OwnedHandle) {
        // SAFETY: a synchronous wait on the owned server end.
        if let Err(error) = unsafe { ConnectNamedPipe(raw(pipe), None) }
            && error.code() != ERROR_PIPE_CONNECTED.to_hresult()
        {
            // A caller that already left needs no delay. Anything else might
            // repeat at once, which must not become a busy loop.
            if error.code() != ERROR_NO_DATA.to_hresult() {
                std::thread::sleep(Duration::from_secs(1));
            }
            return;
        }
        let (why, error) = match admit(pipe) {
            Err(error) => (Refusal::Caller, error),
            Ok(session) => match launch(session, self.desktop, pipe) {
                // One helper at a time. It exits when the host closes its end.
                // SAFETY: the process handle is owned for the whole wait.
                Ok(process) => unsafe {
                    WaitForSingleObject(raw(&process), INFINITE);
                    return;
                },
                Err(error) => (Refusal::Launch, error),
            },
        };
        if let Ok(pipe) = pipe.try_clone() {
            let reply = Reply::Refused(why as u32, error.code().0 as u32).encode();
            // The caller may already be gone; the next one starts clean.
            let _ = std::fs::File::from(pipe).write_all(&reply);
        }
    }
}

fn create(name: &str, first: FILE_FLAGS_AND_ATTRIBUTES) -> Result<OwnedHandle> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: constant SDDL. The descriptor is freed once, after its only use.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            ACCESS,
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?;
        let pipe = CreateNamedPipeW(
            &HSTRING::from(name),
            PIPE_ACCESS_DUPLEX | first,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            // Only one ever listens. A caller that lingers keeps its own.
            PIPE_UNLIMITED_INSTANCES,
            256,
            256,
            0,
            Some(&SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0,
                bInheritHandle: false.into(),
            }),
        );
        let failed = pipe.is_invalid().then(Error::from_win32);
        LocalFree(Some(HLOCAL(descriptor.0)));
        match failed {
            Some(error) => Err(error),
            None => Ok(owned(pipe)),
        }
    }
}

/// The installed host in the console session. Only administrators can write
/// its directory. This identifies the program file, not what other code of
/// the same user may have done to the process.
fn admit(pipe: &OwnedHandle) -> Result<u32> {
    let denied = || Error::from_hresult(E_ACCESSDENIED);
    let (mut pid, mut session) = (0, 0);
    // SAFETY: a connected server end and two writable integers.
    let console = unsafe {
        GetNamedPipeClientProcessId(raw(pipe), &mut pid)?;
        GetNamedPipeClientSessionId(raw(pipe), &mut session)?;
        WTSGetActiveConsoleSessionId()
    };
    if session == 0 || session != console {
        return Err(denied());
    }
    let expected = std::env::current_exe()?.with_file_name(HOST);
    let actual = helper::image(pid)?;
    if !expected
        .to_str()
        .is_some_and(|path| path.eq_ignore_ascii_case(&actual))
    {
        return Err(denied());
    }
    Ok(session)
}

/// This same program as LocalSystem on one desktop of the console session.
/// Handles cannot be inherited across sessions, so the helper copies the pipe.
fn launch(session: u32, desktop: &str, pipe: &OwnedHandle) -> Result<OwnedHandle> {
    let mut place: Vec<u16> = format!(r"winsta0\{desktop}")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut command: Vec<u16> = format!(
        "\"{}\" {} {} {}",
        std::env::current_exe()?.display(),
        desktop,
        std::process::id(),
        pipe.as_raw_handle().addr(),
    )
    .encode_utf16()
    .chain([0])
    .collect();
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: own token duplicated and owned; every buffer outlives its call;
    // success transfers both process and thread handles.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut token)?;
        let token = owned(token);
        let mut primary = HANDLE::default();
        DuplicateTokenEx(
            raw(&token),
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        )?;
        let primary = owned(primary);
        SetTokenInformation(
            raw(&primary),
            TokenSessionId,
            (&raw const session).cast(),
            size_of::<u32>() as u32,
        )?;
        CreateProcessAsUserW(
            Some(raw(&primary)),
            None,
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            None,
            &STARTUPINFOW {
                cb: size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(place.as_mut_ptr()),
                ..Default::default()
            },
            &mut info,
        )?;
    }
    drop(owned(info.hThread));
    Ok(owned(info.hProcess))
}
