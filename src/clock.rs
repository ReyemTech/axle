use std::sync::Mutex;

use time::{Duration, OffsetDateTime, UtcOffset};

pub trait Clock: Send + Sync {
    fn now(&self) -> OffsetDateTime;

    /// The server's local UTC offset at `at` (what quiet hours are read in). The system
    /// clock asks the C library, so `TZ` and the host's zone database apply, daylight saving
    /// included.
    fn local_offset(&self, at: OffsetDateTime) -> UtcOffset {
        system_local_offset(at)
    }

    /// `now` in the server's local time.
    fn local_now(&self) -> OffsetDateTime {
        let now = self.now();
        now.to_offset(self.local_offset(now))
    }
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
}

/// The local offset at `at` from `localtime_r`; UTC when the C library cannot say.
/// (`time`'s own lookup refuses in a multi-threaded process.)
pub fn system_local_offset(at: OffsetDateTime) -> UtcOffset {
    let secs: libc::time_t = at.unix_timestamp();
    // SAFETY: `localtime_r` writes only into `tm`, which outlives the call; a null return
    // (an unrepresentable time) is handled. An all-zero `tm` is a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let out = unsafe { libc::localtime_r(&secs, &mut tm) };
    if out.is_null() {
        return UtcOffset::UTC;
    }
    i32::try_from(tm.tm_gmtoff)
        .ok()
        .and_then(|s| UtcOffset::from_whole_seconds(s).ok())
        .unwrap_or(UtcOffset::UTC)
}

pub struct TestClock(Mutex<OffsetDateTime>, Mutex<UtcOffset>);

impl TestClock {
    /// A clock at `t` whose local time is UTC.
    pub fn new(t: OffsetDateTime) -> Self {
        Self(Mutex::new(t), Mutex::new(UtcOffset::UTC))
    }

    pub fn advance(&self, d: Duration) {
        *self.0.lock().unwrap() += d;
    }

    /// Sets the server's local offset.
    pub fn set_local_offset(&self, offset: UtcOffset) {
        *self.1.lock().unwrap() = offset;
    }
}

impl Clock for TestClock {
    fn now(&self) -> OffsetDateTime {
        *self.0.lock().unwrap()
    }

    fn local_offset(&self, _at: OffsetDateTime) -> UtcOffset {
        *self.1.lock().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::{Duration, UtcOffset, macros::datetime};

    #[test]
    fn test_clock_advances() {
        let c = TestClock::new(datetime!(2026-01-01 0:00 UTC));
        c.advance(Duration::minutes(5));
        assert_eq!(c.now(), datetime!(2026-01-01 0:05 UTC));
        assert_eq!(c.local_now().offset(), UtcOffset::UTC);
        c.set_local_offset(UtcOffset::from_hms(2, 0, 0).unwrap());
        assert_eq!(c.local_now().hour(), 2);
    }

    #[test]
    fn the_system_offset_is_a_whole_offset() {
        // Whatever the host's zone, the lookup answers without failing.
        let off = system_local_offset(datetime!(2026-07-01 12:00 UTC));
        assert!(off.whole_hours().abs() <= 14);
    }
}
