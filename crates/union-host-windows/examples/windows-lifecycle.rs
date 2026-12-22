//! Dev-only one-shot witness for the reviewed Windows stop adapter.

use std::{ffi::OsStr, process::ExitCode};

fn opted_in<S: AsRef<OsStr>>(mut args: impl Iterator<Item = S>) -> bool {
    args.next()
        .is_some_and(|arg| arg.as_ref() == "--expect-lock")
        && args.next().is_none()
}

fn main() -> ExitCode {
    if !opted_in(std::env::args_os().skip(1)) {
        eprintln!("usage: windows-lifecycle --expect-lock");
        return ExitCode::from(2);
    }
    #[cfg(windows)]
    return native::run();
    #[cfg(not(windows))]
    {
        eprintln!("{{\"reason\":\"unsupported\",\"stop_ready_before_cleanup\":false}}");
        ExitCode::FAILURE
    }
}

#[cfg(any(windows, test))]
use std::{
    io::{self, Write},
    task::Poll,
    time::Instant,
};

#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code, reason = "Windows failure labels"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    Lock,
    OtherStop,
    OperatorClose,
    Deadline,
    Quit,
    PumpWaitFailed,
    CallbackFailed,
    ModuleHandleFailed,
    ClassRegisterFailed,
    WindowCreateFailed,
    WindowBindingFailed,
    WindowContext,
    SessionQueryFailed,
    SessionContext,
    WtsRegisterFailed,
    UnexpectedInitialStop,
    ReadyOutputFailed,
}

#[cfg(any(windows, test))]
fn record_notification(
    end: &mut Option<Reason>,
    lock: bool,
    observe_and_poll: impl FnOnce() -> Poll<()>,
) {
    if end.is_none() && observe_and_poll().is_ready() {
        *end = Some(if lock {
            Reason::Lock
        } else {
            Reason::OtherStop
        });
    }
}

#[cfg(any(windows, test))]
fn checkpoint(end: Option<Reason>, now: Instant, deadline: Instant) -> Option<Reason> {
    if now >= deadline {
        Some(Reason::Deadline)
    } else {
        end
    }
}

#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code, reason = "Windows cleanup labels"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    NotAttempted,
    Ok,
    Failed,
}

#[cfg(any(windows, test))]
#[derive(serde::Serialize)]
struct Report {
    reason: Reason,
    stop_ready_before_cleanup: bool,
    wts_unregister: Step,
    window_destroy: Step,
    class_unregister: Step,
    callback_failed: bool,
}

#[cfg(any(windows, test))]
impl Report {
    fn finish(
        reason: Reason,
        retire: impl FnOnce() -> Step,
        destroy: impl FnOnce() -> Step,
        unregister_class: impl FnOnce() -> Step,
    ) -> Self {
        // Freeze the observation before close/Drop can resolve the receiver.
        let stop_ready_before_cleanup = matches!(reason, Reason::Lock | Reason::OtherStop);
        let wts_unregister = retire();
        let window_destroy = destroy();
        let class_unregister = unregister_class();
        Self {
            reason,
            stop_ready_before_cleanup,
            wts_unregister,
            window_destroy,
            class_unregister,
            callback_failed: false,
        }
    }

    fn success(&self) -> bool {
        self.reason == Reason::Lock
            && self.stop_ready_before_cleanup
            && self.wts_unregister == Step::Ok
            && self.window_destroy == Step::Ok
            && self.class_unregister == Step::Ok
            && !self.callback_failed
    }
}

#[cfg(any(windows, test))]
fn write_record(out: &mut dyn Write, line: &[u8]) -> io::Result<()> {
    out.write_all(line)?;
    out.flush()
}

#[cfg(any(windows, test))]
fn ready_then_wait(out: &mut dyn Write, wait: impl FnOnce() -> Reason) -> Reason {
    if write_record(out, b"READY\n").is_err() {
        return Reason::ReadyOutputFailed;
    }
    wait()
}

