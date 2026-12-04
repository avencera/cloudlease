//! When a Durable Object alarm fires next and how retries back off
//!
//! [`Alarm`] is the object's single alarm as a trait, so the owner code that sets it runs
//! the same over a Durable Object's storage and over the simulation's seeded alarm, which
//! fires late, early or twice.

use std::{future::Future, time::Duration};

use crate::time::UnixMillis;

/// The delay before a failed alarm handler runs again
///
/// A handler that fails must leave an alarm behind, or an expired lease waits for the next
/// client request before anyone enforces it.
pub const FAILED_ALARM_RETRY: Duration = Duration::from_secs(5);

/// When an owner must next act
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wake {
    /// As soon as possible
    Now,
    /// At a stored deadline
    At(UnixMillis),
}

/// Exponential delays for cleanup retries
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Backoff {
    base: Duration,
    max: Duration,
}

impl Backoff {
    /// Creates a backoff that starts at `base` and doubles up to `max`, or `None` when
    /// `base` is zero or above `max`
    #[must_use]
    pub fn new(base: Duration, max: Duration) -> Option<Self> {
        (!base.is_zero() && base <= max).then_some(Self { base, max })
    }

    /// Returns the delay before retry number `attempt`, starting at one
    #[must_use]
    pub fn delay(&self, attempt: u32) -> Duration {
        let exponent = attempt.saturating_sub(1).min(31);

        self.base
            .checked_mul(1_u32 << exponent)
            .unwrap_or(self.max)
            .min(self.max)
    }
}

impl Default for Backoff {
    /// One second, doubling up to 15 minutes, as in rembuild
    fn default() -> Self {
        Self {
            base: Duration::from_secs(1),
            max: Duration::from_secs(15 * 60),
        }
    }
}

/// Returns the alarm time for the earliest wake, or `None` when nothing is pending
///
/// The result is always after `now`, because a Durable Object alarm set in the past fires at
/// once and a handler that keeps setting one would spin.
#[must_use]
pub fn next_alarm(wakes: impl IntoIterator<Item = Wake>, now: UnixMillis) -> Option<UnixMillis> {
    let earliest_allowed = now.saturating_add(Duration::from_millis(1));

    wakes
        .into_iter()
        .map(|wake| match wake {
            Wake::Now => earliest_allowed,
            Wake::At(at) => at.max(earliest_allowed),
        })
        .min()
}

/// A Durable Object's single alarm
///
/// Cloudflare runs the alarm handler at least once at or after the set time. A handler must
/// tolerate running early, late or twice: it reads what is due from storage and re-arms
/// from everything it knows.
pub trait Alarm {
    /// A storage failure
    type Error;

    /// Reads the set alarm, or `None` when none is set
    ///
    /// Inside an alarm handler the alarm being delivered is already cleared, so this reads
    /// `None` there until the handler sets another.
    fn get(&self) -> impl Future<Output = Result<Option<UnixMillis>, Self::Error>>;

    /// Sets the alarm, replacing any set before
    fn set(&self, at: UnixMillis) -> impl Future<Output = Result<(), Self::Error>>;

    /// Deletes the alarm
    fn delete(&self) -> impl Future<Output = Result<(), Self::Error>>;
}

/// Sets the alarm for the earliest wake, or deletes it when nothing is pending
pub async fn rearm<A: Alarm>(
    alarm: &A,
    wakes: impl IntoIterator<Item = Wake>,
    now: UnixMillis,
) -> Result<(), A::Error> {
    match next_alarm(wakes, now) {
        Some(at) => alarm.set(at).await,
        None => alarm.delete().await,
    }
}

/// Moves the alarm earlier when a wake is due before it, and otherwise leaves it as it is
///
/// For a change that can only add deadlines, such as saving one holding: the owner may have
/// wakes of its own beyond its holdings, such as a spend check, which a full [`rearm`] from
/// holdings alone would push back. An alarm left earlier than needed only runs a pass that
/// re-arms from everything the owner knows.
pub async fn pull_earlier<A: Alarm>(
    alarm: &A,
    wakes: impl IntoIterator<Item = Wake>,
    now: UnixMillis,
) -> Result<(), A::Error> {
    let Some(at) = next_alarm(wakes, now) else {
        return Ok(());
    };
    if alarm.get().await?.is_some_and(|current| current <= at) {
        return Ok(());
    }

    alarm.set(at).await
}

/// Sets the alarm a few seconds out after a handler failed
///
/// A failing alarm handler must leave an alarm behind, or nothing enforces an expired lease
/// until the next request reaches the object.
pub async fn rearm_after_failure<A: Alarm>(alarm: &A, now: UnixMillis) -> Result<(), A::Error> {
    alarm.set(now.saturating_add(FAILED_ALARM_RETRY)).await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Backoff, Wake, next_alarm};
    use crate::time::UnixMillis;

    fn at(millis: u64) -> UnixMillis {
        UnixMillis::new(millis).unwrap()
    }

    #[test]
    fn alarms_pick_the_earliest_wake_but_never_the_past() {
        let now = at(1_000);

        assert_eq!(next_alarm([], now), None);
        assert_eq!(
            next_alarm([Wake::At(at(5_000)), Wake::At(at(3_000))], now),
            Some(at(3_000))
        );
        assert_eq!(next_alarm([Wake::At(at(10))], now), Some(at(1_001)));
        assert_eq!(
            next_alarm([Wake::At(at(5_000)), Wake::Now], now),
            Some(at(1_001))
        );
    }

    #[test]
    fn retries_double_up_to_the_cap() {
        let backoff = Backoff::default();

        assert_eq!(backoff.delay(1), Duration::from_secs(1));
        assert_eq!(backoff.delay(2), Duration::from_secs(2));
        assert_eq!(backoff.delay(11), Duration::from_secs(15 * 60));
        assert_eq!(backoff.delay(u32::MAX), Duration::from_secs(15 * 60));
        assert!(Backoff::new(Duration::ZERO, Duration::from_secs(1)).is_none());
        assert!(Backoff::new(Duration::from_secs(2), Duration::from_secs(1)).is_none());
    }
}
