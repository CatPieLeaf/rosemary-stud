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

/// How much SDL records at once, in bytes: the largest quantum lately. One that
/// a stall made larger is forgotten once as much again has come in smaller
/// ones, or the delay it allows would last until the device is reopened.
#[derive(Default)]
pub(crate) struct Burst {
    size: usize,
    /// What has come since a quantum of `size`, and the largest one in it.
    since: usize,
    next: usize,
}

impl Burst {
    pub(crate) fn note(&mut self, recorded: usize) {
        self.since += recorded;
        self.next = self.next.max(recorded);
        if recorded >= self.size || self.since > self.size {
            *self = Self {
                size: self.next.max(recorded),
                ..Self::default()
            };
        }
    }

    pub(crate) fn size(&self) -> usize {
        self.size
    }
}

/// The length of `frames` at `rate` frames a second.
pub(crate) fn period(frames: usize, rate: f64) -> Duration {
    Duration::from_secs_f64(frames as f64 / rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_large_burst_is_forgotten() {
        let mut burst = Burst::default();
        burst.note(480);
        assert_eq!(burst.size(), 480);
        burst.note(48_000);
        for _ in 0..100 {
            burst.note(480);
            assert_eq!(burst.size(), 48_000);
        }
        burst.note(480);
        assert_eq!(burst.size(), 480);
    }

    #[test]
    fn sends_one_slice_a_period_and_drains_only_past_a_quantum() {
        assert!(another(960, 480, 1920, 0));
        assert!(!another(960, 480, 1920, 1));
        assert!(another(2400, 480, 1920, 1));
        assert!(!another(479, 480, 1920, 0));
    }
}
