//! Checked numeric conversions shared by the probes.

use std::time::Duration;

/// Whole milliseconds in `d`, saturating at `u64::MAX` (about 584 million
/// years) instead of truncating the `u128` from `Duration::as_millis`.
pub fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::millis;
    use std::time::Duration;

    #[test]
    fn millis_converts_and_saturates() {
        assert_eq!(millis(Duration::from_millis(1_234)), 1_234);
        assert_eq!(millis(Duration::from_micros(999)), 0);
        assert_eq!(millis(Duration::MAX), u64::MAX);
    }
}
