//! What an AWS Spot machine actually cost, beside the ceiling the run's caps count
//!
//! A run's spend, its caps and the hourly gate count every machine at its class's
//! `price_per_hour_usd`, a ceiling no pool can bill past. This module tracks what AWS bills
//! instead, for reports only: the run object records where EC2 launched each machine
//! ([`SpotPlacement`]), reads that pool's Spot price on the alarm after launch, and reads its
//! price history over the machine's whole life once the machine is confirmed gone.
//!
//! Every read is best effort. A refused permission or a failed read never fails a launch,
//! holds up a release or keeps a permit; it leaves the machine's actual cost unknown, and a
//! run or provider with any machine of unknown cost reports none rather than a partial sum.
//!
//! [`SpotBill`] applies AWS's Linux Spot billing: per second with a 60 second minimum, each
//! instance hour at the Spot price in effect when that hour starts, and no compute charge for
//! an instance EC2 interrupts in its first hour. The root volume and public IPv4 address,
//! [`AwsSpot::overhead_per_hour`], bill for the whole life either way. A burstable type's
//! surplus credits and data sent out to the internet are not counted.

use std::time::Duration;

use cloudlease_core::time::UnixMillis;
use cloudlease_provider::aws::{AvailabilityZone, AwsRegion, InstanceType, SpotPricePoint};
use serde::{Deserialize, Serialize};

use crate::{
    money::{Billing, MicroUsd},
    provider::ProviderName,
    run::{Admitted, MachineEntry, RunRecord},
    wire::ReleaseReason,
};

/// How many times a gone machine's price history read may fail before its actual cost is
/// left unknown
pub const FINALIZE_ATTEMPTS: u8 = 6;

/// How long after a failed price history read the run object tries again
pub const FINALIZE_RETRY: Duration = Duration::from_secs(10 * 60);

/// The most price changes one machine keeps, well past the few a day a pool sees
pub const MAX_PRICE_POINTS: usize = 1_000;

const MILLIS_PER_SEC: u64 = 1_000;
const SECS_PER_HOUR: u64 = 3_600;
const MIN_BILLED_SECS: u64 = 60;

/// One Spot price change: the hourly price of a pool from `at` on
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SpotPrice {
    /// When the price took effect
    pub at: UnixMillis,
    /// The hourly price
    pub per_hour: MicroUsd,
}

impl SpotPrice {
    /// Reads a price change EC2 reported, rounding a price finer than a millionth of a
    /// dollar up so it never undercounts
    #[must_use]
    pub fn parse(point: &SpotPricePoint) -> Option<Self> {
        Some(Self {
            at: point.timestamp,
            per_hour: parse_dollars_up(&point.spot_price)?,
        })
    }
}

fn parse_dollars_up(value: &str) -> Option<MicroUsd> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let (kept, rest) = fraction.split_at(fraction.len().min(6));
    let exact = if kept.is_empty() {
        whole.to_owned()
    } else {
        format!("{whole}.{kept}")
    };
    let parsed = MicroUsd::parse_dollars(&exact).ok()?;
    if !rest.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let finer = rest.bytes().any(|byte| byte != b'0');

    Some(if finer {
        parsed.saturating_add(MicroUsd::new(1))
    } else {
        parsed
    })
}

/// The Spot pool EC2 launched a machine in
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SpotPlacement {
    /// The instance type
    pub instance_type: InstanceType,
    /// The Availability Zone
    pub availability_zone: AvailabilityZone,
}

