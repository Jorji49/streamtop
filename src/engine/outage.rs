//! Session-local origin outage history.
use std::{collections::VecDeque, time::Instant};

const KEEP: usize = 32;

#[allow(clippy::struct_field_names)] // The JSON fields make their millisecond units explicit.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct OutageEpisode {
    pub detected_unix_ms: i64,
    pub duration_ms: u64,
    pub recovered_unix_ms: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct OutageHistory {
    active: Option<(Instant, i64)>,
    closed: VecDeque<OutageEpisode>,
    total: u32,
}

impl OutageHistory {
    pub const fn observe_stall(&mut self, now: Instant, unix_ms: i64) {
        if self.active.is_none() {
            self.active = Some((now, unix_ms));
            self.total = self.total.saturating_add(1);
        }
    }

    pub fn observe_progress(&mut self, now: Instant, unix_ms: i64) {
        if let Some((start, detected_unix_ms)) = self.active.take() {
            if self.closed.len() == KEEP {
                self.closed.pop_front();
            }
            self.closed.push_back(OutageEpisode {
                detected_unix_ms,
                duration_ms: elapsed_ms(now, start),
                recovered_unix_ms: Some(unix_ms),
            });
        }
    }

    pub const fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub const fn total(&self) -> u32 {
        self.total
    }

    pub fn latest(&self, now: Instant) -> Option<OutageEpisode> {
        if let Some((start, detected_unix_ms)) = self.active {
            return Some(OutageEpisode {
                detected_unix_ms,
                duration_ms: elapsed_ms(now, start),
                recovered_unix_ms: None,
            });
        }
        self.closed.back().cloned()
    }

    pub fn snapshot(&self, now: Instant) -> Vec<OutageEpisode> {
        let skip = usize::from(self.is_active() && self.closed.len() == KEEP);
        let mut result: Vec<_> = self.closed.iter().skip(skip).cloned().collect();
        if let Some((start, detected_unix_ms)) = self.active {
            result.push(OutageEpisode {
                detected_unix_ms,
                duration_ms: elapsed_ms(now, start),
                recovered_unix_ms: None,
            });
        }
        result
    }
}

fn elapsed_ms(now: Instant, start: Instant) -> u64 {
    u64::try_from(now.saturating_duration_since(start).as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn repeats_do_not_create_a_new_outage_and_duration_uses_monotonic_time() {
        let start = Instant::now();
        let mut history = OutageHistory::default();
        history.observe_stall(start, 1200);
        history.observe_stall(start + Duration::from_secs(1), 1800);
        let active = history.snapshot(start + Duration::from_secs(2));
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].detected_unix_ms, 1200);
        assert_eq!(active[0].duration_ms, 2000);
        assert_eq!(active[0].recovered_unix_ms, None);
        history.observe_progress(start + Duration::from_secs(3), 1100);
        history.observe_progress(start + Duration::from_secs(4), 2000);
        assert_eq!(history.total(), 1);
        assert_eq!(history.snapshot(start)[0].duration_ms, 3000);
        assert_eq!(history.snapshot(start)[0].recovered_unix_ms, Some(1100));
        history.observe_stall(start + Duration::from_secs(5), 2100);
        assert_eq!(history.total(), 2);
        assert!(history.is_active());
    }

    #[test]
    fn snapshot_bounds_closed_and_active_records_without_losing_total() {
        let now = Instant::now();
        let mut history = OutageHistory::default();
        for i in 0..40 {
            history.observe_stall(now, i);
            history.observe_progress(now, i);
        }
        history.observe_stall(now, 40);
        let snapshot = history.snapshot(now);
        assert_eq!(history.total(), 41);
        assert_eq!(snapshot.len(), KEEP);
        assert_eq!(snapshot[0].detected_unix_ms, 9);
        assert_eq!(snapshot[31].recovered_unix_ms, None);
    }
}
