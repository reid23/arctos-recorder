//! Maps this Pi's `CLOCK_BOOTTIME` (the clock libcamera stamps frames with)
//! onto the base station's clock (or, without one, the controlling device's
//! or Arctos's; see [`crate::standalone`]), and sets the Pi's system clock
//! from it.

use std::sync::atomic::{AtomicI64, Ordering};

use protocol::Timestamp;

#[derive(Default)]
pub struct Clock {
    /// Base station time minus boot time, in microseconds.
    offset: AtomicI64,
}

impl Clock {
    pub fn boottime_micros() -> i64 {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid out-pointer and CLOCK_BOOTTIME always exists on Linux.
        unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
        ts.tv_sec * 1_000_000 + ts.tv_nsec / 1_000
    }

    /// Follows the system clock, until the base station's or a controlling
    /// device's is known.
    pub fn follow_system_clock(&self) {
        let mut system = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `system` is a valid out-pointer and CLOCK_REALTIME always exists.
        unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut system) };
        self.set_offset(system.tv_sec * 1_000_000 + system.tv_nsec / 1_000 - Self::boottime_micros());
    }

    pub fn set_offset(&self, micros: i64) {
        self.offset.store(micros, Ordering::Relaxed);
    }

    pub fn now(&self) -> Timestamp {
        self.boottime_to_timestamp(Self::boottime_micros())
    }

    pub fn boottime_to_timestamp(&self, micros: i64) -> Timestamp {
        Timestamp(micros + self.offset.load(Ordering::Relaxed))
    }

    /// Sets the system clock to the base station's when they are more than
    /// [`SYSTEM_CLOCK_TOLERANCE_MICROS`] apart, returning by how much it
    /// was off. The Pi has no battery for its clock and no internet, so
    /// without this it boots with the time it last saved, and its logs
    /// carry that. Frames don't use the system clock.
    pub fn set_system_clock(&self) -> std::io::Result<Option<i64>> {
        let mut system = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `system` is a valid out-pointer and CLOCK_REALTIME always exists.
        unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut system) };
        let base = self.now().0;
        let off = base - (system.tv_sec * 1_000_000 + system.tv_nsec / 1_000);
        if off.abs() <= SYSTEM_CLOCK_TOLERANCE_MICROS {
            return Ok(None);
        }
        let time = libc::timespec {
            tv_sec: base.div_euclid(1_000_000),
            tv_nsec: base.rem_euclid(1_000_000) * 1_000,
        };
        // SAFETY: `time` is a valid timespec.
        if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &time) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Some(off))
    }
}

/// How far the system clock may be from the base station's before
/// [`Clock::set_system_clock`] sets it.
const SYSTEM_CLOCK_TOLERANCE_MICROS: i64 = 1_000_000;
