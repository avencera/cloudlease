//! Accrued spend across runs, for the operator's spend report
//!
//! Each run is its own object, so nothing can list them; the run index records every run
//! when it is created ([`IndexedRun`]) and when it was found released ([`IndexEntry`]). The
//! report combines settled bills with live answers for its [`SpendWindow`], and
//! [`SpendReport::build`] adds the answers up per provider. A run that did
//! not answer is listed as such and leaves its provider's total incomplete; it never counts
//! as nothing.

use std::collections::BTreeMap;

use cloudlease_core::time::UnixMillis;
use serde::{Deserialize, Serialize};

use crate::{
    ids::{AppName, ClassName, RunId, RunName},
    money::{BilledLife, Billing, Dollars, MicroUsd},
    provider::ProviderName,
    run::{MachineEntry, RunEnd, RunRecord, run_state},
    spot::{FinalSpotBill, run_cost_within},
    time::Timestamp,
    wire::RunState,
};

/// A closed window of time, `since` no later than `until`
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct SpendWindow {
    since: UnixMillis,
    until: UnixMillis,
}

/// A window whose start is after its end
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("since must not be after the end of the window")]
pub struct WindowError;

impl SpendWindow {
    /// Creates the window from `since` to `until`
    pub fn new(since: UnixMillis, until: UnixMillis) -> Result<Self, WindowError> {
        if since > until {
            return Err(WindowError);
        }

        Ok(Self { since, until })
    }

    /// Creates the window that ends at `until` and starts at `since`, or at `until` when
    /// `since` is after it
    #[must_use]
    pub fn clamped(since: UnixMillis, until: UnixMillis) -> Self {
        Self {
            since: since.min(until),
            until,
        }
    }

    /// Returns the start
    #[must_use]
    pub const fn since(self) -> UnixMillis {
        self.since
    }

    /// Returns the end
    #[must_use]
    pub const fn until(self) -> UnixMillis {
        self.until
    }
}

impl<'de> Deserialize<'de> for SpendWindow {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            since: UnixMillis,
            until: UnixMillis,
        }

        let raw = Raw::deserialize(deserializer)?;
        Self::new(raw.since, raw.until).map_err(serde::de::Error::custom)
    }
}

/// A run as the index records it when the run is created
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct IndexedRun {
    /// The run
    pub run_id: RunId,
    /// The app that created it
    pub app: AppName,
    /// Its display name
    pub name: RunName,
    /// Its machine class
    pub class: ClassName,
    /// Its class's provider
    pub provider: ProviderName,
    /// When it was created
    pub created_at: UnixMillis,
    /// No lease outlives this
    pub deadline_at: UnixMillis,
}

impl IndexedRun {
    /// Takes the indexed fields of a run
    #[must_use]
    pub fn of(run: &RunRecord) -> Self {
        Self {
            run_id: run.run_id.clone(),
            app: run.app.clone(),
            name: run.name.clone(),
            class: run.class.clone(),
            provider: run.provider,
            created_at: run.created_at,
            deadline_at: run.deadline_at,
        }
    }
}

/// One run in the index
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct IndexEntry {
    /// The run as created
    #[serde(flatten)]
    pub run: IndexedRun,
    /// When the run was released, once a report found it released
    pub ended_at: Option<UnixMillis>,
}

impl IndexEntry {
    /// Reports whether the run may have had a machine within `window`
    ///
    /// A run not yet found released may still hold machines, whatever its deadline: a
    /// resource the provider keeps failing to delete is billed until it is gone.
    #[must_use]
    pub fn may_have_lived_in(&self, window: SpendWindow) -> bool {
        self.run.created_at <= window.until
            && self
                .ended_at
                .is_none_or(|ended_at| ended_at >= window.since)
    }
}

/// A run's spend within a window, as its run object reports it
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RunSpend {
    /// The run
    pub run_id: RunId,
    /// The app that created it
    pub app: AppName,
    /// Its display name
    pub name: RunName,
    /// Its machine class
    pub class: ClassName,
    /// Its class's provider
    pub provider: ProviderName,
    /// Where it is in its life at the window's end
    pub state: RunState,
    /// When it was created
    pub created_at: Timestamp,
    /// When it was released: the later of its end and the moment its last machine was
    /// confirmed gone, or `null` while it is not released
    pub ended_at: Option<Timestamp>,
    /// What its machines were billed for the increments that started within the window
    pub accrued_usd: Dollars,
    /// What its machines that may still exist cost per hour at the window's end
    pub per_hour_usd: Dollars,
    /// What an AWS Spot run's machines actually cost within the window; absent for other
    /// providers and when any machine's cost is unknown, so it is never a partial sum
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_accrued_usd: Option<Dollars>,
    /// What an AWS Spot run's machines that may still exist actually cost per hour at the
    /// window's end, Spot price and overhead; absent with `actual_accrued_usd`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_per_hour_usd: Option<Dollars>,
}