#[cfg(any(windows, test))]
fn admit_file_output<W>(
    is_disk: bool,
    verify_mode: impl FnOnce() -> bool,
    writable_regular: impl FnOnce() -> io::Result<W>,
) -> io::Result<W> {
    if !is_disk || !verify_mode() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    writable_regular()
}

#[cfg(any(windows, test))]
fn verified_file_mode(
    returned_success: bool,
    completed_success: bool,
    bytes_returned: usize,
    supported_mode: impl FnOnce() -> bool,
) -> bool {
    // FILE_MODE_INFORMATION is one ULONG. Do not read Mode on partial/failed output.
    returned_success && completed_success && bytes_returned == size_of::<u32>() && supported_mode()
}

#[cfg(any(windows, test))]
fn run_with_output<W: Write>(
    open: impl FnOnce() -> io::Result<W>,
    probe: impl FnOnce(&mut dyn Write) -> Report,
) -> ExitCode {
    let Ok(mut out) = open() else {
        return ExitCode::FAILURE;
    };
    let report = probe(&mut out);
    let Ok(mut line) = serde_json::to_vec(&report) else {
        return ExitCode::FAILURE;
    };
    line.push(b'\n');
    if write_record(&mut out, &line).is_ok() && report.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(any(windows, test))]
#[path = "../src/windows_lifecycle.rs"]
mod windows_lifecycle;

