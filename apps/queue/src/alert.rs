//! What the queue Worker alerts on, and how often
//!
//! Alerts go to an ntfy topic. Each one is a cap hit, a failed create, a sweep deleting an
//! orphan, or a failure that keeps happening:
//!
//! - a pool reaching its spend cap, once per pool, when it starts draining
//! - a Vast.ai create refused by the hourly spend cap, at most once per pool an hour
//! - a Vast.ai create failure other than an empty offer search, once per pool
//! - a sweep deleting instances that no pool was releasing, on each sweep that does
//! - a pool object that fails to answer the sweep, an instance the sweep cannot delete, or
//!   (while the gate holds at least one permit) a sweep that fails outright, on the third
//!   consecutive failure (15 minutes at a 5-minute cadence) and hourly after that; when no
//!   permits are held (no Vast.ai workers are running), sweep-level failures only log

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Consecutive failures before the first alert
pub const ALERT_AFTER: u32 = 3;

/// Consecutive failures between repeated alerts after the first
pub const REALERT_EVERY: u32 = 12;

/// The streak key of a sweep that failed before it could ask any owner
pub const SWEEP_KEY: &str = "sweep";

/// The streak key prefix of an instance the sweep failed to delete, followed by its ID
pub const UNDELETED_KEY_PREFIX: &str = "undeleted:";

/// How urgent an alert is, as ntfy priorities
///
/// There is no priority 5: the alerts topic may be one that a Superalert Mac app follows, and
/// it sounds its alarm for every priority 5 message. cloudlease alerts are notifications.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Priority {
    /// ntfy priority 3, for something to look at
    Default,
    /// ntfy priority 4, for a cap that stopped workers or a sweep that keeps failing
    High,
}

impl Priority {
    /// Returns the ntfy `Priority` header value
    #[must_use]
    pub const fn header(self) -> &'static str {
        match self {
            Self::Default => "3",
            Self::High => "4",
        }
    }
}

/// One notification
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Alert {
    /// The title
    pub title: String,
    /// The body
    pub message: String,
    /// The urgency
    pub priority: Priority,
}

/// Consecutive failure counts per key, such as a pool ID or [`SWEEP_KEY`]
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Streaks(BTreeMap<String, u32>);

impl Streaks {
    /// Rebuilds streaks from stored counts
    #[must_use]
    pub const fn from_counts(counts: BTreeMap<String, u32>) -> Self {
        Self(counts)
    }

    /// Returns the stored counts
    #[must_use]
    pub const fn counts(&self) -> &BTreeMap<String, u32> {
        &self.0
    }

    /// Records one sweep: the keys in `failing` failed again, every other key succeeded
    ///
    /// Returns the new streaks and the keys due an alert, with their counts.
    #[must_use]
    pub fn record(&self, failing: &BTreeSet<String>) -> (Self, Vec<(String, u32)>) {
        let next: BTreeMap<String, u32> = failing
            .iter()
            .map(|key| {
                let count = self.0.get(key).copied().unwrap_or(0).saturating_add(1);
                (key.clone(), count)
            })
            .collect();
        let due = next
            .iter()
            .filter(|(_, count)| is_due(**count))
            .map(|(key, count)| (key.clone(), *count))
            .collect();

        (Self(next), due)
    }
}

const fn is_due(count: u32) -> bool {
    count == ALERT_AFTER
        || (count > ALERT_AFTER && (count - ALERT_AFTER).is_multiple_of(REALERT_EVERY))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{Priority, Streaks};

    fn keys(values: &[&str]) -> BTreeSet<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn a_failure_alerts_on_its_third_sweep_in_a_row_then_hourly() {
        let mut streaks = Streaks::default();
        let mut alerted_at = Vec::new();
        for sweep in 1..=28 {
            // pool_b fails once in the middle, which never alerts
            let failing = if sweep == 10 {
                keys(&["pool_a", "pool_b"])
            } else {
                keys(&["pool_a"])
            };
            let (next, due) = streaks.record(&failing);
            alerted_at.extend(due.into_iter().map(|(key, count)| (sweep, key, count)));
            streaks = next;
        }

        assert_eq!(
            alerted_at,
            vec![
                (3, "pool_a".to_owned(), 3),
                (15, "pool_a".to_owned(), 15),
                (27, "pool_a".to_owned(), 27),
            ]
        );

        // one good sweep resets the streak
        let (reset, due) = streaks.record(&BTreeSet::new());
        assert!(due.is_empty());
        assert!(reset.counts().is_empty());
    }

    #[test]
    fn no_alert_uses_the_priority_that_sounds_an_alarm() {
        assert_eq!(Priority::Default.header(), "3");
        assert_eq!(Priority::High.header(), "4");
    }
}
