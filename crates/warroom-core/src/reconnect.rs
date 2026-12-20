//! Exponential backoff with jitter, capped at 30s.
//!
//! The delay is always in `[0.8 * base, base]` where `base` doubles from 2s
//! and never exceeds 30s. Jitter comes from the caller so tests are exact and
//! the socket thread can use a fresh random value without this crate depending
//! on an RNG.

use crate::model::{RECONNECT_INITIAL_MS, RECONNECT_MAX_MS};

#[derive(Clone, Debug, Default)]
pub struct Reconnect {
    attempt: u32,
}

impl Reconnect {
    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// `jitter_unit` is any integer. Only its low bits are used.
    /// Returns the delay in milliseconds and advances the attempt.
    pub fn next_delay_ms(&mut self, jitter_unit: u64) -> u64 {
        let shift = self.attempt.min(4);
        let base = RECONNECT_INITIAL_MS
            .saturating_mul(1u64 << shift)
            .min(RECONNECT_MAX_MS);
        self.attempt = self.attempt.saturating_add(1);
        let span = (base / 5).max(1);
        let jitter = jitter_unit % (span + 1);
        base - span + jitter
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_then_caps_and_resets() {
        let mut r = Reconnect::default();
        let d0 = r.next_delay_ms(0);
        assert!((1_600..=2_000).contains(&d0), "{d0}");
        let d1 = r.next_delay_ms(u64::MAX);
        assert!((3_200..=4_000).contains(&d1), "{d1}");
        let mut last = 0;
        for _ in 0..6 {
            last = r.next_delay_ms(12345);
            assert!(last <= RECONNECT_MAX_MS, "{last}");
        }
        assert!(
            last >= RECONNECT_MAX_MS - RECONNECT_MAX_MS / 5,
            "{last}"
        );
        r.reset();
        assert_eq!(r.attempt(), 0);
        let again = r.next_delay_ms(0);
        assert!(again <= RECONNECT_INITIAL_MS);
    }
}