/// What the run object knows of a Spot machine's price
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SpotPricing {
    /// Still to be settled: the price read at launch, if that read succeeded, and how many
    /// price history reads failed since the machine was confirmed gone
    Open {
        /// The pool's price when the machine launched
        #[serde(default, skip_serializing_if = "Option::is_none")]
        live: Option<SpotPrice>,
        /// Failed price history reads after the machine was gone
        #[serde(default)]
        failures: u8,
        /// When the next price history read may run, after a failed one
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_at: Option<UnixMillis>,
    },
    /// The pool's price history over the machine's whole life, oldest first, which makes its
    /// cost exact
    Finalized {
        /// The price in effect at the machine's creation, then every change until it was gone
        points: Vec<SpotPrice>,
    },
    /// No more reads: EC2 refused the permission, the reads kept failing, or the pool is
    /// unknown; the launch price, if read, still estimates the cost
    Abandoned {
        /// The pool's price when the machine launched
        #[serde(default, skip_serializing_if = "Option::is_none")]
        live: Option<SpotPrice>,
    },
}

impl Default for SpotPricing {
    fn default() -> Self {
        Self::Open {
            live: None,
            failures: 0,
            retry_at: None,
        }
    }
}

impl SpotPricing {
    /// Returns the prices a bill can be built from, and whether they cover the whole life
    fn points(&self) -> Option<(&[SpotPrice], bool)> {
        match self {
            Self::Finalized { points } => Some((points, true)),
            Self::Open {
                live: Some(price), ..
            }
            | Self::Abandoned { live: Some(price) } => Some((std::slice::from_ref(price), false)),
            Self::Open { live: None, .. } | Self::Abandoned { live: None } => None,
        }
    }
}

/// An AWS Spot machine's region, overhead, placement and pricing, recorded before its launch
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AwsSpot {
    /// The region it launches in
    pub region: AwsRegion,
    /// What its root volume and public IPv4 address cost per hour, from the class it
    /// launched with
    pub overhead_per_hour: MicroUsd,
    /// Where EC2 launched it, once the launch answered
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<SpotPlacement>,
    /// What its Spot price is known to be
    #[serde(default)]
    pub pricing: SpotPricing,
}

impl AwsSpot {
    /// Starts tracking a machine about to launch
    #[must_use]
    pub fn new(region: AwsRegion, overhead_per_hour: MicroUsd) -> Self {
        Self {
            region,
            overhead_per_hour,
            placement: None,
            pricing: SpotPricing::default(),
        }
    }

    /// Reports whether the machine's price history is still to be read once it is gone
    #[must_use]
    pub const fn awaits_finalizing(&self) -> bool {
        matches!(self.pricing, SpotPricing::Open { .. })
    }

    /// Returns when the machine's price history may next be read: `now` until a read failed,
    /// then [`FINALIZE_RETRY`] after the failure, or `None` once its pricing is settled
    #[must_use]
    pub fn next_read(&self, now: UnixMillis) -> Option<UnixMillis> {
        match self.pricing {
            SpotPricing::Open { retry_at, .. } => Some(retry_at.unwrap_or(now)),
            SpotPricing::Finalized { .. } | SpotPricing::Abandoned { .. } => None,
        }
    }

    /// Records a price history read that failed at `now` with a retryable error, giving up
    /// after [`FINALIZE_ATTEMPTS`]
    #[must_use]
    pub fn finalize_failed(&self, now: UnixMillis) -> Self {
        let pricing = match &self.pricing {
            SpotPricing::Open { live, failures, .. } if failures + 1 < FINALIZE_ATTEMPTS => {
                SpotPricing::Open {
                    live: *live,
                    failures: failures + 1,
                    retry_at: Some(now.saturating_add(FINALIZE_RETRY)),
                }
            }
            SpotPricing::Open { live, .. } => SpotPricing::Abandoned { live: *live },
            settled => settled.clone(),
        };

        Self {
            pricing,
            ..self.clone()
        }
    }

    /// Returns when a failed read put off the next one, or `None` when none has failed
    ///
    /// Due machines sorted by it read the never-failed ones first and the failing ones in
    /// turn, oldest first, so a few failing pools never keep the rest from a price
    #[must_use]
    pub const fn retry_at(&self) -> Option<UnixMillis> {
        match self.pricing {
            SpotPricing::Open { retry_at, .. } => retry_at,
            SpotPricing::Finalized { .. } | SpotPricing::Abandoned { .. } => None,
        }
    }