#[cfg(windows)]
mod native {
    use super::{
        Reason, Report, Step, admit_file_output, checkpoint, ready_then_wait, record_notification,
        run_with_output, verified_file_mode,
    };
    use crate::windows_lifecycle::{
        Stop,
        native::{Failure, WindowLifecycle},
    };
    use std::{
        cell::{Cell, RefCell},
        fs::File,
        future::Future,
        io::{self, Write},
        os::windows::io::{FromRawHandle, OwnedHandle},
        panic::catch_unwind,
        pin::Pin,
        process::ExitCode,
        task::{Context, Poll, Waker},
        time::{Duration, Instant},
    };
    use windows::{
        Wdk::{
            Foundation::{NtQueryObject, ObjectBasicInformation},
            Storage::FileSystem::{
                FILE_MODE_INFORMATION, FILE_SEQUENTIAL_ONLY, FILE_SYNCHRONOUS_IO_NONALERT,
                FILE_WRITE_THROUGH, FileModeInformation, NtQueryInformationFile,
            },
        },
        Win32::{
            Foundation::{
                DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
                STATUS_SUCCESS, STATUS_UNSUCCESSFUL, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
            },
            Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, FILE_APPEND_DATA, FILE_ATTRIBUTE_DEVICE,
                FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_TYPE_DISK,
                FILE_WRITE_DATA, GetFileInformationByHandle, GetFileType,
            },
            System::{
                Console::{GetStdHandle, STD_OUTPUT_HANDLE},
                IO::IO_STATUS_BLOCK,
                LibraryLoader::GetModuleHandleW,
                Threading::GetCurrentProcess,
                WindowsProgramming::PUBLIC_OBJECT_BASIC_INFORMATION,
            },
            UI::WindowsAndMessaging::{
                CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
                MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW,
                QS_ALLINPUT, RegisterClassW, UnregisterClassW, WINDOW_EX_STYLE, WM_CLOSE,
                WM_NCCREATE, WM_POWERBROADCAST, WM_QUIT, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSW,
                WS_CAPTION, WS_SYSMENU, WS_VISIBLE, WTS_SESSION_LOCK,
            },
        },
        core::{PCWSTR, w},
    };

    const CLASS: PCWSTR = w!("UnionDevWindowsLifecycleLockProbe");
    const BUDGET: Duration = Duration::from_secs(30);

    fn synchronous_file_mode(handle: HANDLE) -> bool {
        let mut mode = FILE_MODE_INFORMATION::default();
        let mut iosb = IO_STATUS_BLOCK::default();
        iosb.Anonymous.Status = STATUS_UNSUCCESSFUL;
        // SAFETY: this live duplicate and both correctly sized stack outputs
        // are valid for the call. FileModeInformation is answered directly by
        // the I/O manager, without sending a query IRP to the filesystem, even
        // on an overlapped handle (Microsoft's IRP_MJ_QUERY_INFORMATION docs).
        // No pending filesystem request can retain these buffers. Any return
        // other than exact success is rejected, not treated as mode evidence.
        let status = unsafe {
            NtQueryInformationFile(
                handle,
                &mut iosb,
                std::ptr::from_mut(&mut mode).cast(),
                size_of::<FILE_MODE_INFORMATION>() as u32,
                FileModeInformation,
            )
        };
        let returned_success = status == STATUS_SUCCESS;
        // SAFETY: initialized as a status; this query's documented output is Status.
        let completed_success =
            returned_success && unsafe { iosb.Anonymous.Status == STATUS_SUCCESS };
        verified_file_mode(
            returned_success,
            completed_success,
            iosb.Information,
            || {
                // Write-through and the sequential hint work with normal byte writes.
                // Do not admit alertable, unbuffered or other modes.
                let optional = FILE_WRITE_THROUGH.0 | FILE_SEQUENTIAL_ONLY.0;
                mode.Mode & !optional == FILE_SYNCHRONOUS_IO_NONALERT.0
            },
        )
    }

    fn inherited_output() -> io::Result<File> {
        // SAFETY: read the process's stdout slot; the projection rejects NULL and -1.
        let inherited =
            unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }.map_err(|_| io::ErrorKind::NotConnected)?;
        let mut duplicate = HANDLE::default();
        // SAFETY: same-process duplication with a valid out parameter; no ownership
        // of the raw table entry is assumed and DUPLICATE_CLOSE_SOURCE is not used.
        unsafe {
            let process = GetCurrentProcess();
            DuplicateHandle(
                process,
                inherited,
                process,
                &mut duplicate,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        }
        .map_err(|_| io::ErrorKind::NotConnected)?;
        if duplicate.is_invalid() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        // SAFETY: successful, non-sentinel DuplicateHandle result transfers this handle only.
        let owned = unsafe { OwnedHandle::from_raw_handle(duplicate.0) };
        // SAFETY: queries on the still-owned duplicate, not the process-table entry.
        let disk = unsafe { GetFileType(duplicate) } == FILE_TYPE_DISK;
        admit_file_output(
            disk,
            || synchronous_file_mode(duplicate),
            || {
                require_writable_regular_file(duplicate)?;
                Ok(File::from(owned))
            },
        )
    }

    fn require_writable_regular_file(handle: HANDLE) -> io::Result<()> {
        let mut info = PUBLIC_OBJECT_BASIC_INFORMATION::default();
        // SAFETY: a live handle and a writable buffer of the size and type required
        // for ObjectBasicInformation. This checks access without sending test bytes.
        let status = unsafe {
            NtQueryObject(
                Some(handle),
                ObjectBasicInformation,
                Some(std::ptr::from_mut(&mut info).cast()),
                std::mem::size_of_val(&info) as u32,
                None,
            )
        };
        if status != STATUS_SUCCESS
            || info.GrantedAccess & (FILE_WRITE_DATA.0 | FILE_APPEND_DATA.0) == 0
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut metadata = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: a live synchronous disk handle and a valid stack output.
        unsafe { GetFileInformationByHandle(handle, &mut metadata) }
            .map_err(|_| io::ErrorKind::Unsupported)?;
        let non_regular =
            FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_DEVICE.0 | FILE_ATTRIBUTE_REPARSE_POINT.0;
        if metadata.dwFileAttributes == 0 || metadata.dwFileAttributes & non_regular != 0 {
            return Err(io::ErrorKind::Unsupported.into());
        }
        // The supervisor chooses a local file; neither disk type nor metadata proves locality.
        Ok(())
    }

    struct Active {
        lifecycle: WindowLifecycle,
        stop: Stop,
        deadline: Instant,
    }

    struct Bridge {
        window: Option<HWND>,
        end: Option<Reason>,
        active: Option<Active>,
    }

    thread_local! {
        // Only installed around this one class/window on the main thread. No
        // borrow of it survives a call that can dispatch a window message.
        static BRIDGE: RefCell<Option<Bridge>> = const { RefCell::new(None) };
        static CALLBACK_FAILED: Cell<bool> = const { Cell::new(false) };
    }

    fn poll_stop(stop: &mut Stop) -> Poll<()> {
        // No executor, no worker, and no waker that can reenter this window.
        Pin::new(stop).poll(&mut Context::from_waker(Waker::noop()))
    }

    unsafe extern "system" fn wndproc(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match catch_unwind(|| {
            BRIDGE.with_borrow_mut(|bridge| {
                let Some(bridge) = bridge else { return };
                // This private class is used for exactly one creation. Bind
                // before DefWindowProcW or any later thread dispatch can reenter.
                if message == WM_NCCREATE && bridge.window.is_none() {
                    bridge.window = Some(window);
                }
                if bridge.window != Some(window) || bridge.end.is_some() {
                    return;
                }
                if message == WM_CLOSE {
                    bridge.end = Some(Reason::OperatorClose);
                } else if matches!(message, WM_WTSSESSION_CHANGE | WM_POWERBROADCAST)
                    && let Some(active) = &mut bridge.active
                    && Instant::now() < active.deadline
                {
                    // This labels the accepted stop, not the incoming packet.
                    // WindowLifecycle owns the session/filtering decision.
                    let lock =
                        message == WM_WTSSESSION_CHANGE && wparam.0 == WTS_SESSION_LOCK as usize;
                    record_notification(&mut bridge.end, lock, || {
                        active.lifecycle.observe(window, message, wparam, lparam);
                        poll_stop(&mut active.stop)
                    });
                }
            });
            if matches!(message, WM_CLOSE | WM_WTSSESSION_CHANGE) {
                // In particular, never let the default WM_CLOSE destroy our HWND,
                // including during creation, attachment or native cleanup.
                LRESULT(0)
            } else {
                // SAFETY: unhandled message for this class, with the original
                // arguments and no Rust bridge borrow across default dispatch.
                unsafe { DefWindowProcW(window, message, wparam, lparam) }
            }
        }) {
            Ok(result) => result,
            Err(payload) => {
                let _ = CALLBACK_FAILED.try_with(|failed| failed.set(true));
                // Do not run even a user-defined panic payload destructor at FFI.
                std::mem::forget(payload);
                LRESULT(0)
            }
        }
    }

    fn callback_end() -> Option<Reason> {
        if CALLBACK_FAILED.get() {
            Some(Reason::CallbackFailed)
        } else {
            BRIDGE.with_borrow(|bridge| bridge.as_ref().and_then(|b| b.end))
        }
    }

    fn pump(window: HWND, deadline: Instant) -> Reason {
        loop {
            if let Some(reason) = checkpoint(callback_end(), Instant::now(), deadline) {
                return reason;
            }
            let mut msg = MSG::default();
            // SAFETY: valid stack out-param; NULL filters to this thread's queue.
            // Peek can synchronously dispatch sent messages before returning.
            let present = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool();
            let end = callback_end();
            let now = Instant::now();
            if let Some(reason) = checkpoint(end, now, deadline) {
                return reason;
            }
            if present {
                if msg.message == WM_QUIT {
                    return Reason::Quit;
                }
                if msg.hwnd == window && msg.message != WM_TIMER {
                    // SAFETY: only our live window's owned thread-queue message.
                    // No timer callbacks or TranslateMessage/input processing.
                    unsafe { DispatchMessageW(&msg) };
                }
                // At most one dequeued message before another cutoff check.
            } else {
                // Floor, not ceil, so the requested wait never exceeds the budget.
                let millis = (deadline - now).as_millis() as u32;
                // SAFETY: zero wait handles, a bounded timeout, and the calling
                // thread's own input queue. Neither this nor dispatch is preemptible.
                let waited = unsafe {
                    MsgWaitForMultipleObjectsEx(None, millis, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                };
                if !matches!(waited, WAIT_OBJECT_0 | WAIT_TIMEOUT) {
                    return Reason::PumpWaitFailed;
                }
            }
        }
    }

    fn wait_for_lock(window: HWND, out: &mut dyn Write) -> Reason {
        if let Some(reason) = callback_end() {
            return reason;
        }
        if !BRIDGE.with_borrow(|bridge| bridge.as_ref().and_then(|b| b.window) == Some(window)) {
            return Reason::WindowBindingFailed;
        }
        // SAFETY: this is our live top-level main-thread HWND. We are its sole
        // registrar. wndproc cannot destroy it; only probe() destroys it, after
        // the attachment (if any) has been closed on this same thread.
        let (lifecycle, mut stop, _) = match unsafe { WindowLifecycle::attach(window) } {
            Ok(attachment) => attachment,
            Err(failure) => {
                return match failure {
                    Failure::WindowContext => Reason::WindowContext,
                    Failure::SessionQuery(_) => Reason::SessionQueryFailed,
                    Failure::SessionContext => Reason::SessionContext,
                    Failure::Register(_) | Failure::Unregister(_) => Reason::WtsRegisterFailed,
                };
            }
        };
        let initially_pending = poll_stop(&mut stop).is_pending();
        let deadline = Instant::now() + BUDGET;
        BRIDGE.with_borrow_mut(|bridge| {
            bridge.as_mut().expect("main owns the bridge").active = Some(Active {
                lifecycle,
                stop,
                deadline,
            });
        });
        if let Some(reason) = callback_end() {
            return reason;
        }
        if !initially_pending {
            return Reason::UnexpectedInitialStop;
        }
        ready_then_wait(out, || pump(window, deadline))
    }

    fn step<T, E>(result: Result<T, E>) -> Step {
        if result.is_ok() {
            Step::Ok
        } else {
            Step::Failed
        }
    }

    fn probe(out: &mut dyn Write) -> Report {
        // SAFETY: NULL requests just the current executable's borrowed module.
        let instance = unsafe { GetModuleHandleW(PCWSTR::null()) }.map(HINSTANCE::from);
        let (reason, instance, window) = match instance {
            Err(_) => (Reason::ModuleHandleFailed, None, None),
            Ok(instance) => {
                let class = WNDCLASSW {
                    lpfnWndProc: Some(wndproc),
                    hInstance: instance,
                    lpszClassName: CLASS,
                    ..Default::default()
                };
                // SAFETY: static class name/procedure, live executable HINSTANCE.
                if unsafe { RegisterClassW(&class) } == 0 {
                    (Reason::ClassRegisterFailed, None, None)
                } else {
                    BRIDGE.replace(Some(Bridge {
                        window: None,
                        end: None,
                        active: None,
                    }));
                    // SAFETY: successfully registered private class on this thread;
                    // no parent, menu or application pointer passed through FFI.
                    let window = unsafe {
                        CreateWindowExW(
                            WINDOW_EX_STYLE::default(),
                            CLASS,
                            w!("Union lock probe"),
                            WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
                            CW_USEDEFAULT,
                            CW_USEDEFAULT,
                            360,
                            140,
                            None,
                            None,
                            Some(instance),
                            None,
                        )
                    };
                    match window {
                        Ok(window) => (wait_for_lock(window, out), Some(instance), Some(window)),
                        Err(_) => (Reason::WindowCreateFailed, Some(instance), None),
                    }
                }
            }
        };
        // Leave the bridge empty before any teardown FFI. WM_CLOSE still cannot
        // destroy the window by default, and teardown cannot become evidence.
        let active = BRIDGE.take().and_then(|bridge| bridge.active);
        let mut report = Report::finish(
            reason,
            || active.map_or(Step::NotAttempted, |active| step(active.lifecycle.close())),
            || {
                window.map_or(Step::NotAttempted, |window| {
                    // SAFETY: solely owned window; retirement has already been
                    // attempted once and this is our only destruction attempt.
                    step(unsafe { DestroyWindow(window) })
                })
            },
            || {
                instance.map_or(Step::NotAttempted, |instance| {
                    // SAFETY: our registered class, even if window creation failed.
                    // If destruction failed this may fail independently; don't retry.
                    step(unsafe { UnregisterClassW(CLASS, Some(instance)) })
                })
            },
        );
        report.callback_failed = CALLBACK_FAILED.get();
        report
    }

    pub(super) fn run() -> ExitCode {
        run_with_output(
            || {
                inherited_output().inspect_err(|_| {
                    let _ = writeln!(
                        io::stderr().lock(),
                        "windows-lifecycle: stdout must be redirected to a writable regular file with verified synchronous I/O"
                    );
                })
            },
            probe,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, ffi::OsStr, time::Duration};

    #[derive(Default)]
    struct TestOutput {
        bytes: Vec<u8>,
        write_fault: Option<(usize, bool)>,
        flush_fault: Option<usize>,
        flush_count: usize,
    }

    impl std::io::Write for TestOutput {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut n = buf.len().min(3); // Exercise positive short writes, too.
            if let Some((at, zero)) = self.write_fault {
                if self.bytes.len() == at {
                    self.write_fault = None;
                    return if zero {
                        Ok(0)
                    } else {
                        Err(std::io::ErrorKind::BrokenPipe.into())
                    };
                }
                n = n.min(at - self.bytes.len());
            }
            self.bytes.extend_from_slice(&buf[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.flush_count += 1;
            if self.flush_fault == Some(self.flush_count) {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            Ok(())
        }
    }

    const LOCK_RECORDS: &[u8] = b"READY\n{\"reason\":\"lock\",\"stop_ready_before_cleanup\":true,\"wts_unregister\":\"ok\",\"window_destroy\":\"ok\",\"class_unregister\":\"ok\",\"callback_failed\":false}\n";

    #[test]
    fn stdout_file_admission_rejects_pipe_socket_bucket_before_queries() {
        let mut entered = false;
        let mut queried = false;
        let mut output = TestOutput::default();
        let exit = run_with_output(
            || {
                // GetFileType reports the same non-disk bucket for pipes and sockets.
                admit_file_output(
                    false,
                    || {
                        queried = true;
                        true
                    },
                    || Ok(&mut output),
                )
            },
            |out| {
                entered = true;
                let reason = ready_then_wait(out, || Reason::Lock);
                Report::finish(reason, || Step::Ok, || Step::Ok, || Step::Ok)
            },
        );
        assert_eq!((exit, entered, queried), (ExitCode::FAILURE, false, false));
        assert!(output.bytes.is_empty());
    }

    #[test]
    fn stdout_file_admission_requires_complete_synchronous_mode() {
        let full = size_of::<u32>();
        let mut mismatches = Vec::new();
        for (case, returned, completed, bytes, compatible, should_read) in [
            ("mode unavailable", false, false, 0, false, false),
            (
                "pending or other non-success return",
                false,
                true,
                full,
                true,
                false,
            ),
            ("bad completion status", true, false, full, true, false),
            ("truncated mode", true, true, full - 1, true, false),
            ("oversized result", true, true, full + 1, true, false),
            (
                "asynchronous or unsupported mode",
                true,
                true,
                full,
                false,
                true,
            ),
        ] {
            let mut entered = false;
            let mut read_mode = false;
            let mut output = TestOutput::default();
            let exit = run_with_output(
                || {
                    admit_file_output(
                        true,
                        || {
                            verified_file_mode(returned, completed, bytes, || {
                                read_mode = true;
                                compatible
                            })
                        },
                        || Ok(&mut output),
                    )
                },
                |out| {
                    entered = true;
                    let reason = ready_then_wait(out, || Reason::Lock);
                    Report::finish(reason, || Step::Ok, || Step::Ok, || Step::Ok)
                },
            );
            if (exit, entered, read_mode) != (ExitCode::FAILURE, false, should_read)
                || !output.bytes.is_empty()
            {
                mismatches.push((case, exit, entered, read_mode, output.bytes.len()));
            }
        }
        assert!(mismatches.is_empty(), "{mismatches:?}");
    }

    #[test]
    fn stdout_file_admission_requires_regular_writable_file_and_keeps_both_records() {
        for file_result in [
            Some(io::ErrorKind::PermissionDenied),
            Some(io::ErrorKind::Unsupported),
            None,
        ] {
            let mut output = TestOutput::default();
            let mut entered = false;
            let exit = run_with_output(
                || {
                    admit_file_output(
                        true,
                        || verified_file_mode(true, true, size_of::<u32>(), || true),
                        || file_result.map_or(Ok(&mut output), |kind| Err(kind.into())),
                    )
                },
                |out| {
                    entered = true;
                    let reason = ready_then_wait(out, || Reason::Lock);
                    Report::finish(reason, || Step::Ok, || Step::Ok, || Step::Ok)
                },
            );
            if file_result.is_none() {
                assert_eq!((exit, entered), (ExitCode::SUCCESS, true));
                assert_eq!(output.bytes, LOCK_RECORDS);
                assert_eq!(output.flush_count, 2);
            } else {
                assert_eq!((exit, entered), (ExitCode::FAILURE, false));
                assert!(output.bytes.is_empty());
            }
        }
    }

    #[test]
    fn stdout_open_failure_never_enters_probe() {
        let mut entered = false;
        let exit = run_with_output(
            || Err::<TestOutput, _>(std::io::ErrorKind::NotConnected.into()),
            |out| {
                entered = true;
                let reason = ready_then_wait(out, || Reason::Lock);
                Report::finish(reason, || Step::Ok, || Step::Ok, || Step::Ok)
            },
        );
        assert_eq!((exit, entered), (ExitCode::FAILURE, false));
    }

    #[test]
    fn stdout_ready_failure_skips_wait_and_keeps_cleanup_report() {
        for (mut output, prefix) in [
            (
                TestOutput {
                    write_fault: Some((0, false)),
                    ..Default::default()
                },
                &b""[..],
            ),
            (
                TestOutput {
                    flush_fault: Some(1),
                    ..Default::default()
                },
                &b"READY\n"[..],
            ),
        ] {
            let calls = RefCell::new(Vec::new());
            let exit = run_with_output(
                || Ok(&mut output),
                |out| {
                    let reason = ready_then_wait(out, || panic!("must not pump"));
                    Report::finish(
                        reason,
                        || {
                            calls.borrow_mut().push("retire");
                            Step::Failed
                        },
                        || {
                            calls.borrow_mut().push("destroy");
                            Step::Ok
                        },
                        || {
                            calls.borrow_mut().push("unregister class");
                            Step::Failed
                        },
                    )
                },
            );
            assert_eq!(exit, ExitCode::FAILURE);
            assert_eq!(*calls.borrow(), ["retire", "destroy", "unregister class"]);
            assert_eq!(
                output.bytes,
                [prefix, b"{\"reason\":\"ready_output_failed\",\"stop_ready_before_cleanup\":false,\"wts_unregister\":\"failed\",\"window_destroy\":\"ok\",\"class_unregister\":\"failed\",\"callback_failed\":false}\n"].concat()
            );
        }
    }

    #[test]
    fn stdout_final_partial_zero_write_and_flush_fail_after_clean_lock() {
        for (mut output, expected_bytes, flush_count) in [
            (
                TestOutput {
                    write_fault: Some((9, false)),
                    ..Default::default()
                },
                &LOCK_RECORDS[..9],
                1,
            ),
            (
                TestOutput {
                    write_fault: Some((6, true)),
                    ..Default::default()
                },
                &LOCK_RECORDS[..6],
                1,
            ),
            (
                TestOutput {
                    flush_fault: Some(2),
                    ..Default::default()
                },
                LOCK_RECORDS,
                2,
            ),
        ] {
            let exit = run_with_output(
                || Ok(&mut output),
                |out| {
                    let reason = ready_then_wait(out, || Reason::Lock);
                    let report = Report::finish(reason, || Step::Ok, || Step::Ok, || Step::Ok);
                    assert!(report.success());
                    report
                },
            );
            assert_eq!(exit, ExitCode::FAILURE);
            assert_eq!(output.bytes, expected_bytes);
            assert_eq!(output.flush_count, flush_count);
        }
    }

    #[test]
    fn stdout_exact_complete_records_require_a_qualifying_report() {
        for (reason, exit, expected_bytes) in [
            (Reason::Lock, ExitCode::SUCCESS, LOCK_RECORDS),
            (Reason::OperatorClose, ExitCode::FAILURE, &b"READY\n{\"reason\":\"operator_close\",\"stop_ready_before_cleanup\":false,\"wts_unregister\":\"ok\",\"window_destroy\":\"ok\",\"class_unregister\":\"ok\",\"callback_failed\":false}\n"[..]),
        ] {
            let mut output = TestOutput::default();
            let actual = run_with_output(|| Ok(&mut output), |out| {
                let reason = ready_then_wait(out, || reason);
                Report::finish(reason, || Step::Ok, || Step::Ok, || Step::Ok)
            });
            assert_eq!(actual, exit);
            assert_eq!(output.bytes, expected_bytes);
            assert_eq!(output.flush_count, 2);
        }
    }

    #[test]
    fn exact_opt_in_only() {
        let check = |args: &[&str]| opted_in(args.iter().map(OsStr::new));
        assert!(check(&["--expect-lock"]));
        for args in [
            &[][..],
            &["--help"],
            &["--EXPECT-LOCK"],
            &["--expect-lock", "--expect-lock"],
            &["--expect-lock", ""],
            &["other", "--expect-lock"],
        ] {
            assert!(!check(args), "{args:?}");
        }
    }

    #[test]
    fn only_a_ready_lock_notification_can_win_and_cleanup_is_ordered() {
        let calls = RefCell::new(Vec::new());
        let mut end = None;
        record_notification(&mut end, false, || Poll::Pending); // Unlock/resume.
        record_notification(&mut end, true, || Poll::Pending); // Not accepted.
        assert_eq!(end, None);
        record_notification(&mut end, true, || {
            calls.borrow_mut().push("observed_ready");
            Poll::Ready(())
        });
        record_notification(&mut end, false, || panic!("must not rearm"));
        let report = Report::finish(
            end.unwrap(),
            || {
                calls.borrow_mut().push("wts_unregister");
                Step::Ok
            },
            || {
                calls.borrow_mut().push("window_destroy");
                Step::Ok
            },
            || {
                calls.borrow_mut().push("class_unregister");
                Step::Ok
            },
        );
        assert!(report.success());
        assert!(report.stop_ready_before_cleanup);
        assert_eq!(
            *calls.borrow(),
            [
                "observed_ready",
                "wts_unregister",
                "window_destroy",
                "class_unregister"
            ]
        );
    }

    #[test]
    fn close_deadline_drop_and_other_stop_cannot_pass() {
        let mut other = None;
        record_notification(&mut other, false, || Poll::Ready(()));
        assert_eq!(other, Some(Reason::OtherStop));
        for reason in [Reason::OperatorClose, Reason::Deadline, other.unwrap()] {
            let mut end = Some(reason);
            record_notification(&mut end, true, || panic!("already terminal"));
            let report = Report::finish(end.unwrap(), || Step::Ok, || Step::Ok, || Step::Ok);
            assert!(!report.success());
            assert_eq!(
                report.stop_ready_before_cleanup,
                reason == Reason::OtherStop
            );
        }
    }

    #[test]
    fn cutoff_and_independent_cleanup_errors_fail_closed() {
        let start = Instant::now();
        let cutoff = start + Duration::from_secs(30);
        assert_eq!(
            checkpoint(Some(Reason::Lock), cutoff - Duration::from_nanos(1), cutoff),
            Some(Reason::Lock)
        );
        assert_eq!(
            checkpoint(Some(Reason::Lock), cutoff, cutoff),
            Some(Reason::Deadline)
        );
        let report = Report::finish(
            Reason::Lock,
            || Step::Failed,
            || Step::Failed,
            || Step::Failed,
        );
        assert!(!report.success());
        assert!(report.stop_ready_before_cleanup);
        assert_eq!(
            (
                report.wts_unregister,
                report.window_destroy,
                report.class_unregister
            ),
            (Step::Failed, Step::Failed, Step::Failed)
        );
    }
}
