//! What a managed pool's Vast.ai workers have cost, and when the pool must stop
//!
//! Vast.ai bills an instance per second at its offer's price, and a profile rents only offers
//! at or below its `max_hourly_price_cents`, so every worker is counted at that ceiling. Spend
//! counts from the moment a generation is allocated, before the create request, until its
//! instance is confirmed gone, so it never undercounts what Vast.ai bills.
//!
//! A pool stops before its cap, not at it: deleting the instances still bills while the
//! deletes are confirmed, so the check adds [`TEARDOWN_ALLOWANCE`] of every live worker's rate,
//! and of the worker about to launch, to what has accrued.

use std::time::Duration;

use cloudlease_core::time::UnixMillis;

/// How long every live worker keeps billing after the pool decides to stop
///
/// A pool reconciles every 15 seconds and the delete is confirmed within a few minutes, so
/// ten minutes of every rate covers the teardown with room to spare.
pub const TEARDOWN_ALLOWANCE: Duration = Duration::from_secs(10 * 60);

const MILLIS_PER_HOUR: u128 = 3_600_000;
const MILLICENTS_PER_CENT: u128 = 1_000;

/// One Vast.ai worker generation's billed life
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BilledGeneration {
    /// The profile's highest hourly price, the rate the worker is counted at
    pub cents_per_hour: u32,
    /// When the generation was allocated, before its create request
    pub started_at: UnixMillis,
    /// When its instance was confirmed gone, or `None` while it may still exist
    pub ended_at: Option<UnixMillis>,
}

impl BilledGeneration {
    /// Returns what the generation has cost by `now`, in thousandths of a cent
    #[must_use]
    pub fn accrued_millicents(&self, now: UnixMillis) -> u128 {
        let end = self.ended_at.unwrap_or(now).max(self.started_at);
        let millis = u128::from(end.as_millis() - self.started_at.as_millis());

        cost_millicents(self.cents_per_hour, millis)
    }

    /// Reports whether the generation may still bill
    #[must_use]
    pub const fn is_live(&self) -> bool {
        self.ended_at.is_none()
    }
}

/// Whether a pool may keep running and launch one more worker
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpendCheck {
    /// Accrued spend plus the teardown allowance stays below the cap
    Within,
    /// Accrued spend plus the teardown allowance reaches the cap
    Reached {
        /// What the pool has accrued, in whole cents rounded up
        accrued_cents: u64,
    },
}

/// Checks a pool's spend against its cap
///
/// `launching` is the hourly rate of a worker about to be created, counted as live, or `None`
/// for a check of the workers already running.
#[must_use]
pub fn check(
    generations: &[BilledGeneration],
    launching: Option<u32>,
    cap_cents: u64,
    now: UnixMillis,
) -> SpendCheck {
    let accrued: u128 = generations
        .iter()
        .map(|generation| generation.accrued_millicents(now))
        .sum();
    let live_rate: u128 = generations
        .iter()
        .filter(|generation| generation.is_live())
        .map(|generation| u128::from(generation.cents_per_hour))
        .chain(launching.map(u128::from))
        .sum();
    let allowance =
        live_rate * TEARDOWN_ALLOWANCE.as_millis() * MILLICENTS_PER_CENT / MILLIS_PER_HOUR;
    let projected = accrued.saturating_add(allowance);

    if projected >= u128::from(cap_cents) * MILLICENTS_PER_CENT {
        return SpendCheck::Reached {
            accrued_cents: whole_cents(accrued),
        };
    }

    SpendCheck::Within
}

/// Returns the accrued spend of every generation, in whole cents rounded up
#[must_use]
pub fn accrued_cents(generations: &[BilledGeneration], now: UnixMillis) -> u64 {
    whole_cents(
        generations
            .iter()
            .map(|generation| generation.accrued_millicents(now))
            .sum(),
    )
}

fn cost_millicents(cents_per_hour: u32, millis: u128) -> u128 {
    // rounded up, so a partial thousandth of a cent still counts
    (u128::from(cents_per_hour) * millis * MILLICENTS_PER_CENT).div_ceil(MILLIS_PER_HOUR)
}

fn whole_cents(millicents: u128) -> u64 {
    u64::try_from(millicents.div_ceil(MILLICENTS_PER_CENT)).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use cloudlease_core::time::UnixMillis;

    use super::{BilledGeneration, SpendCheck, accrued_cents, check};

    const HOUR: u64 = 3_600_000;

    fn at(millis: u64) -> UnixMillis {
        UnixMillis::new(millis).unwrap()
    }

    fn generation(cents_per_hour: u32, started: u64, ended: Option<u64>) -> BilledGeneration {
        BilledGeneration {
            cents_per_hour,
            started_at: at(started),
            ended_at: ended.map(at),
        }
    }

    #[test]
    fn spend_accrues_at_the_profile_ceiling_until_absence_is_proved() {
        // a $0.75/h worker for two hours, and one still running for half an hour
        let generations = [
            generation(75, 0, Some(2 * HOUR)),
            generation(75, 2 * HOUR, None),
        ];

        assert_eq!(accrued_cents(&generations, at(2 * HOUR + HOUR / 2)), 188);
        // one millisecond of a cent-per-hour worker still counts as a whole cent
        assert_eq!(accrued_cents(&[generation(1, 0, None)], at(1)), 1);
        assert_eq!(accrued_cents(&[generation(1, 5, Some(5))], at(HOUR)), 0);
    }

    #[test]
    fn a_pool_stops_a_teardown_allowance_before_its_cap() {
        let running = [generation(60, 0, None)];
        // at 50 minutes, $0.50 accrued plus 10 minutes of $0.60/h teardown is $0.60
        assert_eq!(
            check(&running, None, 61, at(50 * 60_000)),
            SpendCheck::Within
        );
        assert_eq!(
            check(&running, None, 60, at(50 * 60_000)),
            SpendCheck::Reached { accrued_cents: 50 }
        );

        // the worker about to launch brings its own teardown allowance
        assert_eq!(
            check(&running, Some(60), 61, at(50 * 60_000)),
            SpendCheck::Reached { accrued_cents: 50 }
        );

        // an ended generation keeps its spend but needs no allowance
        let ended = [generation(60, 0, Some(50 * 60_000))];
        assert_eq!(check(&ended, None, 51, at(5 * HOUR)), SpendCheck::Within);
    }
}
