//! One process-lifetime interrupt latch per control-mode process. The console
//! sends Ctrl+C/Break to both the supervisor and its attached worker. Only the
//! worker owns input. Never call the runtime or clean up on the callback thread.
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(windows)]
static STOP: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
pub(crate) fn requested() -> bool {
    STOP.load(Ordering::Acquire)
}

// An installed window has no console. Stop on EOF, pipe failure or any
// unexpected byte. The thread owns no native resources and dies with this
// one-shot worker if the session ends before the launcher closes its pipe.
#[cfg(windows)]
pub(crate) fn watch_owner() -> std::io::Result<()> {
    use std::io::Read;
    std::thread::Builder::new().spawn(|| {
        let _ = std::io::stdin().read(&mut [0]);
        STOP.store(true, Ordering::Release);
    })?;
    Ok(())
}

#[cfg(windows)]
pub(crate) fn install() -> windows::core::Result<()> {
    use windows::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, SetConsoleCtrlHandler,
    };
    unsafe extern "system" fn interrupt(event: u32) -> windows::core::BOOL {
        match event {
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT => {
                STOP.store(true, Ordering::Release);
                if event == CTRL_CLOSE_EVENT {
                    // Windows terminates the process on return from CLOSE.
                    // Allow the owner a bounded opportunity to release input.
                    // SAFETY: Sleep only blocks this OS-created handler thread.
                    unsafe { windows::Win32::System::Threading::Sleep(3000) };
                }
                windows::core::BOOL(1)
            }
            _ => windows::core::BOOL(0),
        }
    }
    // SAFETY: a static function using only static state, installed once for
    // the one-shot CLI. No borrowed pointer, allocation, lock or unwinding.
    unsafe { SetConsoleCtrlHandler(Some(interrupt), true) }
}

#[cfg(windows)]
pub(crate) async fn cancelled() {
    wait(&STOP).await;
}

async fn wait(stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[cfg(test)]
#[tokio::test]
async fn interrupt_cancels_a_silent_control_owner_and_stays_latched() {
    let stop = AtomicBool::new(false);
    let mut waiting = std::pin::pin!(wait(&stop));
    tokio::select! {
        biased;
        () = &mut waiting => panic!("stopped before interrupt"),
        () = std::future::ready(()) => stop.store(true, Ordering::Release),
    }
    tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
        .await
        .unwrap();
    tokio::select! {
        biased;
        () = wait(&stop) => (),
        () = std::future::ready(()) => panic!("missed early interrupt"),
    }
}
