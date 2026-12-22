//! The two clocks everything runs on.
//!
//! Intervals are measured on the monotonic one; anything written down, a spool row's age
//! or a call's start, uses Unix time. Mixing them up is how a spool row stamped with
//! milliseconds since logon came to be compared against the process that wrote it.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// One reading of both clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Now {
    /// Milliseconds since the process started.
    pub mono_ms: u64,
    pub unix_ms: u64,
}

/// Shared by every thread, so their monotonic readings are comparable.
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    started: Instant,
}

impl Clock {
    pub fn start() -> Self {
        Clock { started: Instant::now() }
    }

    pub fn now(&self) -> Now {
        Now {
            mono_ms: self.started.elapsed().as_millis() as u64,
            unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
        }
    }
}

/// RFC3339 UTC with millisecond precision, from Unix milliseconds.
pub fn rfc3339(unix_ms: u64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(unix_ms) * 1_000_000)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    crate::heartbeat::rfc3339_millis(t)
}