    /// Reports whether the machine's pool is known but its price is not yet, so the run
    /// object reads it while the machine lives
    #[must_use]
    pub const fn lacks_launch_price(&self) -> bool {
        self.placement.is_some() && matches!(self.pricing, SpotPricing::Open { live: None, .. })
    }

    /// Records a launch price or pool read that failed at `now`, waiting [`FINALIZE_RETRY`]
    /// before the next read without counting toward the history read attempts
    #[must_use]
    pub fn wait_to_retry(&self, now: UnixMillis) -> Self {
        let pricing = match &self.pricing {
            SpotPricing::Open { live, failures, .. } => SpotPricing::Open {
                live: *live,
                failures: *failures,
                retry_at: Some(now.saturating_add(FINALIZE_RETRY)),
            },
            settled => settled.clone(),
        };

        Self {
            pricing,
            ..self.clone()
        }
    }

    /// Stops reading the machine's price history, keeping the launch price as an estimate
    #[must_use]
    pub fn abandon(&self) -> Self {
        let pricing = match &self.pricing {
            SpotPricing::Open { live, .. } => SpotPricing::Abandoned { live: *live },
            settled => settled.clone(),
        };

        Self {
            pricing,
            ..self.clone()
        }
    }

    /// Records the price history of the machine's whole life from `from` to `gone_at`,
    /// keeping the change in effect at `from` and every later one
    ///
    /// No change at or before `from` leaves the earliest one standing in for it, so a pool
    /// whose history starts late is still priced.
    #[must_use]
    pub fn finalize(&self, mut points: Vec<SpotPrice>, from: UnixMillis) -> Self {
        points.sort_by_key(|point| point.at);
        points.dedup();
        let first = points
            .iter()
            .rposition(|point| point.at <= from)
            .unwrap_or(0);
        let mut points = points.split_off(first);
        points.truncate(MAX_PRICE_POINTS);

        Self {
            pricing: if points.is_empty() {
                SpotPricing::Abandoned {
                    live: self.live_price(),
                }
            } else {
                SpotPricing::Finalized { points }
            },
            ..self.clone()
        }
    }

    fn live_price(&self) -> Option<SpotPrice> {
        match self.pricing {
            SpotPricing::Open { live, .. } | SpotPricing::Abandoned { live } => live,
            SpotPricing::Finalized { .. } => None,
        }
    }
}

/// What is known of one machine's actual cost
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActualCost {
    /// Exact: priced from the pool's history over the machine's whole life
    Final(MicroUsd),
    /// Priced at the pool's launch price, since its history is not read yet or could not be
    Estimate(MicroUsd),
}

impl ActualCost {
    /// Returns the amount
    #[must_use]
    pub const fn amount(self) -> MicroUsd {
        match self {
            Self::Final(amount) | Self::Estimate(amount) => amount,
        }
    }

    /// Reports whether the amount is exact
    #[must_use]
    pub const fn is_final(self) -> bool {
        matches!(self, Self::Final(_))
    }
}

/// The inputs to an exact Spot bill after the provider supplies the full price history
#[derive(Serialize, Deserialize)]
pub(crate) struct FinalSpotBill {
    pub(crate) from: UnixMillis,
    pub(crate) gone_at: UnixMillis,
    points: Vec<SpotPrice>,
    overhead_per_hour: MicroUsd,
    free_compute: bool,
}

impl FinalSpotBill {
    pub(crate) fn of(admitted: &Admitted, gone_at: UnixMillis) -> Option<Self> {
        let bill = SpotBill::of(admitted, Some(gone_at))?;
        if !bill.exact || bill.points.is_empty() {
            return None;
        }
        Some(Self {
            from: bill.from,
            gone_at,
            points: bill.points.to_vec(),
            overhead_per_hour: bill.overhead_per_hour,
            free_compute: bill.free_compute,
        })
    }

