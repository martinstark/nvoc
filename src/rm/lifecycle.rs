//! Negative lifecycle checks; passing these checks never grants write evidence.

use super::RmError;
use std::{io, time::Duration};

#[derive(Debug, Clone, Copy)]
pub(super) struct ClockSample {
    pub before: Duration,
    pub boot: Duration,
    pub after: Duration,
}

impl ClockSample {
    pub(super) fn read() -> Result<Self, RmError> {
        Ok(Self {
            before: read_clock(libc::CLOCK_MONOTONIC)?,
            boot: read_clock(libc::CLOCK_BOOTTIME)?,
            after: read_clock(libc::CLOCK_MONOTONIC)?,
        })
    }

    fn interval(self) -> Result<(i128, i128), RmError> {
        if self.before > self.after {
            return Err(invalidated("monotonic clock moved backwards"));
        }
        let boot = self.boot.as_nanos() as i128;
        Ok((
            boot - self.after.as_nanos() as i128,
            boot - self.before.as_nanos() as i128,
        ))
    }
}

fn read_clock(clock: libc::clockid_t) -> Result<Duration, RmError> {
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: value is an initialized, writable timespec; clock is a Linux clock ID.
    if unsafe { libc::clock_gettime(clock, &mut value) } != 0 {
        return Err(RmError::Environment {
            query: "lifecycle clock",
            source: io::Error::last_os_error(),
        });
    }
    duration(value)
}

fn duration(value: libc::timespec) -> Result<Duration, RmError> {
    if value.tv_sec < 0 || !(0..1_000_000_000).contains(&value.tv_nsec) {
        return Err(invalidated("invalid lifecycle clock sample"));
    }
    Ok(Duration::new(value.tv_sec as u64, value.tv_nsec as u32))
}

pub(super) struct ClockGuard {
    last: ClockSample,
    interval: (i128, i128),
}

impl ClockGuard {
    pub(super) fn new(sample: ClockSample) -> Result<Self, RmError> {
        Ok(Self {
            last: sample,
            interval: sample.interval()?,
        })
    }

    pub(super) fn observe(&mut self, sample: ClockSample) -> Result<(), RmError> {
        if sample.before < self.last.after || sample.boot < self.last.boot {
            return Err(invalidated("lifecycle clock moved backwards"));
        }
        let (low, high) = sample.interval()?;
        let interval = (self.interval.0.max(low), self.interval.1.min(high));
        if interval.0 > interval.1 {
            return Err(invalidated("suspend-sensitive clock offset changed"));
        }
        self.last = sample;
        self.interval = interval;
        Ok(())
    }
}

pub(super) fn invalidated(reason: &'static str) -> RmError {
    RmError::SessionInvalidated { reason }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(before: u64, boot: u64, after: u64) -> ClockSample {
        ClockSample {
            before: Duration::from_nanos(before),
            boot: Duration::from_nanos(boot),
            after: Duration::from_nanos(after),
        }
    }

    #[test]
    fn jitter_and_zero_suspend_offset_are_allowed() {
        let mut guard = ClockGuard::new(sample(100, 105, 110)).unwrap();
        guard.observe(sample(200, 201, 202)).unwrap();
        guard.observe(sample(300, 305, 310)).unwrap();
    }

    #[test]
    fn offset_change_and_clock_regression_are_rejected() {
        for changed in [
            sample(200, 250, 210),
            sample(200, 190, 210),
            sample(109, 115, 120),
            sample(200, 104, 210),
            sample(210, 215, 200),
        ] {
            let mut guard = ClockGuard::new(sample(100, 105, 110)).unwrap();
            assert!(matches!(
                guard.observe(changed),
                Err(RmError::SessionInvalidated { .. })
            ));
        }
    }

    #[test]
    fn accumulated_intersection_detects_small_changes() {
        let mut guard = ClockGuard::new(sample(100, 105, 110)).unwrap();
        guard.observe(sample(200, 209, 210)).unwrap();
        assert!(guard.observe(sample(300, 316, 310)).is_err());
    }

    #[test]
    fn narrow_suspend_can_be_hidden_by_sampling_uncertainty() {
        let mut guard = ClockGuard::new(sample(100, 105, 110)).unwrap();
        guard.observe(sample(200, 211, 210)).unwrap();
    }

    #[test]
    fn timespec_is_checked_before_conversion() {
        for (tv_sec, tv_nsec) in [(-1, 0), (0, -1), (0, 1_000_000_000)] {
            assert!(duration(libc::timespec { tv_sec, tv_nsec }).is_err());
        }
        assert_eq!(
            duration(libc::timespec {
                tv_sec: 1,
                tv_nsec: 2
            })
            .unwrap(),
            Duration::new(1, 2)
        );
        assert!(ClockGuard::new(sample(2, 3, 1)).is_err());
    }
}
