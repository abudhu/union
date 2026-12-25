include!("desktop_wire.rs");
use std::{
    io::{self, Write},
    sync::LazyLock,
};

pub static OWNER: LazyLock<Option<&'static str>> = LazyLock::new(|| {
    let arg = std::env::args_os().nth(1)?;
    [FLAG, WHILE_OPEN].into_iter().find(|&flag| arg == flag)
});
pub static MANAGED: LazyLock<bool> = LazyLock::new(|| OWNER.is_some());

// Bounds on cumulative sleep time, in 100 ns units. Comparing the initial
// upper bound to a later lower bound prevents read skew from inventing sleep.
#[cfg(all(windows, target_arch = "aarch64"))]
pub(crate) fn sleep_epoch(initial: bool) -> u64 {
    use windows::Win32::System::WindowsProgramming::{
        QueryInterruptTimePrecise, QueryUnbiasedInterruptTimePrecise,
    };
    // SAFETY: both generated wrappers own their out parameter; no handles.
    unsafe {
        if initial {
            let awake = QueryUnbiasedInterruptTimePrecise();
            QueryInterruptTimePrecise().saturating_sub(awake)
        } else {
            QueryInterruptTimePrecise().saturating_sub(QueryUnbiasedInterruptTimePrecise())
        }
    }
}

pub fn notify(tag: u8) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(&[tag])?;
    out.flush()
}
