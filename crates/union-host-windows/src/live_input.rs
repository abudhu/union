//! All live pictures remain disposable until prepared. Neither the writer
//! nor Flow may reserve a sample while waiting for credit or converting.
use super::Admission;
use crate::report::PreInputExpiry;
use std::time::{Duration, Instant};

pub(crate) enum Credit {
    /// A validated event was consumed. Drain queued events even with credit.
    Event,
    Waiting,
    Ready,
}

pub(crate) enum Preparation<T> {
    ExpiredAtCredit,
    ExpiredAtSample,
    Ready(T),
}

impl<T> Preparation<T> {
    pub(crate) fn into_input(self, expiry: &mut Option<PreInputExpiry>) -> Option<T> {
        match self {
            Self::Ready(input) => return Some(input),
            Self::ExpiredAtCredit => {
                expiry.get_or_insert_default().waiting_for_credit += 1;
            }
            Self::ExpiredAtSample => {
                expiry.get_or_insert_default().preparing_sample += 1;
            }
        }
        None
    }
}

pub(crate) struct InputWindow<'a, N> {
    pub(crate) live: &'a Admission,
    /// Source preparation cutoff (earlier for a replacement IDR), capped
    /// by the end of capture. This does not change the writer's deadline.
    pub(crate) frame_end: Instant,
    /// Timing out before completing a required bootstrap is terminal.
    pub(crate) recovery_end: Option<Instant>,
    pub(crate) now: N,
}

impl<N: Fn() -> Instant> InputWindow<'_, N> {
    fn remaining(&self) -> Result<Duration, String> {
        if !self.live.production_open() {
            return Err("authenticated control authority ended before live input".into());
        }
        let now = (self.now)();
        if self.recovery_end.is_some_and(|end| now >= end) {
            return Err("live video recovery deadline before successor input".into());
        }
        Ok(self
            .recovery_end
            .map_or(self.frame_end, |end| end.min(self.frame_end))
            .saturating_duration_since(now))
    }

    /// Retry only DXGI_ERROR_WAS_STILL_DRAWING on the owned staging texture.
    /// The GPU copy is already complete and the WGC lease closed.
    pub(crate) fn map<T>(
        &self,
        mut try_map: impl FnMut() -> Result<Option<T>, String>,
        mut sleep: impl FnMut(Duration),
    ) -> Result<Option<T>, String> {
        loop {
            {
                let _permit = self
                    .live
                    .admit()
                    .ok_or("authority ended before staging map")?;
                if self.remaining()?.is_zero() {
                    return Ok(None);
                }
                if let Some(rows) = try_map()? {
                    return Ok(Some(rows));
                }
            }
            let left = self.remaining()?;
            if left.is_zero() {
                return Ok(None);
            }
            sleep(left.min(Duration::from_millis(1)));
        }
    }

    pub(crate) fn prepare<C, T>(
        &self,
        context: &mut C,
        mut poll: impl FnMut(&mut C) -> Result<Credit, String>,
        make_sample: impl FnOnce(&mut C) -> Result<T, String>,
        mut sleep: impl FnMut(Duration),
    ) -> Result<Preparation<T>, String> {
        let admit = || {
            self.live
                .admit()
                .ok_or("authenticated control authority ended before live input")
        };
        loop {
            let credit = {
                let _permit = admit()?;
                if self.remaining()?.is_zero() {
                    return Ok(Preparation::ExpiredAtCredit);
                }
                // A dequeued event belongs to the transform, not this picture.
                // Validate and bank it before deciding whether to drop pixels.
                poll(context)?
            };
            match credit {
                Credit::Event => continue,
                Credit::Waiting => {
                    let left = self.remaining()?;
                    if left.is_zero() {
                        return Ok(Preparation::ExpiredAtCredit);
                    }
                    sleep(left.min(Duration::from_millis(1)));
                }
                Credit::Ready => break,
            }
        }
        let sample = {
            let _permit = admit()?;
            if self.remaining()?.is_zero() {
                return Ok(Preparation::ExpiredAtCredit);
            }
            make_sample(context)?
        };
        if self.remaining()?.is_zero() {
            return Ok(Preparation::ExpiredAtSample);
        }
        Ok(Preparation::Ready(sample))
    }
}

#[cfg(test)]
#[path = "live_input_tests.rs"]
mod tests;