    pub(crate) fn cost_within(&self, since: UnixMillis, until: UnixMillis) -> Option<MicroUsd> {
        SpotBill::new(
            &self.points,
            self.overhead_per_hour,
            self.from,
            Some(self.gone_at),
            self.free_compute,
        )
        .cost_within(since, until)
        .map(ActualCost::amount)
    }
}

/// One Spot machine's bill: its prices, overhead and life
#[derive(Clone, Copy, Debug)]
pub struct SpotBill<'a> {
    points: &'a [SpotPrice],
    exact: bool,
    overhead_per_hour: MicroUsd,
    from: UnixMillis,
    gone_at: Option<UnixMillis>,
    free_compute: bool,
}

impl<'a> SpotBill<'a> {
    /// Builds the bill of an admitted machine whose resources were gone at `gone_at`, or
    /// `None` when its pool or price is unknown
    #[must_use]
    pub fn of(admitted: &'a Admitted, gone_at: Option<UnixMillis>) -> Option<Self> {
        let spot = admitted.aws_spot.as_ref()?;
        spot.placement.as_ref()?;
        let (points, complete) = spot.pricing.points()?;
        // AWS waives the compute of an instance it interrupts within its first hour; the
        // instance launched after the lease was created and was gone when the lease ended,
        // so a lease shorter than an hour proves the instance was too
        let free_compute = admitted.release.is_some_and(|release| {
            release.reason == ReleaseReason::Interrupted
                && release
                    .at
                    .as_millis()
                    .saturating_sub(admitted.created_at.as_millis())
                    < SECS_PER_HOUR * MILLIS_PER_SEC
        });

        Some(Self {
            points,
            exact: complete && gone_at.is_some(),
            overhead_per_hour: spot.overhead_per_hour,
            from: admitted.created_at,
            gone_at,
            free_compute,
        })
    }

    /// Builds a bill from its parts
    #[must_use]
    pub const fn new(
        points: &'a [SpotPrice],
        overhead_per_hour: MicroUsd,
        from: UnixMillis,
        gone_at: Option<UnixMillis>,
        free_compute: bool,
    ) -> Self {
        Self {
            points,
            exact: gone_at.is_some(),
            overhead_per_hour,
            from,
            gone_at,
            free_compute,
        }
    }

    /// What the machine has cost as of `now`: until it was gone, or until `now` while it
    /// may still exist
    #[must_use]
    pub fn cost(&self, now: UnixMillis) -> Option<ActualCost> {
        let amount = self.as_of(self.gone_at.unwrap_or(now).max(self.from))?;

        Some(if self.exact {
            ActualCost::Final(amount)
        } else {
            ActualCost::Estimate(amount)
        })
    }

    /// What the machine was billed for the time from `since` to `until`, both included
    ///
    /// It is the bill as of `until` less the bill just before `since`, as
    /// [`BilledLife::billed_within`](crate::money::BilledLife::billed_within) counts the
    /// ceiling, so windows that tile a life add up to its whole bill.
    #[must_use]
    pub fn cost_within(&self, since: UnixMillis, until: UnixMillis) -> Option<ActualCost> {
        let before = match since.as_millis().checked_sub(1).and_then(UnixMillis::new) {
            Some(before) => self.as_of(before)?,
            None => MicroUsd::ZERO,
        };
        let amount = self.as_of(until)?.saturating_sub(before);

        Some(if self.exact {
            ActualCost::Final(amount)
        } else {
            ActualCost::Estimate(amount)
        })
    }

    /// What the machine adds per hour at `now`: its Spot price then and its overhead, or
    /// nothing once it is gone
    #[must_use]
    pub fn per_hour(&self, now: UnixMillis) -> Option<MicroUsd> {
        if self.gone_at.is_some() {
            return Some(MicroUsd::ZERO);
        }

        Some(
            price_at(self.points, now)?
                .per_hour
                .saturating_add(self.overhead_per_hour),
        )
    }

