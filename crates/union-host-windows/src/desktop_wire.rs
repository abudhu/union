// Pipe framing is not authorization. Both processes run as the same ordinary user.
pub const FLAG: &str = "--union-desktop-owner-v1";
pub const WHILE_OPEN: &str = "--union-desktop-while-open-v1";
pub const START: &[u8] = b"UNION-DESKTOP/1\n";
// Distinct from JSON and the worker-only watchdog pulse (0x1e).
pub const READY: u8 = 0x11;
pub const CONNECTED: u8 = 0x12;

/// A clock which enforces the watchdog while awake and leaves time for the
/// existing worker to release on resume instead of killing it on wake.
#[cfg(all(windows, target_arch = "aarch64"))]
pub(crate) fn awake_instant() -> std::time::Instant {
    use windows::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTimePrecise;
    fn awake_ticks() -> u64 {
        // SAFETY: the generated wrapper owns the output; no borrowed state.
        unsafe { QueryUnbiasedInterruptTimePrecise() }
    }
    static EPOCH: std::sync::LazyLock<(std::time::Instant, u64)> =
        std::sync::LazyLock::new(|| (std::time::Instant::now(), awake_ticks()));
    let (instant, ticks) = *EPOCH;
    instant
        + std::time::Duration::from_nanos(awake_ticks().saturating_sub(ticks).saturating_mul(100))
}
