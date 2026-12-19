//! Exponential backoff with jitter for reconnect loops.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct Backoff {
    min: Duration,
    max: Duration,
    next: Duration,
}

impl Backoff {
    pub fn new(min: Duration, max: Duration) -> Self {
        Self {
            min,
            max: max.max(min),
            next: min,
        }
    }

    /// The standard policy for device and broker connections: 1 s to 60 s.
    pub fn standard() -> Self {
        Self::new(Duration::from_secs(1), Duration::from_secs(60))
    }

    /// Call after a connection has proven healthy.
    pub fn reset(&mut self) {
        self.next = self.min;
    }

    /// The delay to wait before the next attempt. Doubles each call up to
    /// the maximum, with up to 25 % taken off at random so that many
    /// connections dropped at once do not retry in lockstep.
    pub fn next_delay(&mut self) -> Duration {
        let base = self.next;
        self.next = (base * 2).min(self.max);
        base - base.mul_f64(0.25 * jitter())
    }
}

/// Cheap pseudo-random value in `0.0..1.0`; good enough to spread retries.
fn jitter() -> f64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    f64::from(nanos % 1000) / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_to_max_and_resets() {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(8));
        let expected = [1.0, 2.0, 4.0, 8.0, 8.0];
        for upper in expected {
            let delay = backoff.next_delay().as_secs_f64();
            assert!(
                delay <= upper && delay >= upper * 0.75,
                "{delay} vs {upper}"
            );
        }
        backoff.reset();
        assert!(backoff.next_delay() <= Duration::from_secs(1));
    }

    #[test]
    fn max_below_min_is_clamped() {
        let mut backoff = Backoff::new(Duration::from_secs(5), Duration::from_secs(1));
        backoff.next_delay();
        assert!(backoff.next_delay() <= Duration::from_secs(5));
    }
}