    /// Returns the Spot price in effect when the machine was gone, or at `now` while it may
    /// still exist
    #[must_use]
    pub fn spot_price(&self, now: UnixMillis) -> Option<MicroUsd> {
        price_at(self.points, self.gone_at.unwrap_or(now)).map(|price| price.per_hour)
    }

    /// The bill for the life up to `at`, nothing before the machine's creation
    fn as_of(&self, at: UnixMillis) -> Option<MicroUsd> {
        if at < self.from {
            return Some(MicroUsd::ZERO);
        }
        let to = self.gone_at.map_or(at, |gone_at| gone_at.min(at));
        let compute = if self.free_compute {
            MicroUsd::ZERO
        } else {
            spot_compute(self.points, self.from, to)?
        };

        Some(compute.saturating_add(Billing::AWS.billed(self.overhead_per_hour, self.from, to)))
    }
}

/// What one admitted machine actually cost as of `now`, or `None` when it is unknown
///
/// A machine the provider refused for stock was never billed, so it cost nothing.
#[must_use]
pub fn machine_cost(
    admitted: &Admitted,
    gone_at: Option<UnixMillis>,
    now: UnixMillis,
) -> Option<ActualCost> {
    if admitted.out_of_stock {
        return Some(ActualCost::Final(MicroUsd::ZERO));
    }

    SpotBill::of(admitted, gone_at)?.cost(now)
}

/// Adds up costs, or `None` if any is unknown, so a total is never a partial sum; it is
/// final only when every cost is
pub fn total(costs: impl IntoIterator<Item = Option<ActualCost>>) -> Option<ActualCost> {
    costs
        .into_iter()
        .try_fold(ActualCost::Final(MicroUsd::ZERO), |sum, cost| {
            let cost = cost?;
            let amount = sum.amount().saturating_add(cost.amount());
            Some(if sum.is_final() && cost.is_final() {
                ActualCost::Final(amount)
            } else {
                ActualCost::Estimate(amount)
            })
        })
}

