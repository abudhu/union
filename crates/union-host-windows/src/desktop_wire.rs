// Pipe framing is not authorization. Both processes run as the same ordinary user.
pub const FLAG: &str = "--union-desktop-owner-v1";
pub const START: &[u8] = b"UNION-DESKTOP/1\n";
// Distinct from JSON and the worker-only watchdog pulse (0x1e).
pub const READY: u8 = 0x11;
pub const CONNECTED: u8 = 0x12;
