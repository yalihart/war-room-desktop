//! When to check. All arguments are plain numbers so the rules are testable without a clock.

pub const BASE_S: i64 = 6 * 3600;
pub const JITTER_S: i64 = 30 * 60;
/// "After the first feed connection (max 2 min)".
pub const FIRST_CHECK_MAX_S: i64 = 120;
pub const RESTART_QUIET_S: i64 = 60;

/// Seconds to the next check: 6 h ± 30 min, `u` uniform in [0, 1) and re-drawn every time.
pub fn next_delay_s(u: f64) -> i64 {
    let u = u.clamp(0.0, 1.0);
    BASE_S - JITTER_S + (u * (2 * JITTER_S) as f64) as i64
}

/// After a rate limit: wait for the reset (or `retry-after`) and then 0-30 min more, so a whole office does not return at once.
pub fn after_limit_s(now: i64, reset_epoch: Option<i64>, retry_after_s: Option<i64>, u: f64) -> i64 {
    let wait = match (retry_after_s, reset_epoch) {
        (Some(r), _) => r.max(0),
        (None, Some(reset)) => (reset - now).max(0),
        // No hint at all: the API window is an hour.
        (None, None) => 3600,
    };
    wait + (u.clamp(0.0, 1.0) * JITTER_S as f64) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_stays_within_six_hours_plus_or_minus_thirty_minutes() {
        assert_eq!(next_delay_s(0.0), 5 * 3600 + 1800);
        assert_eq!(next_delay_s(1.0), 6 * 3600 + 1800);
        let mid = next_delay_s(0.5);
        assert!((mid - 6 * 3600).abs() <= 1);
        for i in 0..=100 {
            let d = next_delay_s(i as f64 / 100.0);
            assert!((5 * 3600 + 1800..=6 * 3600 + 1800).contains(&d));
        }
    }

    #[test]
    fn over_48_hours_that_is_eight_to_ten_checks() {
        let mut t = 0i64;
        let mut n = 0;
        let mut u = 0.13;
        while t < 48 * 3600 {
            t += next_delay_s(u);
            u = (u * 7.3 + 0.31).fract();
            if t < 48 * 3600 {
                n += 1;
            }
        }
        // the start-up check plus these
        assert!((7..=9).contains(&n), "{n}");
    }

    #[test]
    fn after_a_limit_it_waits_for_the_reset_then_up_to_thirty_minutes() {
        assert_eq!(after_limit_s(1000, Some(1600), None, 0.0), 600);
        assert_eq!(after_limit_s(1000, Some(1600), None, 1.0), 600 + 1800);
        assert_eq!(after_limit_s(1000, Some(500), None, 0.0), 0);
        assert_eq!(after_limit_s(1000, Some(1600), Some(30), 0.0), 30);
        assert_eq!(after_limit_s(1000, None, None, 0.0), 3600);
    }
}