/// What an AWS run's admitted machines actually cost as of `now`, or `None` for another
/// provider or when any machine's cost is unknown
#[must_use]
pub fn run_cost(
    run: &RunRecord,
    machines: &[MachineEntry<'_>],
    now: UnixMillis,
) -> Option<ActualCost> {
    if run.provider != ProviderName::Aws {
        return None;
    }

    total(machines.iter().filter_map(|machine| {
        let admitted = machine.record.admitted()?;
        Some(machine_cost(admitted, machine.released_at(), now))
    }))
}

/// What an AWS run's machines actually cost within a window, and what those that may still
/// exist add per hour at its end, or `None` for another provider or when any machine's
/// cost is unknown
#[must_use]
pub fn run_cost_within(
    run: &RunRecord,
    machines: &[MachineEntry<'_>],
    since: UnixMillis,
    until: UnixMillis,
) -> Option<(MicroUsd, MicroUsd)> {
    if run.provider != ProviderName::Aws {
        return None;
    }

    machines
        .iter()
        .filter_map(|machine| {
            let admitted = machine.record.admitted()?;
            Some((admitted, machine.released_at()))
        })
        .filter(|(admitted, _)| !admitted.out_of_stock)
        // a machine whose life misses the window adds nothing, so its price need not be known
        .filter(|(admitted, gone_at)| {
            admitted.created_at <= until && gone_at.is_none_or(|gone_at| gone_at >= since)
        })
        .try_fold(
            (MicroUsd::ZERO, MicroUsd::ZERO),
            |(accrued, per_hour), (admitted, gone_at)| {
                let bill = SpotBill::of(admitted, gone_at)?;
                let within = bill.cost_within(since, until)?.amount();
                Some((
                    accrued.saturating_add(within),
                    per_hour.saturating_add(bill.per_hour(until)?),
                ))
            },
        )
}

/// What AWS bills a Linux Spot instance's compute from `from` to `to`, or `None` with no
/// price to bill at
///
/// The billed time is every started second, at least 60. Each instance hour, counted from
/// `from`, is billed at the price in effect when it starts. The per-second sum is rounded up
/// to the next millionth of a dollar once, so it never undercounts.
#[must_use]
pub fn spot_compute(points: &[SpotPrice], from: UnixMillis, to: UnixMillis) -> Option<MicroUsd> {
    let elapsed = to.as_millis().saturating_sub(from.as_millis());
    let billed_secs = elapsed.div_ceil(MILLIS_PER_SEC).max(MIN_BILLED_SECS);

    let mut micro_secs: u128 = 0;
    let mut hour_start: u64 = 0;
    while hour_start < billed_secs {
        let secs = (billed_secs - hour_start).min(SECS_PER_HOUR);
        let at = from.saturating_add(Duration::from_secs(hour_start));
        let price = price_at(points, at)?;
        micro_secs += u128::from(price.per_hour.micros()) * u128::from(secs);
        hour_start += SECS_PER_HOUR;
    }
    let micros = micro_secs.div_ceil(u128::from(SECS_PER_HOUR));

    Some(MicroUsd::new(u64::try_from(micros).unwrap_or(u64::MAX)))
}

/// The price in effect at `at`: the latest change at or before it, or the earliest change
/// when every change is later
fn price_at(points: &[SpotPrice], at: UnixMillis) -> Option<SpotPrice> {
    points
        .iter()
        .filter(|point| point.at <= at)
        .max_by_key(|point| point.at)
        .or_else(|| points.iter().min_by_key(|point| point.at))
        .copied()
}

#[cfg(test)]
mod tests {
    use cloudlease_core::time::UnixMillis;
    use cloudlease_provider::aws::{AvailabilityZone, AwsRegion, InstanceType, SpotPricePoint};

    use super::{
        ActualCost, AwsSpot, FINALIZE_ATTEMPTS, SpotBill, SpotPlacement, SpotPrice, SpotPricing,
        spot_compute,
    };
    use crate::money::MicroUsd;

    const SEC: u64 = 1_000;
    const HOUR: u64 = 3_600 * SEC;
    // a start well after the epoch, so a window may begin before it
    const T0: u64 = 1_000 * HOUR;

    fn at(millis: u64) -> UnixMillis {
        UnixMillis::new(millis).unwrap()
    }

    fn dollars(value: &str) -> MicroUsd {
        MicroUsd::parse_dollars(value).unwrap()
    }

    fn price(at_millis: u64, per_hour: &str) -> SpotPrice {
        SpotPrice {
            at: at(at_millis),
            per_hour: dollars(per_hour),
        }
    }

    #[test]
    fn ec2_prices_parse_exactly_and_round_finer_digits_up() {
        let point = |spot_price: &str| SpotPricePoint {
            timestamp: at(T0),
            spot_price: spot_price.to_owned(),
            instance_type: "c7a.8xlarge".to_owned(),
            availability_zone: "us-east-1f".to_owned(),
        };

        assert_eq!(
            SpotPrice::parse(&point("1.269600")).unwrap().per_hour,
            dollars("1.2696")
        );
        assert_eq!(
            SpotPrice::parse(&point("2")).unwrap().per_hour,
            dollars("2")
        );
        assert_eq!(
            SpotPrice::parse(&point("0.12345670")).unwrap().per_hour,
            dollars("0.123457")
        );
        assert_eq!(
            SpotPrice::parse(&point("0.1234560000")).unwrap().per_hour,
            dollars("0.123456")
        );
        for invalid in ["", "-1", "1.2.3", "0.1234567x", "abc"] {
            assert!(SpotPrice::parse(&point(invalid)).is_none(), "{invalid}");
        }
    }

    #[test]
    fn compute_bills_every_started_second_with_a_one_minute_minimum() {
        let points = [price(T0, "3.6")];
        let compute = |millis: u64| spot_compute(&points, at(T0), at(T0 + millis)).unwrap();

        // $3.60 an hour is $0.001 a second
        assert_eq!(compute(0), dollars("0.06"));
        assert_eq!(compute(59 * SEC), dollars("0.06"));
        assert_eq!(compute(61 * SEC), dollars("0.061"));
        // a started second is billed whole
        assert_eq!(compute(61 * SEC + 1), dollars("0.062"));
        assert_eq!(compute(HOUR), dollars("3.6"));
        assert!(spot_compute(&[], at(T0), at(T0 + HOUR)).is_none());
    }

    #[test]
    fn each_instance_hour_is_billed_at_the_price_in_effect_when_it_starts() {
        // the price rises mid first hour and falls mid second hour
        let points = [
            price(T0 - 2 * HOUR, "1.0"),
            price(T0 + HOUR / 2, "2.0"),
            price(T0 + 3 * HOUR / 2, "0.5"),
        ];
        let compute = |millis: u64| spot_compute(&points, at(T0), at(T0 + millis)).unwrap();

        // hour one starts at $1.00 and keeps it though the price changes inside it
        assert_eq!(compute(HOUR), dollars("1.0"));
        // hour two starts at $2.00
        assert_eq!(compute(2 * HOUR), dollars("3.0"));
        // hour three starts at $0.50, and only a quarter of it is used
        assert_eq!(compute(2 * HOUR + HOUR / 4), dollars("3.125"));

        // with no change at or before the start, the earliest change stands in for it
        let late = [price(T0 + 10 * SEC, "7.2"), price(T0 + HOUR, "3.6")];
        assert_eq!(
            spot_compute(&late, at(T0), at(T0 + 2 * HOUR)).unwrap(),
            dollars("10.8")
        );
        // the order the points come in does not matter
        let shuffled = [points[2], points[0], points[1]];
        assert_eq!(
            spot_compute(&shuffled, at(T0), at(T0 + 2 * HOUR)).unwrap(),
            dollars("3.0")
        );
    }

    #[test]
    fn a_sum_of_fractions_rounds_up_once() {
        // $0.000001 an hour for 61 seconds is 61/3600 of a micro-dollar
        let points = [price(T0, "0.000001")];
        assert_eq!(
            spot_compute(&points, at(T0), at(T0 + 61 * SEC)).unwrap(),
            MicroUsd::new(1)
        );
    }

    #[test]
    fn an_interruption_in_the_first_hour_bills_only_the_overhead() {
        let points = [price(T0, "3.6")];
        let overhead = dollars("0.036");
        let interrupted = SpotBill::new(&points, overhead, at(T0), Some(at(T0 + HOUR / 2)), true);
        let released = SpotBill::new(&points, overhead, at(T0), Some(at(T0 + HOUR / 2)), false);

        // the overhead bills as the ceiling counts it, every second started by the end, so
        // 1,801 seconds at $0.036 an hour
        assert_eq!(
            interrupted.cost(at(T0 + 2 * HOUR)),
            Some(ActualCost::Final(dollars("0.01801")))
        );
        assert_eq!(
            released.cost(at(T0 + 2 * HOUR)),
            Some(ActualCost::Final(dollars("1.81801")))
        );
    }

    #[test]
    fn a_window_counts_the_bill_that_grew_inside_it_and_windows_add_up() {
        let points = [price(T0 - HOUR, "1.0"), price(T0 + HOUR + HOUR / 2, "2.0")];
        let overhead = dollars("0.01");
        let gone = at(T0 + 3 * HOUR);
        let bill = SpotBill::new(&points, overhead, at(T0), Some(gone), false);
        let whole = bill.cost(at(T0 + 10 * HOUR)).unwrap().amount();
        // $1 for hour one, $1 for hour two (it started before the change), $2 for hour three
        // and 10,801 seconds of overhead
        assert_eq!(whole, dollars("4.030003"));

        let first = bill.cost_within(at(0), at(T0 + 2 * HOUR)).unwrap().amount();
        let second = bill
            .cost_within(at(T0 + 2 * HOUR + 1), at(T0 + 5 * HOUR))
            .unwrap()
            .amount();
        assert_eq!(first.saturating_add(second), whole);
        // a window before the machine, or after it was gone, adds nothing
        assert_eq!(
            bill.cost_within(at(0), at(T0 - 1)).unwrap().amount(),
            MicroUsd::ZERO
        );
        assert_eq!(
            bill.cost_within(at(T0 + 4 * HOUR), at(T0 + 9 * HOUR))
                .unwrap()
                .amount(),
            MicroUsd::ZERO
        );
        assert_eq!(bill.per_hour(at(T0 + 4 * HOUR)), Some(MicroUsd::ZERO));
        assert_eq!(bill.spot_price(at(T0 + 9 * HOUR)), Some(dollars("2.0")));

        // a machine that may still exist is an estimate up to now, priced at now's price
        let live = SpotBill::new(&points[..1], overhead, at(T0), None, false);
        assert_eq!(
            live.cost(at(T0 + HOUR)),
            Some(ActualCost::Estimate(dollars("1.010003")))
        );
        assert_eq!(live.per_hour(at(T0 + HOUR)), Some(dollars("1.01")));
    }

    #[test]
    fn pricing_retries_a_bounded_number_of_times_and_keeps_the_launch_price() {
        let live = price(T0, "0.5");
        let mut spot = AwsSpot::new(AwsRegion::parse("us-east-1").unwrap(), dollars("0.01"));
        // a launch price read waits out a failure but uses up none of the history reads
        assert!(!spot.lacks_launch_price());
        spot.placement = Some(SpotPlacement {
            instance_type: InstanceType::parse("c7g.4xlarge").unwrap(),
            availability_zone: AvailabilityZone::parse("us-east-1a").unwrap(),
        });
        assert!(spot.lacks_launch_price());
        let waiting = spot.wait_to_retry(at(T0));
        assert_eq!(waiting.next_read(at(T0)), Some(at(T0 + 600 * SEC)));
        assert!(matches!(
            waiting.pricing,
            SpotPricing::Open { failures: 0, .. }
        ));

        spot.pricing = SpotPricing::Open {
            live: Some(live),
            failures: 0,
            retry_at: None,
        };
        assert_eq!(spot.next_read(at(T0)), Some(at(T0)));
        // each failure waits out the retry interval before the next read
        for attempt in 1..u64::from(FINALIZE_ATTEMPTS) {
            let failed_at = T0 + attempt * HOUR;
            spot = spot.finalize_failed(at(failed_at));
            assert!(spot.awaits_finalizing());
            assert_eq!(
                spot.next_read(at(failed_at)),
                Some(at(failed_at + 600 * SEC))
            );
        }
        spot = spot.finalize_failed(at(T0 + 10 * HOUR));
        assert_eq!(spot.next_read(at(T0 + 10 * HOUR)), None);
        assert_eq!(spot.pricing, SpotPricing::Abandoned { live: Some(live) });
        assert!(!spot.awaits_finalizing());

        // the history keeps the change in effect at the creation and every later one
        let finalized = AwsSpot::new(AwsRegion::parse("us-east-1").unwrap(), dollars("0.01"))
            .finalize(
                vec![
                    price(T0 + HOUR, "0.7"),
                    price(T0 - 2 * HOUR, "0.3"),
                    price(T0 - HOUR, "0.4"),
                    price(T0 + HOUR, "0.7"),
                ],
                at(T0),
            );
        assert_eq!(
            finalized.pricing,
            SpotPricing::Finalized {
                points: vec![price(T0 - HOUR, "0.4"), price(T0 + HOUR, "0.7")]
            }
        );
        // an empty history leaves the cost an estimate at best
        assert_eq!(
            spot.finalize(Vec::new(), at(T0)).pricing,
            SpotPricing::Abandoned { live: Some(live) }
        );
    }
}