/// A run object's answer, including reusable billing data only after settlement
#[derive(Serialize, Deserialize)]
pub struct SpendAnswer {
    /// The requested window, also available before settlement
    #[serde(flatten)]
    pub spend: RunSpend,
    /// The complete billing history, independent of the requested window
    pub history: Option<FinalSpend>,
}

impl SpendAnswer {
    pub(crate) fn of(run: &RunRecord, machines: &[MachineEntry<'_>], window: SpendWindow) -> Self {
        let spend = run_spend_within(run, machines, window);
        let history = spend.ended_at.and_then(|_| FinalSpend::of(run, machines));
        Self { spend, history }
    }
}

/// Immutable billing inputs for all charged machines of a released run
#[derive(Serialize, Deserialize)]
pub struct FinalSpend {
    billing: Billing,
    price_per_hour: MicroUsd,
    machines: ClosedMachines,
}

#[derive(Serialize, Deserialize)]
enum ClosedMachines {
    Standard(Vec<ClosedLife>),
    Spot(Vec<FinalSpotBill>),
}

#[derive(Serialize, Deserialize)]
struct ClosedLife {
    from: UnixMillis,
    gone_at: UnixMillis,
}

impl FinalSpend {
    fn of(run: &RunRecord, machines: &[MachineEntry<'_>]) -> Option<Self> {
        let charged = machines.iter().filter_map(|machine| {
            let admitted = machine.record.admitted().filter(|a| !a.out_of_stock)?;
            Some((admitted, machine.released_at()))
        });
        let machines = if run.provider == ProviderName::Aws {
            ClosedMachines::Spot(
                charged
                    .map(|(admitted, gone)| FinalSpotBill::of(admitted, gone?))
                    .collect::<Option<_>>()?,
            )
        } else {
            ClosedMachines::Standard(
                charged
                    .map(|(admitted, gone)| {
                        Some(ClosedLife {
                            from: admitted.created_at,
                            gone_at: gone?,
                        })
                    })
                    .collect::<Option<_>>()?,
            )
        };
        Some(Self {
            billing: run.billing,
            price_per_hour: run.price_per_hour,
            machines,
        })
    }

    /// Reprices the closed lives for a new window, or requests a live read if not applicable
    #[must_use]
    pub fn within(&self, entry: &IndexEntry, window: SpendWindow) -> Option<RunSpend> {
        let ended = entry.ended_at.filter(|at| *at <= window.until)?;
        let mut accrued = MicroUsd::ZERO;
        let mut charge = |from, gone_at| {
            let life = BilledLife {
                from,
                gone_at: Some(gone_at),
            };
            accrued = accrued.saturating_add(life.billed_within(
                self.billing,
                self.price_per_hour,
                window.since,
                window.until,
            ));
        };
        let run = &entry.run;
        let actual = match &self.machines {
            ClosedMachines::Standard(lives) if run.provider != ProviderName::Aws => {
                for life in lives {
                    charge(life.from, life.gone_at);
                }
                None
            }
            ClosedMachines::Spot(bills) if run.provider == ProviderName::Aws => {
                let mut total = MicroUsd::ZERO;
                for bill in bills {
                    charge(bill.from, bill.gone_at);
                    total = total.saturating_add(bill.cost_within(window.since, window.until)?);
                }
                Some(Dollars(total))
            }
            _ => return None,
        };
        Some(RunSpend {
            run_id: run.run_id.clone(),
            app: run.app.clone(),
            name: run.name.clone(),
            class: run.class.clone(),
            provider: run.provider,
            state: RunState::Released,
            created_at: Timestamp(run.created_at),
            ended_at: Some(Timestamp(ended)),
            accrued_usd: Dollars(accrued),
            per_hour_usd: Dollars(MicroUsd::ZERO),
            actual_accrued_usd: actual,
            actual_per_hour_usd: actual.map(|_| Dollars(MicroUsd::ZERO)),
        })
    }
}

/// Reports a run's spend within `window`, as of the window's end
///
/// Machine lives are clipped to the window: each machine adds the increments of its billing
/// that started within it, at the price the run was created with.
#[must_use]
pub fn run_spend_within(
    run: &RunRecord,
    machines: &[MachineEntry<'_>],
    window: SpendWindow,
) -> RunSpend {
    let lives: Vec<_> = machines
        .iter()
        .filter_map(MachineEntry::billed_life)
        .collect();
    let accrued = lives.iter().fold(MicroUsd::ZERO, |total, life| {
        total.saturating_add(life.billed_within(
            run.billing,
            run.price_per_hour,
            window.since,
            window.until,
        ))
    });
    // a machine admitted after the window ends costs nothing per hour as of its end
    let per_hour = lives
        .iter()
        .filter(|life| life.gone_at.is_none() && life.from <= window.until)
        .fold(MicroUsd::ZERO, |total, _| {
            total.saturating_add(run.price_per_hour)
        });
    let actual = run_cost_within(run, machines, window.since, window.until);

    RunSpend {
        run_id: run.run_id.clone(),
        app: run.app.clone(),
        name: run.name.clone(),
        class: run.class.clone(),
        provider: run.provider,
        state: run_state(run, machines, window.until),
        created_at: Timestamp(run.created_at),
        ended_at: run_ended_at(run, machines, window.until).map(Timestamp),
        accrued_usd: Dollars(accrued),
        per_hour_usd: Dollars(per_hour),
        actual_accrued_usd: actual.map(|(accrued, _)| Dollars(accrued)),
        actual_per_hour_usd: actual.map(|(_, per_hour)| Dollars(per_hour)),
    }
}

/// Returns when the run was released, or `None` while it is not: the later of its own end
/// and the moment each of its machines was confirmed gone
#[must_use]
pub fn run_ended_at(
    run: &RunRecord,
    machines: &[MachineEntry<'_>],
    now: UnixMillis,
) -> Option<UnixMillis> {
    if run_state(run, machines, now) != RunState::Released {
        return None;
    }
    let ended = match run.ended {
        Some(RunEnd::Requested { at } | RunEnd::SpendCap { at }) => at.min(run.deadline_at),
        None => run.deadline_at,
    };

    Some(
        machines
            .iter()
            .filter_map(MachineEntry::released_at)
            .fold(ended, UnixMillis::max),
    )
}

/// An indexed run whose object gave no answer
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UnansweredRun {
    /// The run
    pub run_id: RunId,
    /// The app that created it
    pub app: AppName,
    /// Its display name
    pub name: RunName,
    /// Its machine class
    pub class: ClassName,
    /// Its class's provider
    pub provider: ProviderName,
    /// When it was created
    pub created_at: Timestamp,
    /// Why it gave no answer
    pub error: String,
}

/// One provider's runs within the window
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProviderSpend {
    /// The provider
    pub provider: ProviderName,
    /// What the answered runs' machines were billed within the window
    pub accrued_usd: Dollars,
    /// What the answered runs' machines that may still exist cost per hour now
    pub per_hour_usd: Dollars,
    /// What the answered AWS Spot runs' machines actually cost within the window; absent
    /// for other providers and when any answered run's actual cost is unknown
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_accrued_usd: Option<Dollars>,
    /// What the answered AWS Spot runs' machines that may still exist actually cost per
    /// hour now; absent with `actual_accrued_usd`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_per_hour_usd: Option<Dollars>,
    /// How many runs answered
    pub runs: usize,
    /// How many runs gave no answer
    pub unanswered: usize,
    /// Whether every run answered, so the totals are the whole of the indexed spend
    pub complete: bool,
}

/// The operator's spend report: every indexed run that may have had a machine in the window
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SpendReport {
    /// The window's start
    pub since: Timestamp,
    /// The window's end, the moment the report was made
    pub until: Timestamp,
    /// Whether every run answered
    pub complete: bool,
    /// Totals per provider that had a run in the window
    pub providers: Vec<ProviderSpend>,
    /// Each run that answered, oldest first
    pub runs: Vec<RunSpend>,
    /// Each run that gave no answer, oldest first
    pub unanswered: Vec<UnansweredRun>,
}

impl AsRef<Self> for RunSpend {
    fn as_ref(&self) -> &Self {
        self
    }
}

impl UnansweredRun {
    /// Lists an indexed run whose object gave no answer, with why
    #[must_use]
    pub fn of(entry: IndexEntry, error: String) -> Self {
        let run = entry.run;
        Self {
            run_id: run.run_id,
            app: run.app,
            name: run.name,
            class: run.class,
            provider: run.provider,
            created_at: Timestamp(run.created_at),
            error,
        }
    }
}

/// What asking one run object gave: its spend for the spend report, or its summary for the
/// runs report
#[derive(Clone, Debug)]
pub enum RunAnswer<T = RunSpend> {
    /// It answered
    Answered(T),
    /// It failed, timed out, or had no run
    Unanswered(String),
}

/// Returns each run the answers found released that the index does not yet mark released,
/// with when it was released, so later listings can skip it
#[must_use]
pub fn newly_released<T: AsRef<RunSpend>>(
    answers: &[(IndexEntry, RunAnswer<T>)],
) -> Vec<(RunId, UnixMillis)> {
    answers
        .iter()
        .filter(|(entry, _)| entry.ended_at.is_none())
        .filter_map(|(entry, answer)| match answer {
            RunAnswer::Answered(answered) => answered
                .as_ref()
                .ended_at
                .map(|at| (entry.run.run_id.clone(), at.0)),
            RunAnswer::Unanswered(_) => None,
        })
        .collect()
}

/// Adds two amounts that are each known, or gives `None` if either is not
fn add_known(total: Option<Dollars>, more: Option<Dollars>) -> Option<Dollars> {
    Some(Dollars(total?.0.saturating_add(more?.0)))
}

impl SpendReport {
    /// Adds up each indexed run's answer per provider
    #[must_use]
    pub fn build(window: SpendWindow, answers: Vec<(IndexEntry, RunAnswer)>) -> Self {
        let mut providers: BTreeMap<ProviderName, ProviderSpend> = BTreeMap::new();
        let mut runs = Vec::new();
        let mut unanswered = Vec::new();
        for (entry, answer) in answers {
            let total = providers
                .entry(entry.run.provider)
                .or_insert_with(|| ProviderSpend {
                    provider: entry.run.provider,
                    accrued_usd: Dollars(MicroUsd::ZERO),
                    per_hour_usd: Dollars(MicroUsd::ZERO),
                    actual_accrued_usd: (entry.run.provider == ProviderName::Aws)
                        .then_some(Dollars(MicroUsd::ZERO)),
                    actual_per_hour_usd: (entry.run.provider == ProviderName::Aws)
                        .then_some(Dollars(MicroUsd::ZERO)),
                    runs: 0,
                    unanswered: 0,
                    complete: true,
                });
            match answer {
                RunAnswer::Answered(spend) => {
                    total.accrued_usd =
                        Dollars(total.accrued_usd.0.saturating_add(spend.accrued_usd.0));
                    total.per_hour_usd =
                        Dollars(total.per_hour_usd.0.saturating_add(spend.per_hour_usd.0));
                    total.actual_accrued_usd =
                        add_known(total.actual_accrued_usd, spend.actual_accrued_usd);
                    total.actual_per_hour_usd =
                        add_known(total.actual_per_hour_usd, spend.actual_per_hour_usd);
                    total.runs += 1;
                    runs.push(spend);
                }
                RunAnswer::Unanswered(error) => {
                    total.unanswered += 1;
                    total.complete = false;
                    unanswered.push(UnansweredRun::of(entry, error));
                }
            }
        }
        runs.sort_by(|left, right| {
            (left.created_at, &left.run_id).cmp(&(right.created_at, &right.run_id))
        });
        unanswered.sort_by(|left, right| {
            (left.created_at, &left.run_id).cmp(&(right.created_at, &right.run_id))
        });

        Self {
            since: Timestamp(window.since),
            until: Timestamp(window.until),
            complete: unanswered.is_empty(),
            providers: providers.into_values().collect(),
            runs,
            unanswered,
        }
    }
}

#[cfg(test)]
mod tests {
    use cloudlease_core::time::UnixMillis;

    use super::{IndexEntry, IndexedRun, RunAnswer, RunSpend, SpendReport, SpendWindow};
    use crate::{
        ids::{AppName, ClassName, RunName},
        money::{Dollars, MicroUsd},
        provider::ProviderName,
        time::Timestamp,
        wire::RunState,
    };

    fn at(millis: u64) -> UnixMillis {
        UnixMillis::new(millis).unwrap()
    }

    fn entry(request: u128, provider: ProviderName, ended_at: Option<u64>) -> IndexEntry {
        let app = AppName::parse("homebased").unwrap();
        IndexEntry {
            run: IndexedRun {
                run_id: crate::ids::RunId::derive(
                    &app,
                    crate::ids::RequestId::parse(&uuid::Uuid::from_u128(request).to_string())
                        .unwrap(),
                ),
                app,
                name: RunName::parse("pool").unwrap(),
                class: ClassName::parse("small").unwrap(),
                provider,
                created_at: at(1_000 + u64::try_from(request).unwrap()),
                deadline_at: at(100_000),
            },
            ended_at: ended_at.map(at),
        }
    }

    fn answered(entry: &IndexEntry, accrued: u64, per_hour: u64) -> RunAnswer {
        answered_actual(entry, accrued, per_hour, None)
    }

    fn answered_actual(
        entry: &IndexEntry,
        accrued: u64,
        per_hour: u64,
        actual: Option<(u64, u64)>,
    ) -> RunAnswer {
        RunAnswer::Answered(RunSpend {
            run_id: entry.run.run_id.clone(),
            app: entry.run.app.clone(),
            name: entry.run.name.clone(),
            class: entry.run.class.clone(),
            provider: entry.run.provider,
            state: RunState::Open,
            created_at: Timestamp(entry.run.created_at),
            ended_at: None,
            accrued_usd: Dollars(MicroUsd::new(accrued)),
            per_hour_usd: Dollars(MicroUsd::new(per_hour)),
            actual_accrued_usd: actual.map(|(accrued, _)| Dollars(MicroUsd::new(accrued))),
            actual_per_hour_usd: actual.map(|(_, per_hour)| Dollars(MicroUsd::new(per_hour))),
        })
    }

    #[test]
    fn a_window_selects_runs_that_were_not_yet_released_at_its_start() {
        let window = SpendWindow::new(at(5_000), at(9_000)).unwrap();
        assert!(entry(1, ProviderName::Aws, None).may_have_lived_in(window));
        assert!(entry(1, ProviderName::Aws, Some(5_000)).may_have_lived_in(window));
        assert!(!entry(1, ProviderName::Aws, Some(4_999)).may_have_lived_in(window));
        assert!(!entry(9_000, ProviderName::Aws, None).may_have_lived_in(window));
        assert!(SpendWindow::new(at(2), at(1)).is_err());
    }

    #[test]
    fn a_report_totals_answers_per_provider_and_never_counts_a_silent_run() {
        let window = SpendWindow::new(at(0), at(50_000)).unwrap();
        let first = entry(1, ProviderName::Aws, None);
        let second = entry(2, ProviderName::Aws, None);
        let silent = entry(3, ProviderName::Aws, None);
        let droplet = entry(4, ProviderName::DigitalOcean, Some(40_000));
        let answers = vec![
            (
                second.clone(),
                answered_actual(&second, 250_000, 0, Some((90_000, 0))),
            ),
            (
                first.clone(),
                answered_actual(&first, 1_000_000, 3_210_000, Some((400_000, 1_100_000))),
            ),
            (silent.clone(), RunAnswer::Unanswered("timed out".into())),
            (droplet.clone(), answered(&droplet, 10_000, 0)),
        ];

        let report = SpendReport::build(window, answers);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["complete"], false);
        assert_eq!(
            json["providers"],
            serde_json::json!([
                {
                    "provider": "digitalocean",
                    "accrued_usd": "0.010000",
                    "per_hour_usd": "0.000000",
                    "runs": 1,
                    "unanswered": 0,
                    "complete": true,
                },
                {
                    "provider": "aws",
                    "accrued_usd": "1.250000",
                    "per_hour_usd": "3.210000",
                    "actual_accrued_usd": "0.490000",
                    "actual_per_hour_usd": "1.100000",
                    "runs": 2,
                    "unanswered": 1,
                    "complete": false,
                },
            ])
        );
        let order: Vec<_> = report.runs.iter().map(|run| run.run_id.clone()).collect();
        assert_eq!(
            order,
            [first.run.run_id, second.run.run_id, droplet.run.run_id]
        );
        assert_eq!(report.unanswered[0].run_id, silent.run.run_id);
        assert_eq!(report.unanswered[0].error, "timed out");
    }

    #[test]
    fn a_provider_reports_no_actual_cost_when_any_answered_run_lacks_one() {
        let window = SpendWindow::new(at(0), at(50_000)).unwrap();
        let priced = entry(1, ProviderName::Aws, None);
        let unpriced = entry(2, ProviderName::Aws, None);
        let answers = vec![
            (
                priced.clone(),
                answered_actual(&priced, 1_000_000, 0, Some((400_000, 0))),
            ),
            (unpriced.clone(), answered(&unpriced, 250_000, 0)),
        ];

        let report = SpendReport::build(window, answers);
        let aws = &report.providers[0];
        assert_eq!(aws.accrued_usd, Dollars(MicroUsd::new(1_250_000)));
        assert_eq!(aws.actual_accrued_usd, None);
        assert_eq!(aws.actual_per_hour_usd, None);
        let json = serde_json::to_value(&report).unwrap();
        assert!(json["providers"][0].get("actual_accrued_usd").is_none());
        assert_eq!(json["runs"][0]["actual_accrued_usd"], "0.400000");
        assert!(json["runs"][1].get("actual_accrued_usd").is_none());
    }
}
