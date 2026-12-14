//! SDL hands recorded audio over a device quantum at a time, and a quantum can
//! hold several of the slices a guest takes. Passed on as it arrives, the guest
//! gets them in bursts, and one that times its audio by the callbacks, as voice
//! chat does, sends bursts. So slices go out one per slice length instead.

use std::time::{Duration, Instant};

/// Runs `deliver` once a `period` until it returns `false`. `false` if the
/// thread could not be started.
pub(crate) fn every(period: Duration, mut deliver: impl FnMut() -> bool + Send + 'static) -> bool {
    std::thread::Builder::new()
        .name("audio-capture".into())
        .spawn(move || {
            let _darwin = darwin::tls::DarwinThread::enter();
            let mut next = Instant::now();
            loop {
                next += period;
                if let Some(wait) = next.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
                if !deliver() {
                    return;
                }
            }
        })
        .is_ok()
}

/// Whether another slice of `slice` bytes goes out this period, with
/// `available` bytes recorded and `sent` slices already sent in it. Past the
/// first, only while more than a quantum (`burst`) waits: a device clock that
/// runs ahead of this one must not build up delay.
pub(crate) fn another(available: usize, slice: usize, burst: usize, sent: usize) -> bool {
    available >= slice && (sent == 0 || available >= slice + burst)
}

/// The length of `frames` at `rate` frames a second.
pub(crate) fn period(frames: usize, rate: f64) -> Duration {
    Duration::from_secs_f64(frames as f64 / rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_one_slice_a_period_and_drains_only_past_a_quantum() {
        assert!(another(960, 480, 1920, 0));
        assert!(!another(960, 480, 1920, 1));
        assert!(another(2400, 480, 1920, 1));
        assert!(!another(479, 480, 1920, 0));
    }
}
