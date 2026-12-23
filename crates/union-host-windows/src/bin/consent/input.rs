//! One LocalSystem process on the ordinary desktop for one connected host
//! whose operator turned on control of administrator windows. It only inserts
//! the records it is asked for. The host decides who may ask and when; it has
//! the pairing, the lease and the picture.
use super::helper::{Desktop, adopt};
use std::{
    io::{Read, Write},
    time::Duration,
};
use union_host_windows::{
    consent::{Handles, Refusal, Reply},
    elevated::{Held, Request},
};
use windows::{
    Win32::{
        Foundation::{ERROR_ACCESS_DISABLED_BY_POLICY, ERROR_SUCCESS},
        System::{
            Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW},
            RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId},
            Threading::GetCurrentProcessId,
        },
    },
    core::{Error, Result, w},
};

#[path = "../../injection.rs"]
mod injection;

pub(super) const DESKTOP: &str = "default";

/// With UAC set not to dim the screen, prompts appear on this desktop, and
/// even a cleanup release could answer one. Windows applies a change at once.
fn prompts_stay_secure() -> bool {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: constant names and one DWORD output with its exact size.
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System"),
            w!("PromptOnSecureDesktop"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    read == ERROR_SUCCESS && value == 1
}

/// False once another user has the console.
fn at_console() -> bool {
    let mut session = 0;
    // SAFETY: this process's own id and one writable integer.
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut session).is_ok()
            && session == WTSGetActiveConsoleSessionId()
    }
}

pub(super) fn run(service: u32, pipe: usize) -> Result<()> {
    let mut pipe = adopt(service, pipe)?;
    let prepared = if prompts_stay_secure() {
        Desktop::current(DESKTOP)
    } else {
        Err(Error::from_hresult(
            ERROR_ACCESS_DISABLED_BY_POLICY.to_hresult(),
        ))
    };
    let desktop = match prepared {
        Ok(desktop) => desktop,
        Err(error) => {
            let code = error.code().0 as u32;
            pipe.write_all(&Reply::Refused(Refusal::Setup as u32, code).encode())?;
            return Err(error);
        }
    };
    pipe.write_all(&Reply::Ready(Handles::default()).encode())?;

    let mut held = Held::default();
    let mut message = [0; Request::LEN];
    while pipe.read_exact(&mut message).is_ok() {
        if !prompts_stay_secure() {
            // The host settles its own keys, without reaching a prompt.
            return Ok(());
        }
        // A permission prompt or the lock screen takes the input away. Only
        // the consent helper may act there.
        let yes = desktop.receives_input()
            && match Request::decode(message) {
                Some(Request::Insert(action)) => {
                    let sent = injection::send(action);
                    if sent {
                        held.note(action);
                    }
                    sent
                }
                Some(Request::Available(input)) => {
                    let up = injection::available(input);
                    if up {
                        held.settle(input);
                    }
                    up
                }
                None => false,
            };
        if pipe.write_all(&[yes.into()]).is_err() {
            break;
        }
    }
    // The host lets go of everything before it leaves, unless it crashed or
    // a prompt or the lock screen had the input. Those keys stay down until
    // this desktop is back. The service waits too, so another user's host must
    // not be kept out.
    let mut waited = false;
    while !held.is_empty() && !desktop.receives_input() {
        if !at_console() {
            return Ok(());
        }
        waited = true;
        std::thread::sleep(Duration::from_millis(100));
    }
    if prompts_stay_secure() {
        // After a wait, a key can be up already.
        for action in held.releases(|input| !waited || !injection::available(input)) {
            injection::send(action);
        }
    }
    Ok(())
}
