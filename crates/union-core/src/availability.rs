//! Foreground-only host availability. The caller owns approval, process exit,
//! teardown evidence, desktop eligibility and its monotonic clock.
use std::time::Duration;

pub const BOUNDED_SESSIONS: u8 = 8;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(8);

/// Windows biased minus unbiased interrupt-time counters, in 100 ns units.
/// Ignore read skew; independent QUIC/picture cutoffs handle short gaps.
#[must_use]
pub fn resumed(before: u64, now: u64) -> bool {
    now.saturating_sub(before) >= 2_500_000
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Availability {
    #[default]
    Bounded,
    WhileOpen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boundary {
    CleanDisconnect,
    IdleTimeout,
    /// A specific transient condition after the previous worker and its
    /// resources have verified teardown. Never a generic error or timeout.
    Transient,
    Unsafe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sharing {
    remaining: Option<u8>,
    retry_delay: Duration,
    not_before: Duration,
}

impl Sharing {
    pub fn new(mode: Availability) -> Self {
        Self {
            remaining: (mode == Availability::Bounded).then_some(BOUNDED_SESSIONS),
            retry_delay: Duration::from_secs(1),
            not_before: Duration::ZERO,
        }
    }

    pub fn remaining(self) -> Option<u8> {
        self.remaining
    }

    pub fn after(mut self, boundary: Boundary, now: Duration) -> Option<Self> {
        let delay = match (boundary, self.remaining) {
            (Boundary::CleanDisconnect, Some(1)) => return None,
            (Boundary::CleanDisconnect, remaining) => {
                self.remaining = remaining.map(|n| n - 1);
                self.retry_delay = Duration::from_secs(1);
                Duration::from_millis(250)
            }
            (Boundary::IdleTimeout, None) => Duration::from_millis(250),
            (Boundary::Transient, None) => {
                let delay = self.retry_delay;
                self.retry_delay = (delay * 2).min(MAX_RETRY_DELAY);
                delay
            }
            _ => return None,
        };
        self.not_before = now.checked_add(delay)?;
        Some(self)
    }

    /// A Stop or owner loss vetoes even a retry exactly at its deadline.
    pub fn may_start(self, now: Duration, stopped: bool) -> bool {
        !stopped && now >= self.not_before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspend_counter_rejects_read_skew_and_fences_at_threshold() {
        let before = 1_000_000;
        assert!(!resumed(before, before - 1));
        assert!(!resumed(before, before + 2_499_999));
        assert!(resumed(before, before + 2_500_000));
        assert!(resumed(before, before + 3600 * 10_000_000));
    }

    #[test]
    fn bounded_ends_after_eight_sessions_or_a_single_idle_timeout() {
        let now = Duration::from_secs(120);
        let mut approved = Sharing::new(Availability::Bounded);
        for remaining in (2..=8).rev() {
            assert_eq!(approved.remaining(), Some(remaining));
            assert!(approved.after(Boundary::IdleTimeout, now).is_none());
            assert!(approved.after(Boundary::Transient, now).is_none());
            approved = approved.after(Boundary::CleanDisconnect, now).unwrap();
        }
        assert_eq!(approved.remaining(), Some(1));
        assert!(approved.after(Boundary::CleanDisconnect, now).is_none());
        assert!(Sharing::new(Availability::Bounded).may_start(now, false));
    }

    #[test]
    fn foreground_approval_survives_a_workday_of_idle_windows_and_clean_reconnects() {
        let mut approved = Sharing::new(Availability::WhileOpen);
        for index in 1..=240 {
            let now = Duration::from_secs(index * 120);
            let boundary = if index % 3 == 0 {
                Boundary::CleanDisconnect
            } else {
                Boundary::IdleTimeout
            };
            approved = approved.after(boundary, now).unwrap();
            assert_eq!(approved.remaining(), None);
            assert!(!approved.may_start(now + Duration::from_millis(249), false));
            assert!(approved.may_start(now + Duration::from_millis(250), false));
            assert!(!approved.may_start(now + Duration::from_millis(250), true));
        }
        assert!(approved.after(Boundary::Unsafe, Duration::ZERO).is_none());
    }

    #[test]
    fn transient_retries_back_off_until_clean_disconnect_or_stop() {
        let mut approved = Sharing::new(Availability::WhileOpen);
        let mut now = Duration::from_secs(60 * 60 * 9);
        for delay in [1, 2, 4, 8, 8, 8, 8] {
            approved = approved.after(Boundary::Transient, now).unwrap();
            now += Duration::from_secs(delay);
            assert!(!approved.may_start(now - Duration::from_nanos(1), false));
            assert!(!approved.may_start(now, true));
            assert!(approved.may_start(now, false));
            let idle = approved.after(Boundary::IdleTimeout, now).unwrap();
            assert_eq!(idle.retry_delay, approved.retry_delay);
        }
        assert!(approved.after(Boundary::Unsafe, now).is_none());
        let fresh = approved.after(Boundary::CleanDisconnect, now).unwrap();
        let retry = fresh.after(Boundary::Transient, now).unwrap();
        assert!(retry.may_start(now + Duration::from_secs(1), false));
    }
}
