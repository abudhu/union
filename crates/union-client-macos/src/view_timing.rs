//! Window-lifetime enqueue and first local observation timings, not photon or host latency.
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default)]
pub struct Intervals {
    pub samples: u64,
    pub total: Duration,
    pub max: Duration,
}

impl Intervals {
    pub(crate) fn record(&mut self, elapsed: Duration) {
        self.samples += 1;
        self.total += elapsed;
        self.max = self.max.max(elapsed);
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ModeTiming {
    pub enqueued: u64,
    pub receive_to_enqueue: Intervals,
    pub receive_to_observation: Intervals,
    pub decode_to_enqueue: Intervals,
    pub receive_to_enqueue_over_33ms: u64,
    pub receipt_delays: union_core::cadence::DelayBands,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ViewerTiming {
    pub enqueue_cadence: union_core::cadence::Cadence,
    pub inter_enqueue: Intervals,
    pub inter_enqueue_over_250ms: u64,
    pub drawable_misses: u64,
    pub receive_to_submit: Intervals,
    pub submit_to_decode: Intervals,
    pub final_quic_rtt: Option<Duration>,
    pub decode_to_enqueue: Intervals,
    /// Indexed by the renderer's accepted mode: Fit, Pixel Perfect, Sharper Fit.
    pub by_display_mode: [ModeTiming; 3],
    /// Unfinished interval at the end of the live drive, excluding cleanup.
    pub since_last_enqueue: Option<Duration>,
}

impl ViewerTiming {
    pub(crate) fn record(
        &mut self,
        gap: Option<Duration>,
        submit_to_decode: Duration,
        decode_to_enqueue: Option<Duration>,
        display_mode: u8,
        receive_to_enqueue: Option<Duration>,
    ) {
        self.submit_to_decode.record(submit_to_decode);
        if let Some(gap) = gap {
            self.inter_enqueue.record(gap);
            self.inter_enqueue_over_250ms += u64::from(gap > Duration::from_millis(250));
        }
        if let Some(elapsed) = decode_to_enqueue {
            self.decode_to_enqueue.record(elapsed);
        }
        let Some(mode) = self.by_display_mode.get_mut(usize::from(display_mode)) else {
            return;
        };
        mode.enqueued += 1;
        if let Some(elapsed) = receive_to_enqueue {
            mode.receive_to_enqueue.record(elapsed);
            mode.receipt_delays.record(elapsed);
            mode.receive_to_enqueue_over_33ms += u64::from(elapsed > Duration::from_millis(33));
        }
        if let Some(elapsed) = decode_to_enqueue {
            mode.decode_to_enqueue.record(elapsed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gaps_exclude_first_enqueue_and_count_strictly_over_250ms() {
        let mut timing = ViewerTiming::default();
        let limit = Duration::from_millis(250);
        let idle = Duration::from_secs(180);
        let decode = Duration::from_millis(3);
        timing.record(None, decode, Some(Duration::ZERO), 0, None);
        timing.record(
            Some(limit),
            decode,
            Some(Duration::from_micros(123)),
            0,
            None,
        );
        timing.record(Some(limit + Duration::from_nanos(1)), decode, None, 0, None);
        timing.record(
            Some(idle),
            decode,
            Some(Duration::from_micros(234)),
            0,
            None,
        );
        assert_eq!(timing.submit_to_decode.total, Duration::from_millis(12));
        assert_eq!(timing.inter_enqueue.samples, 3);
        assert_eq!(timing.inter_enqueue.max, idle);
        assert_eq!(timing.inter_enqueue_over_250ms, 2);
        assert_eq!(timing.decode_to_enqueue.samples, 3);
        assert_eq!(timing.decode_to_enqueue.total.as_micros(), 357);
        assert_eq!(timing.decode_to_enqueue.max.as_micros(), 234);
    }

    #[test]
    fn mode_switches_keep_independent_totals_and_only_count_measured_delays() {
        let mut timing = ViewerTiming::default();
        let ms = Duration::from_millis;
        let slow = ms(33) + Duration::from_nanos(1);
        timing.record(None, ms(2), Some(ms(1)), 0, Some(ms(33)));
        timing.record(None, ms(2), Some(ms(6)), 2, Some(slow));
        timing.record(None, ms(2), None, 1, Some(ms(12)));
        timing.record(None, ms(2), Some(ms(2)), 2, Some(ms(9)));
        timing.record(None, ms(2), Some(ms(3)), 0, None);

        let [fit, pixel, sharp] = timing.by_display_mode;
        assert_eq!(fit.enqueued, 2);
        assert_eq!(fit.receive_to_enqueue.samples, 1);
        assert_eq!(fit.receive_to_enqueue_over_33ms, 0);
        assert_eq!(pixel.enqueued, 1);
        assert_eq!(pixel.decode_to_enqueue.samples, 0);
        assert_eq!(sharp.enqueued, 2);
        assert_eq!(sharp.receive_to_enqueue.total, slow + ms(9));
        assert_eq!(sharp.receive_to_enqueue.max, slow);
        assert_eq!(sharp.receive_to_enqueue_over_33ms, 1);
        assert_eq!(sharp.decode_to_enqueue.total, ms(8));
        assert_eq!(sharp.decode_to_enqueue.max, ms(6));
        assert_eq!(sharp.receipt_delays.p95_upper_ms(), Some(40));
        assert_eq!(fit.receipt_delays.p95_upper_ms(), Some(33));
        assert_eq!(pixel.receipt_delays.p95_upper_ms(), Some(12));
        assert_eq!(timing.decode_to_enqueue.samples, 4);
    }
}
