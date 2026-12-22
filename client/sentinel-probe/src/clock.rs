//! One monotonic clock shared by every process of a test run.
//!
//! `std::time::Instant` cannot be compared across processes. These readings can, which
//! is how a scenario knows how long the probe took to notice what `fake-call` did.

/// Milliseconds on the machine-wide monotonic clock. On Windows this is the
/// performance counter, the same clock WASAPI stamps its buffers with.
#[cfg(windows)]
pub fn mono_ms() -> f64 {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let (mut count, mut freq) = (0i64, 0i64);
    unsafe {
        let _ = QueryPerformanceCounter(&mut count);
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    count as f64 * 1000.0 / freq.max(1) as f64
}

#[cfg(not(windows))]
pub fn mono_ms() -> f64 {
    // Uptime has 10 ms resolution, which is enough for the off-Windows smoke test.
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0)
        * 1000.0
}

/// Sleep until the shared clock reads `at_ms`.
pub fn sleep_until(at_ms: f64) {
    let left = at_ms - mono_ms();
    if left > 0.0 {
        std::thread::sleep(std::time::Duration::from_micros((left * 1000.0) as u64));
    }
}
