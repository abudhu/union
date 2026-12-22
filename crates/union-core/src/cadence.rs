//! Local frame throughput, independent of configured rate and media timestamps.
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const LIMITS_MS: [u64; 20] = [
    1, 2, 3, 4, 5, 6, 8, 10, 12, 16, 20, 25, 33, 40, 50, 66, 75, 100, 150, 250,
];

/// Fixed storage per local stage. No per-frame log, sorting or cross-clock math.
#[derive(Clone, Copy, Debug, Default)]
pub struct DelayBands {
    counts: [u64; LIMITS_MS.len()],
    samples: u64,
    overflow_max: Duration,
}

impl DelayBands {
    pub fn record(&mut self, elapsed: Duration) {
        self.samples += 1;
        let i = LIMITS_MS.partition_point(|&ms| Duration::from_millis(ms) < elapsed);
        if let Some(count) = self.counts.get_mut(i) {
            *count += 1;
        } else {
            self.overflow_max = self.overflow_max.max(elapsed);
        }
    }

    /// Inclusive upper bound of the nearest-rank p95, not an interpolated
    /// percentile. Fall back to the observed ceiling for the open-ended bin.
    pub fn p95_upper_ms(&self) -> Option<u64> {
        if self.samples == 0 {
            return None;
        }
        let mut rank = self.samples - self.samples / 20;
        for (limit, &count) in LIMITS_MS.into_iter().zip(&self.counts) {
            if rank <= count {
                return Some(limit);
            }
            rank -= count;
        }
        self.overflow_max
            .as_nanos()
            .div_ceil(1_000_000)
            .try_into()
            .ok()
    }
}

/// Fixed, non-overlapping seconds starting at the first successful event.
/// Only a later event can close a bucket; report or teardown time never
/// promotes the unfinished tail. Empty seconds count and interrupt a run.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Cadence {
    pub completed_seconds: u64,
    pub peak_frames_in_one_second: u64,
    pub longest_run_ge_55_fps_seconds: u64,
    #[serde(skip)]
    first: Option<Instant>,
    #[serde(skip)]
    frames: u64,
    #[serde(skip)]
    run: u64,
}

impl Cadence {
    /// Record one success in local monotonic order. A boundary event belongs
    /// to the next second, even when it closes a long idle interval.
    pub fn record(&mut self, at: Instant) {
        let first = *self.first.get_or_insert(at);
        let second = at.duration_since(first).as_secs();
        if second > self.completed_seconds {
            self.peak_frames_in_one_second = self.peak_frames_in_one_second.max(self.frames);
            let qualifies = self.frames >= 55;
            if qualifies {
                self.run += 1;
                self.longest_run_ge_55_fps_seconds =
                    self.longest_run_ge_55_fps_seconds.max(self.run);
            }
            // Credit the prior bucket before skipping any intervening zeros.
            if !qualifies || second - self.completed_seconds > 1 {
                self.run = 0;
            }
            self.completed_seconds = second;
            self.frames = 0;
        }
        self.frames += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn tail_bound_includes_exact_edges_and_never_rounds_down_an_overflow() {
        let mut delays = DelayBands::default();
        assert_eq!(delays.p95_upper_ms(), None);
        for _ in 0..19 {
            delays.record(Duration::from_millis(8));
        }
        delays.record(Duration::from_millis(250) + Duration::from_nanos(1));
        assert_eq!(delays.p95_upper_ms(), Some(8));
        delays.record(Duration::from_millis(8) + Duration::from_nanos(1));
        assert_eq!(delays.p95_upper_ms(), Some(10));
        delays.record(Duration::from_millis(260) + Duration::from_nanos(1));
        assert_eq!(delays.p95_upper_ms(), Some(261));
    }

    #[test]
    fn near_sixty_and_thirty_have_distinct_completed_rates() {
        let start = Instant::now();
        for (period_us, frames, run) in [(16_667, 60, 3), (33_334, 30, 0)] {
            let mut cadence = Cadence::default();
            for i in 0..=3 * frames {
                cadence.record(start + Duration::from_micros(i * period_us));
            }
            assert_eq!(cadence.completed_seconds, 3);
            assert_eq!(cadence.peak_frames_in_one_second, frames);
            assert_eq!(cadence.longest_run_ge_55_fps_seconds, run);
        }
    }

    #[test]
    fn skipped_seconds_and_subthreshold_buckets_break_runs_without_reanchoring() {
        let start = Instant::now();
        let mut cadence = Cadence::default();
        for (ms, frames) in [
            (0, 55),
            (1000, 55),
            (180_200, 56),
            (181_000, 54),
            (182_000, 55),
            (183_000, 55),
        ] {
            for i in 0..frames {
                cadence.record(start + Duration::from_millis(ms + i * 14));
            }
        }
        cadence.record(start + Duration::from_secs(184));
        assert_eq!(cadence.completed_seconds, 184);
        assert_eq!(cadence.peak_frames_in_one_second, 56);
        assert_eq!(cadence.longest_run_ge_55_fps_seconds, 2);
    }

    #[test]
    fn partial_burst_cannot_set_peak_or_extend_a_run() {
        let start = Instant::now();
        let mut cadence = Cadence::default();
        for i in 0..55 {
            cadence.record(start + Duration::from_millis(i * 18));
        }
        assert_eq!(cadence.completed_seconds, 0);
        assert_eq!(cadence.peak_frames_in_one_second, 0);
        assert_eq!(cadence.longest_run_ge_55_fps_seconds, 0);
        for i in 0..70 {
            cadence.record(start + Duration::from_millis(1000 + i * 14));
        }
        assert_eq!(cadence.completed_seconds, 1);
        assert_eq!(cadence.peak_frames_in_one_second, 55);
        assert_eq!(cadence.longest_run_ge_55_fps_seconds, 1);
    }
}
