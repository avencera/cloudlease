//! Run and machine records, admission, release reasons and the wire views
//!
//! A run object stores one [`RunRecord`] and a [`MachineRecord`] per create request. A machine
//! goes through admission before any resource exists:
//!
//! ```text
//! Pending --permit granted--> Admitted (holding leased, then resources created)
//!         \--refused--------> deleted  (no lease, no resources; a retry decides afresh)
//! ```
//!
//! A pending record holds its generation and counts against `max_machines` while the run
//! object waits on the capacity gate, so two creates can never share a generation.
//!
//! An admitted machine's lifetime is the core [`Holding`]; this module adds what the contract
//! needs on top: who ended a lease and why, its last deadlines, its capacity permit, and the
//! spend of the run.

use std::{num::NonZeroU64, time::Duration};

use cloudlease_core::{
    capacity::PermitUnits,
    holding::{Holding, HoldingError, HoldingState, ReleaseReason as CoreReason, Slot},
    ids::{Generation, LeaseId, PermitId, ResourceId},
    lease::Lease,
    tags::ResourceKind,
    time::UnixMillis,
};
use serde::{Deserialize, Serialize};

use crate::{
    config::Heartbeat,
    cpu::CpuHistory,
    ids::{AppName, ClassName, Hostname, MachineId, RequestId, RunId, RunName},
    money::{BilledLife, Billing, Dollars, MicroUsd, Spend, TEARDOWN_RESERVE},
    provider::{MachineKind, ProviderName},
    spot::{ActualCost, AwsSpot, SpotBill, SpotPricing, machine_cost, run_cost},
    time::Timestamp,
    token::TokenHash,
    wire::{
        ApiError, AwsSpotView, CreateMachineRequest, CreateRunRequest, ErrorCode, LeaseState,
        LeaseView, ReleaseReason, ReleaseView, ReleasedBy, RunState, RunView,
    },
};

/// Why a run stopped taking machines before its deadline
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "reason")]
pub enum RunEnd {
    /// The client released it
    Requested {
        /// When
        at: UnixMillis,
    },
    /// Its machines spent the run's cap
    SpendCap {
        /// When
        at: UnixMillis,
    },
}

impl RunEnd {
    /// Returns how this end revokes each lease of the run that is still live
    ///
    /// A saved run end stands for the revoke of every lease, so the run object applies it
    /// again on every alarm and renew until no lease is left: a shutdown cut short by a
    /// failure partway resumes, and no lease of an ended run renews.
    #[must_use]
    pub const fn lease_end(self) -> LeaseEnd<'static> {
        match self {
            Self::Requested { .. } => LeaseEnd::Revoke {
                reason: ReleaseReason::RunReleased,
                by: ReleasedBy::Client,
            },
            Self::SpendCap { .. } => LeaseEnd::Revoke {
                reason: ReleaseReason::SpendCap,
                by: ReleasedBy::Cloudlease,
            },
        }
    }
}

/// One run and its lifecycle and measurement history
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RunRecord {
    /// The run
    pub run_id: RunId,
    /// The app that created it, the only one that may see it
    pub app: AppName,
    /// The create's idempotency key
    pub request_id: RequestId,
    /// Its display name
    pub name: RunName,
    /// Its machine class
    pub class: ClassName,
    /// The most live leases at once
    pub max_machines: u16,
    /// No lease outlives this
    pub deadline_at: UnixMillis,
    /// When it was created
    pub created_at: UnixMillis,
    /// The class's hourly price when the run was created
    pub price_per_hour: MicroUsd,
    /// The class's weight in the hourly spend gate when the run was created
    pub gate_units: PermitUnits,
    /// The class's provider when the run was created
    pub provider: ProviderName,
    /// How the class's provider billed when the run was created
    pub billing: Billing,
    /// What the run may spend, fixed at create
    pub spend_cap: MicroUsd,
    /// The heartbeat window and boot grace of the run's leases, from the config and the
    /// class at create
    pub heartbeat: Heartbeat,
    /// The cap the client asked for, if any, which a retried create must repeat
    #[serde(default)]
    pub requested_spend_cap_cents: Option<NonZeroU64>,
    /// Why it stopped taking machines early, if it did
    pub ended: Option<RunEnd>,
    /// Whether a failed provider create was already alerted on, so a client that keeps
    /// asking does not flood the topic
    #[serde(default)]
    pub create_failure_alerted: bool,
    /// Recent CPU checks submitted by the run’s machines
    #[serde(default, skip_serializing_if = "CpuHistory::is_empty")]
    pub cpu_checks: CpuHistory,
}

impl RunRecord {
    /// Reports whether a retried create names this run with the same body
    #[must_use]
    pub fn matches(&self, request: &CreateRunRequest) -> bool {
        self.request_id == request.request_id
            && self.name == request.name
            && self.class == request.class
            && self.max_machines == request.max_machines
            && self.deadline_at == request.deadline_at.0
            && self.requested_spend_cap_cents == request.spend_cap_cents
    }

    /// Reports whether the run takes new machines at `now`
    #[must_use]
    pub fn is_open(&self, now: UnixMillis) -> bool {
        self.ended.is_none() && now < self.deadline_at
    }

    /// Reports whether the run was stopped by its spend cap
    #[must_use]
    pub const fn hit_spend_cap(&self) -> bool {
        matches!(self.ended, Some(RunEnd::SpendCap { .. }))
    }
}

/// How a lease ended, with the deadline it had then
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Release {
    /// Why
    pub reason: ReleaseReason,
    /// Who
    pub by: ReleasedBy,
    /// When
    pub at: UnixMillis,
    /// The heartbeat deadline the lease had when it ended, which the view keeps showing
    pub heartbeat_deadline_at: UnixMillis,
}

/// What an admitted machine holds beyond its core holding
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Admitted {
    /// The hash of the lease token written into the machine's boot data
    pub token_hash: TokenHash,
    /// When the lease started, before any provider call
    pub created_at: UnixMillis,
    /// When the lease ends whatever happens
    pub hard_deadline_at: UnixMillis,
    /// The hourly spend gate permit the machine holds until its resources are gone, or until
    /// the provider refuses its create for stock
    pub permit: PermitId,
    /// Whether the permit was returned to the gate
    pub permit_returned: bool,
    /// How the lease ended, once it has
    pub release: Option<Release>,
    /// Whether the provider refused the machine's first create for lack of stock, so nothing
    /// of it existed or was billed and it adds nothing to the run's spend
    #[serde(default)]
    pub out_of_stock: bool,
    /// An AWS Spot machine's region, pool and price, recorded just before its launch; absent
    /// for other providers and for machines launched before cloudlease tracked it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aws_spot: Option<Box<AwsSpot>>,
    /// When the machine first renewed its lease, measuring VM boot-to-heartbeat time;
    /// absent before the first renew and for older stored records
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_renewed_at: Option<UnixMillis>,
}

impl Admitted {
    /// Returns until when the machine, once idle, may stay without adding to its bill, or
    /// `None` when holding it gains nothing
    ///
    /// The provider's billing starts within the run's boot grace of the lease's creation: a
    /// lease whose machine has not renewed by then is deleted, and a machine renews only once
    /// its server runs.
    #[must_use]
    pub fn idle_hold_until(&self, run: &RunRecord, now: UnixMillis) -> Option<UnixMillis> {
        run.provider.paid_time()?.idle_hold_until(
            self.created_at,
            run.heartbeat.boot_grace(),
            self.hard_deadline_at,
            now,
        )
    }

    /// Reports whether the machine's gate permit is due back to the gate
    ///
    /// A stock refusal is the provider's answer that nothing was created, so its permit is due
    /// at once; any other machine's permit waits until its holding confirms every resource
    /// gone, which for a create of unknown outcome includes the tag search's settle window.
    #[must_use]
    pub fn permit_due(&self, holding: &Holding<MachineKind>) -> bool {
        !self.permit_returned && (self.out_of_stock || holding.is_released())
    }
}

/// Where a create request is in admission
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "admission")]
pub enum Admission {
    /// The request holds its generation while the run object asks the gate for a permit
    Pending {
        /// When the request was first handled
        since: UnixMillis,
    },
    /// The machine has a lease and a holding
    Admitted(Admitted),
}

/// One create request of a run
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MachineRecord {
    /// The generation it was given, unique within the run
    pub generation: Generation,
    /// The create's idempotency key
    pub request_id: RequestId,
    /// The machine's hostname
    pub hostname: Hostname,
    /// The SHA-256 of the request body, to tell a retry from a conflicting reuse of its key
    pub request_digest: TokenHash,
    /// Where it is in admission
    pub admission: Admission,
}

impl MachineRecord {
    /// Starts admission for a new request
    #[must_use]
    pub fn pending(
        generation: Generation,
        request: &CreateMachineRequest,
        now: UnixMillis,
    ) -> Self {
        Self {
            generation,
            request_id: request.request_id,
            hostname: request.hostname.clone(),
            request_digest: request_digest(request),
            admission: Admission::Pending { since: now },
        }
    }

    /// Reports whether a retried request has the same body
    #[must_use]
    pub fn matches(&self, request: &CreateMachineRequest) -> bool {
        self.request_id == request.request_id
            && self.request_digest.matches(&request_digest(request))
    }

    /// Returns the admitted part, if the machine was admitted
    #[must_use]
    pub const fn admitted(&self) -> Option<&Admitted> {
        match &self.admission {
            Admission::Admitted(admitted) => Some(admitted),
            _ => None,
        }
    }

    /// Returns the machine's lease ID in `run`
    #[must_use]
    pub fn machine_id(&self, run: &RunId) -> MachineId {
        MachineId {
            run: run.clone(),
            generation: self.generation,
        }
    }
}

fn request_digest(request: &CreateMachineRequest) -> TokenHash {
    // serializing the parsed request gives one spelling per body, whatever the client's
    // whitespace or key order
    TokenHash::of(&serde_json::to_string(request).unwrap_or_default())
}

/// One create request with its holding, when it has one
#[derive(Clone, Copy, Debug)]
pub struct MachineEntry<'a> {
    /// The request
    pub record: &'a MachineRecord,
    /// Its holding, present once admitted
    pub holding: Option<&'a Holding<MachineKind>>,
}

impl MachineEntry<'_> {
    /// Reports whether the machine may hold resources or still become a lease, so it counts
    /// against `max_machines`
    #[must_use]
    pub fn is_live(&self) -> bool {
        match &self.record.admission {
            Admission::Pending { .. } => true,
            Admission::Admitted(_) => !self.holding.is_some_and(Holding::is_released),
        }
    }

    /// Reports whether the machine takes one of the run's `max_machines`
    ///
    /// A create refused for stock left no machine, so it frees its slot at once, though its
    /// holding stays live while it waits out the provider's tag search.
    #[must_use]
    pub fn takes_a_slot(&self) -> bool {
        let refused = self
            .record
            .admitted()
            .is_some_and(|admitted| admitted.out_of_stock);

        self.is_live() && !refused
    }

    /// Returns when every resource of the machine was confirmed gone, once it was admitted
    /// and released
    #[must_use]
    pub fn released_at(&self) -> Option<UnixMillis> {
        match self.holding.map(Holding::state) {
            Some(HoldingState::Released { at, .. }) => Some(*at),
            _ => None,
        }
    }

    /// Returns the machine's billed life, or `None` when no resource of it was billed
    #[must_use]
    pub fn billed_life(&self) -> Option<BilledLife> {
        let admitted = self
            .record
            .admitted()
            .filter(|admitted| !admitted.out_of_stock)?;
        Some(BilledLife {
            from: admitted.created_at,
            gone_at: self.released_at(),
        })
    }
}

/// Adds up a run's spend from its machines
#[must_use]
pub fn run_spend(run: &RunRecord, machines: &[MachineEntry<'_>], now: UnixMillis) -> Spend {
    Spend::of(
        run.billing,
        run.price_per_hour,
        machines.iter().filter_map(MachineEntry::billed_life),
        now,
    )
}

/// Returns what the run has committed to spend: its machines' accrued spend, plus the minimum
/// charge of each create still pending, which may become a machine at any moment
fn committed(
    run: &RunRecord,
    machines: &[MachineEntry<'_>],
    now: UnixMillis,
) -> Result<MicroUsd, ApiError> {
    let minimum = run.billing.minimum(run.price_per_hour);
    let mut pending = machines
        .iter()
        .filter(|machine| matches!(machine.record.admission, Admission::Pending { .. }));

    pending.try_fold(run_spend(run, machines, now).accrued, |total, _| {
        reserve(total, minimum)
    })
}

// a saturated sum can appear to fit a cap of exactly u64::MAX
fn reserve(total: MicroUsd, extra: MicroUsd) -> Result<MicroUsd, ApiError> {
    total
        .micros()
        .checked_add(extra.micros())
        .map(MicroUsd::new)
        .ok_or_else(|| {
            ApiError::new(
                ErrorCode::SpendCapReached,
                "the reservation exceeds the largest run spend cap",
            )
        })
}

fn spend_cap_reached(run: &RunRecord, committed: MicroUsd) -> ApiError {
    ApiError::new(
        ErrorCode::SpendCapReached,
        format!(
            "the run has spent or committed {committed} of its {} cap",
            run.spend_cap
        ),
    )
}

fn run_ended() -> ApiError {
    ApiError::new(ErrorCode::RunEnded, "the run takes no new machines")
}

/// Decides whether the run takes one more create request at `now`
///
/// The run must be open, below `max_machines`, and able to pay one more machine's minimum on
/// top of what it has committed without passing its spend cap. The hourly cap is the gate's
/// to decide.
pub fn admit(
    run: &RunRecord,
    machines: &[MachineEntry<'_>],
    now: UnixMillis,
) -> Result<(), ApiError> {
    if !run.is_open(now) {
        return Err(run_ended());
    }

    let live = machines
        .iter()
        .filter(|machine| machine.takes_a_slot())
        .count();
    if live >= usize::from(run.max_machines) {
        return Err(ApiError::new(
            ErrorCode::RunFull,
            format!("the run already has {live} live machines"),
        ));
    }

    let after = reserve(
        committed(run, machines, now)?,
        run.billing.minimum(run.price_per_hour),
    )?;
    if after > run.spend_cap {
        return Err(spend_cap_reached(run, after));
    }

    Ok(())
}

/// Refuses a create whose machine could not boot and then work for `min_runtime` before its
/// run stops it, so no capacity is bought for work that cannot finish
///
/// The machine needs the run's boot grace plus `min_runtime` before its lease's hard
/// deadline: the run's deadline, or `max_lifetime` from now. The run must also be able to pay
/// for that window and the machine's [`TEARDOWN_RESERVE`] on top of what it has committed,
/// with every live machine's bill extended to the window's end, so its spend cap does not
/// stop the machine first. Both only shrink as the run goes on, so a refusal holds for every later
/// create of the same need.
pub fn check_runtime(
    run: &RunRecord,
    machines: &[MachineEntry<'_>],
    max_lifetime: Duration,
    min_runtime: Duration,
    now: UnixMillis,
) -> Result<(), ApiError> {
    let boot_grace = run.heartbeat.boot_grace();
    let window = boot_grace.saturating_add(min_runtime);
    let hard_deadline = run.deadline_at.min(now.saturating_add(max_lifetime));
    if now.saturating_add(window) > hard_deadline {
        let left = hard_deadline.as_millis().saturating_sub(now.as_millis()) / 60_000;
        return Err(ApiError::new(
            ErrorCode::RunEnded,
            format!(
                "a machine needs {} minutes to boot and {} to work, but its lease could last \
                 only {left} more minutes",
                boot_grace.as_secs() / 60,
                min_runtime.as_secs().div_ceil(60),
            ),
        ));
    }

    let until = now.saturating_add(window);
    let price = run.price_per_hour;
    // a live machine has paid up to now in what the run committed, so only the bill it adds
    // by `until` counts: whole hours already started cost nothing more
    let (live, more) = machines
        .iter()
        .filter_map(MachineEntry::billed_life)
        .filter(|life| life.gone_at.is_none())
        .fold((0_usize, MicroUsd::ZERO), |(live, more), life| {
            let added = run
                .billing
                .billed(price, life.from, until)
                .saturating_sub(run.billing.billed(price, life.from, now));
            (live + 1, more.saturating_add(added))
        });
    let new = run
        .billing
        .billed(price, now, until.saturating_add(TEARDOWN_RESERVE));
    let projected = reserve(reserve(committed(run, machines, now)?, more)?, new)?;
    if projected > run.spend_cap {
        return Err(ApiError::new(
            ErrorCode::SpendCapReached,
            format!(
                "the run's {} cap cannot pay for {live} live machines and a new one to boot, \
                 work {} minutes and be torn down: that would bring it to {projected}",
                run.spend_cap,
                min_runtime.as_secs().div_ceil(60),
            ),
        ));
    }

    Ok(())
}

/// Decides whether a pending create may start its lease at `now`, after the gate answered
///
/// The run may have ended or spent more meanwhile, and a resumed request was never checked
/// against the spend it now joins. `machines` includes the pending request itself.
pub fn confirm(
    run: &RunRecord,
    machines: &[MachineEntry<'_>],
    now: UnixMillis,
) -> Result<(), ApiError> {
    if !run.is_open(now) {
        return Err(run_ended());
    }

    let committed = committed(run, machines, now)?;
    if committed > run.spend_cap {
        return Err(spend_cap_reached(run, committed));
    }

    Ok(())
}

/// Reports where the run is in its life
#[must_use]
pub fn run_state(run: &RunRecord, machines: &[MachineEntry<'_>], now: UnixMillis) -> RunState {
    if run.is_open(now) {
        return RunState::Open;
    }
    if machines.iter().any(MachineEntry::is_live) {
        return RunState::Releasing;
    }

    RunState::Released
}

/// How often a run object checks that each leased machine on a provider that
/// [reclaims machines](ProviderName::reclaims_machines) still exists
pub const PRESENCE_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// How long after a lease starts its machine is first checked
///
/// EC2 reads are eventually consistent: a describe sent just after `CreateFleet` may not
/// find the new instance yet, which must not read as an interruption.
pub const PRESENCE_GRACE: Duration = Duration::from_secs(2 * 60);

/// Returns the machine resource a presence check reads, when one is due: the lease is live
/// on a provider that reclaims machines, past [`PRESENCE_GRACE`], and its machine was
/// created
#[must_use]
pub fn presence_target<'a>(
    run: &RunRecord,
    admitted: &Admitted,
    holding: &'a Holding<MachineKind>,
    now: UnixMillis,
) -> Option<(MachineKind, &'a ResourceId)> {
    let checked = run.provider.reclaims_machines()
        && holding.is_live(now)
        && now >= admitted.created_at.saturating_add(PRESENCE_GRACE);
    if !checked {
        return None;
    }

    <MachineKind as ResourceKind>::ALL
        .iter()
        .filter(|kind| kind.is_machine())
        .find_map(|kind| holding.created(*kind).map(|id| (*kind, id)))
}

/// Returns when the run object next checks the presence of a live lease's machine, if any
/// lease of the run is watched
#[must_use]
pub fn presence_wake(
    run: &RunRecord,
    machines: &[MachineEntry<'_>],
    now: UnixMillis,
) -> Option<UnixMillis> {
    if !run.provider.reclaims_machines() {
        return None;
    }

    machines
        .iter()
        .filter_map(|entry| {
            entry.holding.filter(|holding| holding.is_live(now))?;
            let admitted = entry.record.admitted()?;
            // a create still in flight has no ID to read yet, so a later wake checks it
            let first = admitted.created_at.saturating_add(PRESENCE_GRACE);

            Some(next_presence_check(first, now))
        })
        .min()
}

/// Returns `first` while it is ahead, and then the first whole [`PRESENCE_CHECK_INTERVAL`]
/// since the Unix epoch after `now`
///
/// The grid is shared and fixed. Shared, because a pass checks every watched machine of the
/// run, so machines created a few seconds apart must not each add a pass of their own.
/// Fixed rather than counted from `now`, because every renew rearms the run object: counted
/// from `now`, a run whose other machines renew every 30 seconds would push the check of an
/// interrupted machine back until its heartbeat lapsed.
fn next_presence_check(first: UnixMillis, now: UnixMillis) -> UnixMillis {
    if now < first {
        return first;
    }

    let interval = PRESENCE_CHECK_INTERVAL.as_secs() * 1_000;
    let next = (now.as_millis() / interval + 1) * interval;

    UnixMillis::new(next).unwrap_or(now)
}

/// How a lease is being ended
#[derive(Clone, Copy, Debug)]
pub enum LeaseEnd<'a> {
    /// The client or the machine released it while live
    Release {
        /// The lease being released
        lease_id: &'a LeaseId,
        /// Why
        reason: ReleaseReason,
        /// Who
        by: ReleasedBy,
    },
    /// cloudlease or the client ended it for a run-wide reason, live or not
    Revoke {
        /// Why
        reason: ReleaseReason,
        /// Who
        by: ReleasedBy,
    },
    /// It passed its heartbeat or hard deadline
    Expire,
    /// The provider had no stock for the machine's first resource, so nothing was created;
    /// recorded as a failed create
    OutOfStock,
}

/// Ends a leased holding and records why, or returns `None` when there is nothing to end:
/// the lease already ended, or for [`LeaseEnd::Expire`], it has not expired
///
/// [`LeaseEnd::OutOfStock`] on a lease that already ended, such as one the client released
/// while its create waited on the provider, keeps that ending and only records that
/// nothing was created.
///
/// Every lease ending goes through here, so the record always says who ended it and why,
/// with the heartbeat deadline it had.
pub fn end_lease(
    holding: &Holding<MachineKind>,
    admitted: &Admitted,
    end: LeaseEnd<'_>,
    now: UnixMillis,
) -> Result<Option<(Holding<MachineKind>, Admitted)>, HoldingError> {
    let out_of_stock = matches!(end, LeaseEnd::OutOfStock);
    let Some(lease) = holding.lease() else {
        if !out_of_stock || admitted.out_of_stock {
            return Ok(None);
        }
        let refused = Admitted {
            out_of_stock: true,
            ..admitted.clone()
        };
        return Ok(Some((holding.clone(), refused)));
    };

    let (ended, reason, by) = match end {
        LeaseEnd::Release {
            lease_id,
            reason,
            by,
        } => (holding.release(lease_id, now)?, reason, by),
        LeaseEnd::Revoke { reason, by } => (holding.revoke(now), reason, by),
        LeaseEnd::OutOfStock => (
            holding.revoke(now),
            ReleaseReason::CreateFailed,
            ReleasedBy::Cloudlease,
        ),
        LeaseEnd::Expire => {
            let Some(ended) = holding.expire(now) else {
                return Ok(None);
            };
            let reason = match ended.state() {
                HoldingState::Releasing {
                    reason: CoreReason::HardDeadline,
                    ..
                }
                | HoldingState::Released {
                    reason: CoreReason::HardDeadline,
                    ..
                } => ReleaseReason::HardDeadline,
                _ => ReleaseReason::HeartbeatLapsed,
            };
            (ended, reason, ReleasedBy::Cloudlease)
        }
    };

    let release = Release {
        reason,
        by,
        at: now,
        heartbeat_deadline_at: lease.heartbeat_due_at(),
    };

    Ok(Some((
        ended,
        Admitted {
            release: Some(release),
            out_of_stock: admitted.out_of_stock || out_of_stock,
            ..admitted.clone()
        },
    )))
}

/// Builds a lease's view from its record and holding
#[must_use]
pub fn lease_view(
    run: &RunRecord,
    record: &MachineRecord,
    admitted: &Admitted,
    holding: &Holding<MachineKind>,
    now: UnixMillis,
) -> LeaseView {
    let (state, heartbeat_deadline_at, gone_at) = match holding.state() {
        HoldingState::Leased { lease, slots } => (
            leased_state(
                lease,
                slots
                    .iter()
                    .find(|(kind, _)| kind.is_machine())
                    .map(|(_, slot)| slot),
            ),
            lease.heartbeat_due_at(),
            None,
        ),
        HoldingState::Releasing { .. } => (
            LeaseState::Releasing,
            last_heartbeat_deadline(admitted),
            None,
        ),
        HoldingState::Released { at, .. } => (
            LeaseState::Released,
            last_heartbeat_deadline(admitted),
            Some(Timestamp(*at)),
        ),
    };

    LeaseView {
        lease_id: record.machine_id(&run.run_id),
        run_id: run.run_id.clone(),
        request_id: record.request_id,
        hostname: record.hostname.clone(),
        state,
        created_at: Timestamp(admitted.created_at),
        hard_deadline_at: Timestamp(admitted.hard_deadline_at),
        heartbeat_deadline_at: Timestamp(heartbeat_deadline_at),
        release: admitted
            .release
            .map(|release| ReleaseView {
                reason: release.reason,
                by: release.by,
                at: Timestamp(release.at),
                out_of_stock: false,
            })
            .or_else(|| fallback_release(holding))
            .map(|view| ReleaseView {
                out_of_stock: admitted.out_of_stock,
                ..view
            }),
        gone_at,
        spot: spot_view(admitted, gone_at.map(|gone_at| gone_at.0), now),
    }
}

fn spot_view(
    admitted: &Admitted,
    gone_at: Option<UnixMillis>,
    now: UnixMillis,
) -> Option<AwsSpotView> {
    let spot = admitted.aws_spot.as_ref()?;
    let placement = spot.placement.as_ref()?;
    let bill = SpotBill::of(admitted, gone_at);

    Some(AwsSpotView {
        instance_type: placement.instance_type.as_str().to_owned(),
        availability_zone: placement.availability_zone.as_str().to_owned(),
        spot_price_per_hour_usd: bill.and_then(|bill| bill.spot_price(now)).map(Dollars),
        overhead_per_hour_usd: Dollars(spot.overhead_per_hour),
        actual_cost_usd: machine_cost(admitted, gone_at, now).map(|cost| Dollars(cost.amount())),
        finalized: matches!(spot.pricing, SpotPricing::Finalized { .. }),
    })
}

fn leased_state(lease: &Lease, machine: Option<&Slot>) -> LeaseState {
    // a machine whose create response was lost still boots and renews, so a renew proves it
    // exists as well as a recorded ID does
    let created = matches!(machine, Some(Slot::Created { .. }));
    if created || lease.last_sequence() > 0 {
        return LeaseState::Running;
    }

    LeaseState::Provisioning
}

fn last_heartbeat_deadline(admitted: &Admitted) -> UnixMillis {
    admitted
        .release
        .map_or(admitted.hard_deadline_at, |release| {
            release.heartbeat_deadline_at
        })
}

/// The release of a lease that ended without passing through [`end_lease`], which only a
/// cleanup pass racing a request can cause; it names cloudlease and the core's reason
fn fallback_release(holding: &Holding<MachineKind>) -> Option<ReleaseView> {
    let (reason, at) = match holding.state() {
        HoldingState::Leased { .. } => return None,
        HoldingState::Releasing { reason, since, .. } => (*reason, *since),
        HoldingState::Released { reason, at } => (*reason, *at),
    };
    let reason = match reason {
        CoreReason::HeartbeatMissed => ReleaseReason::HeartbeatLapsed,
        CoreReason::HardDeadline => ReleaseReason::HardDeadline,
        CoreReason::Released => ReleaseReason::Requested,
        CoreReason::Revoked => ReleaseReason::RunReleased,
    };

    Some(ReleaseView {
        reason,
        by: ReleasedBy::Cloudlease,
        at: Timestamp(at),
        out_of_stock: false,
    })
}

/// Builds a run's view with every admitted machine
#[must_use]
pub fn run_view(run: &RunRecord, machines: &[MachineEntry<'_>], now: UnixMillis) -> RunView {
    let leases = machines
        .iter()
        .filter_map(|machine| {
            let admitted = machine.record.admitted()?;
            let holding = machine.holding?;
            Some(lease_view(run, machine.record, admitted, holding, now))
        })
        .collect();
    let actual = run_cost(run, machines, now);

    RunView {
        run_id: run.run_id.clone(),
        name: run.name.clone(),
        class: run.class.clone(),
        max_machines: run.max_machines,
        deadline_at: Timestamp(run.deadline_at),
        state: run_state(run, machines, now),
        created_at: Timestamp(run.created_at),
        accrued_usd: Dollars(run_spend(run, machines, now).accrued),
        actual_cost_usd: actual.map(|cost| Dollars(cost.amount())),
        actual_cost_final: actual.map(ActualCost::is_final),
        machines: leases,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        Admission, Admitted, LeaseEnd, MachineEntry, MachineRecord, RunEnd, RunRecord, admit,
        check_runtime, confirm, end_lease, lease_view, presence_wake, run_spend, run_state,
        run_view,
    };
    use crate::{
        boot::{BootPayload, Prepare},
        config::Heartbeat,
        ids::{AppName, ClassName, Hostname, MachineId, RequestId, RunId, RunName},
        money::{Billing, Dollars, MicroUsd},
        provider::{MachineKind, ProviderName},
        spend::{SpendWindow, run_spend_within},
        spot::{AwsSpot, SpotPlacement, SpotPrice, SpotPricing, run_cost_within},
        token::TokenHash,
        wire::{CreateMachineRequest, ErrorCode, LeaseState, ReleaseReason, ReleasedBy, RunState},
    };
    use cloudlease_core::{
        capacity::PermitUnits,
        holding::Holding,
        ids::{Generation, PermitId, ResourceId},
        lease::{Lease, LeasePolicy},
        time::UnixMillis,
    };
    use cloudlease_provider::aws::{AvailabilityZone, AwsRegion, InstanceType};

    const MINUTE: u64 = 60_000;

    fn at(millis: u64) -> UnixMillis {
        UnixMillis::new(millis).unwrap()
    }

    fn run() -> RunRecord {
        let app = AppName::parse("homebased").unwrap();
        let request_id = RequestId::parse("0193a2b4-1c2d-7e3f-8a9b-0c1d2e3f4a5b").unwrap();
        RunRecord {
            run_id: RunId::derive(&app, request_id),
            app,
            request_id,
            name: RunName::parse("afv").unwrap(),
            class: ClassName::parse("do-c16").unwrap(),
            max_machines: 2,
            deadline_at: at(600 * MINUTE),
            created_at: at(0),
            // a cent a second, so a minute costs $0.60
            price_per_hour: MicroUsd::parse_dollars("36").unwrap(),
            gate_units: PermitUnits::new(3_600).unwrap(),
            provider: ProviderName::DigitalOcean,
            billing: Billing::DIGITALOCEAN,
            spend_cap: MicroUsd::parse_dollars("2").unwrap(),
            heartbeat: Heartbeat::default(),
            requested_spend_cap_cents: None,
            ended: None,
            create_failure_alerted: false,
            cpu_checks: Default::default(),
        }
    }

    fn request(slot: &str) -> CreateMachineRequest {
        CreateMachineRequest {
            request_id: RequestId::parse(slot).unwrap(),
            hostname: Hostname::parse("afv-1").unwrap(),
            boot: BootPayload {
                prepare: Prepare::default(),
                files: Vec::new(),
                run: vec![vec!["true".to_owned()]],
            },
            min_runtime_secs: None,
        }
    }

    fn policy() -> LeasePolicy {
        LeasePolicy::new(Duration::from_secs(600), Duration::from_secs(12 * 3600))
            .unwrap()
            .with_boot_grace(Duration::from_secs(900))
            .unwrap()
    }

    fn admitted_machine(
        generation: u64,
        started: UnixMillis,
    ) -> (MachineRecord, Admitted, Holding<MachineKind>) {
        let run = run();
        let record = MachineRecord::pending(
            Generation::new(generation).unwrap(),
            &request("0193a2b4-1c2d-7e3f-8a9b-000000000001"),
            started,
        );
        let id = record.machine_id(&run.run_id).lease_id().unwrap();
        let lease = Lease::start(id, &policy(), started, Some(run.deadline_at)).unwrap();
        let admitted = Admitted {
            token_hash: TokenHash::of("cll_token"),
            created_at: started,
            hard_deadline_at: lease.hard_deadline(),
            permit: PermitId::parse("cap_1").unwrap(),
            permit_returned: false,
            release: None,
            out_of_stock: false,
            aws_spot: None,
            first_renewed_at: None,
        };
        let holding = Holding::leased(run.run_id.owner().unwrap(), record.generation, lease);
        let record = MachineRecord {
            admission: Admission::Admitted(admitted.clone()),
            ..record
        };
        (record, admitted, holding)
    }

    #[test]
    fn a_machine_that_cannot_boot_and_work_before_the_run_stops_it_is_refused() {
        // a cent a second: booting 8 minutes, working 1 and a 5 minute teardown cost $8.40
        let run = RunRecord {
            spend_cap: MicroUsd::parse_dollars("13").unwrap(),
            ..run()
        };
        let lifetime = Duration::from_secs(12 * 3600);
        let minute = Duration::from_secs(60);
        let check = |machines: &[MachineEntry<'_>], need: Duration, now: u64| {
            check_runtime(&run, machines, lifetime, need, at(now)).map_err(|error| error.code)
        };

        assert_eq!(check(&[], minute, 0), Ok(()));
        // the run's deadline at 600 minutes leaves 10, short of 8 to boot and 5 to work
        assert_eq!(
            check(&[], 5 * minute, 590 * MINUTE),
            Err(ErrorCode::RunEnded)
        );
        assert_eq!(check(&[], 2 * minute, 590 * MINUTE), Ok(()));
        // the class's own lifetime bounds the lease too
        assert_eq!(
            check_runtime(&run, &[], 10 * minute, 5 * minute, at(0)).map_err(|e| e.code),
            Err(ErrorCode::RunEnded)
        );

        // a live machine's $0.60 minimum grows by $4.80 to cover the same 9 minutes, so the
        // $13 cap cannot also carry the new machine's $8.40
        let (record, _, holding) = admitted_machine(1, at(0));
        let live = entries(&[(&record, Some(&holding))]);
        assert_eq!(check(&live, minute, 0), Err(ErrorCode::SpendCapReached));
        let roomy = RunRecord {
            spend_cap: MicroUsd::parse_dollars("15").unwrap(),
            ..run.clone()
        };
        assert_eq!(
            check_runtime(&roomy, &live, lifetime, minute, at(0)).map(drop),
            Ok(())
        );

        // an hour a live machine already started costs nothing more, so $2 covers its first
        // hour and a new machine's first hour while both stay inside them
        let hourly = RunRecord {
            price_per_hour: MicroUsd::parse_dollars("1").unwrap(),
            billing: Billing::PHOENIXNAP,
            spend_cap: MicroUsd::parse_dollars("2").unwrap(),
            ..run.clone()
        };
        let hourly_check = |need: Duration| {
            check_runtime(&hourly, &live, lifetime, need, at(5 * MINUTE)).map_err(|e| e.code)
        };
        assert_eq!(hourly_check(30 * minute), Ok(()));
        // working 50 minutes carries the live machine into its second hour
        assert_eq!(hourly_check(50 * minute), Err(ErrorCode::SpendCapReached));
    }

    #[test]
    fn presence_checks_share_a_fixed_minute_grid_whatever_wakes_the_run() {
        let aws = RunRecord {
            provider: ProviderName::Aws,
            ..run()
        };
        let (first, _, first_holding) = admitted_machine(1, at(0));
        let (second, _, second_holding) = admitted_machine(2, at(3_750));
        let one = entries(&[(&first, Some(&first_holding))]);
        let both = entries(&[
            (&first, Some(&first_holding)),
            (&second, Some(&second_holding)),
        ]);
        let wake = |machines: &[MachineEntry<'_>], now: u64| {
            presence_wake(&aws, machines, at(now)).unwrap()
        };

        // the first check waits out the grace for EC2's eventually consistent lists
        assert_eq!(wake(&one, 30_000), at(2 * MINUTE));
        // renews of other machines rearm the run between checks without moving the next one
        assert_eq!(wake(&one, 2 * MINUTE + 1), at(3 * MINUTE));
        assert_eq!(wake(&one, 2 * MINUTE + 30_000), at(3 * MINUTE));
        assert_eq!(wake(&one, 3 * MINUTE - 1), at(3 * MINUTE));
        // a pass at a check moves on to the next one
        assert_eq!(wake(&one, 3 * MINUTE), at(4 * MINUTE));
        // a machine created seconds later adds one wake at the end of its grace, and then
        // shares the minute grid, so one pass checks both
        assert_eq!(wake(&both, 2 * MINUTE), at(2 * MINUTE + 3_750));
        assert_eq!(wake(&both, 2 * MINUTE + 3_750), at(3 * MINUTE));
        assert_eq!(wake(&both, 3 * MINUTE), at(4 * MINUTE));

        // DigitalOcean never takes a droplet back, so its runs are not watched
        assert_eq!(presence_wake(&run(), &one, at(3 * MINUTE)), None);
    }

    #[test]
    fn a_retry_matches_only_the_same_body() {
        let first = request("0193a2b4-1c2d-7e3f-8a9b-000000000001");
        let record = MachineRecord::pending(Generation::FIRST, &first, at(0));

        assert!(record.matches(&first));
        let mut changed = first.clone();
        changed.boot.run.push(vec!["reboot".to_owned()]);
        assert!(!record.matches(&changed));
    }

    fn entries<'a>(
        list: &[(&'a MachineRecord, Option<&'a Holding<MachineKind>>)],
    ) -> Vec<MachineEntry<'a>> {
        list.iter()
            .map(|(record, holding)| MachineEntry {
                record,
                holding: *holding,
            })
            .collect()
    }

    #[test]
    fn admission_counts_pending_and_unreleased_machines_and_the_run_spend() {
        let run = run();
        let pending = MachineRecord::pending(
            Generation::new(9).unwrap(),
            &request("0193a2b4-1c2d-7e3f-8a9b-000000000009"),
            at(0),
        );
        let (record, _, holding) = admitted_machine(1, at(0));

        assert_eq!(admit(&run, &[], at(0)), Ok(()));
        let full = entries(&[(&pending, None), (&record, Some(&holding))]);
        assert_eq!(
            admit(&run, &full, at(0)).unwrap_err().code,
            ErrorCode::RunFull
        );

        // after 90 s the admitted machine has cost $0.90; one more minute fits under $2
        let one = entries(&[(&record, Some(&holding))]);
        assert_eq!(admit(&run, &one, at(90_000)), Ok(()));
        // after 150 s it has cost $1.50, and another machine's $0.60 minimum would pass $2
        assert_eq!(
            admit(&run, &one, at(150_000)).unwrap_err().code,
            ErrorCode::SpendCapReached
        );

        let ended = RunRecord {
            ended: Some(RunEnd::Requested { at: at(1) }),
            ..run.clone()
        };
        assert_eq!(
            admit(&ended, &[], at(2)).unwrap_err().code,
            ErrorCode::RunEnded
        );
        assert_eq!(
            admit(&run, &[], run.deadline_at).unwrap_err().code,
            ErrorCode::RunEnded
        );
        assert_eq!(run_state(&ended, &one, at(2)), RunState::Releasing);
        assert_eq!(run_state(&ended, &[], at(2)), RunState::Released);
        // the 91st second has started, and DigitalOcean bills it
        assert_eq!(run_spend(&run, &one, at(90_000)).accrued.micros(), 910_000);
    }

    #[test]
    fn reservations_fit_exactly_and_never_wrap_or_saturate() {
        let pending = MachineRecord::pending(
            Generation::FIRST,
            &request("0193a2b4-1c2d-7e3f-8a9b-000000000001"),
            at(0),
        );
        let one = entries(&[(&pending, None)]);
        let mut run = RunRecord {
            spend_cap: MicroUsd::new(1_200_000),
            ..run()
        };
        assert_eq!(admit(&run, &one, at(0)), Ok(()));
        run.spend_cap = MicroUsd::new(1_199_999);
        assert_eq!(
            admit(&run, &one, at(0)).unwrap_err().code,
            ErrorCode::SpendCapReached
        );

        run.spend_cap = MicroUsd::new(u64::MAX);
        run.price_per_hour = run.spend_cap;
        run.billing = Billing::PHOENIXNAP;
        assert_eq!(confirm(&run, &one, at(0)), Ok(()));
        assert_eq!(
            admit(&run, &one, at(0)).unwrap_err().code,
            ErrorCode::SpendCapReached
        );
    }

    #[test]
    fn pending_creates_reserve_their_minimum_against_the_spend_cap() {
        let run = RunRecord {
            max_machines: 8,
            ..run()
        };
        let pending = |generation: u64, slot: &str| {
            MachineRecord::pending(Generation::new(generation).unwrap(), &request(slot), at(0))
        };
        let first = pending(1, "0193a2b4-1c2d-7e3f-8a9b-000000000001");
        let second = pending(2, "0193a2b4-1c2d-7e3f-8a9b-000000000002");
        let third = pending(3, "0193a2b4-1c2d-7e3f-8a9b-000000000003");

        // three pending minimums of $0.60 fit under $2, a fourth does not
        let three = entries(&[(&first, None), (&second, None), (&third, None)]);
        assert_eq!(
            admit(&run, &three, at(0)).unwrap_err().code,
            ErrorCode::SpendCapReached
        );
        assert_eq!(confirm(&run, &three, at(0)), Ok(()));

        // a pending create that waited on the gate while an admitted machine ran is refused
        // once their spend together passes the cap: $1.50 run plus $0.60 pending
        let (record, _, holding) = admitted_machine(4, at(0));
        let late = entries(&[(&first, None), (&record, Some(&holding))]);
        assert_eq!(confirm(&run, &late, at(60_000)), Ok(()));
        assert_eq!(
            confirm(&run, &late, at(150_000)).unwrap_err().code,
            ErrorCode::SpendCapReached
        );

        let ended = RunRecord {
            ended: Some(RunEnd::Requested { at: at(1) }),
            ..run
        };
        assert_eq!(
            confirm(&ended, &three, at(2)).unwrap_err().code,
            ErrorCode::RunEnded
        );
    }

    #[test]
    fn every_lease_ending_records_who_ended_it_and_why() {
        let run = run();
        let (record, admitted, holding) = admitted_machine(1, at(0));
        let lease_id = record.machine_id(&run.run_id).lease_id().unwrap();

        // the machine renews once, then stops: the heartbeat lapses ten minutes later
        let renewed = holding.renew(&lease_id, at(MINUTE), &policy()).unwrap();
        assert_eq!(
            end_lease(&renewed, &admitted, LeaseEnd::Expire, at(2 * MINUTE)),
            Ok(None)
        );
        let (lapsed, lapsed_record) =
            end_lease(&renewed, &admitted, LeaseEnd::Expire, at(11 * MINUTE))
                .unwrap()
                .unwrap();
        let release = lapsed_record.release.unwrap();
        assert_eq!(
            (release.reason, release.by, release.heartbeat_deadline_at),
            (
                ReleaseReason::HeartbeatLapsed,
                ReleasedBy::Cloudlease,
                at(11 * MINUTE)
            )
        );
        // a lease that already ended is not ended twice
        assert_eq!(
            end_lease(
                &lapsed,
                &lapsed_record,
                LeaseEnd::Revoke {
                    reason: ReleaseReason::SpendCap,
                    by: ReleasedBy::Cloudlease
                },
                at(12 * MINUTE)
            ),
            Ok(None)
        );

        let (released, released_record) = end_lease(
            &holding,
            &admitted,
            LeaseEnd::Release {
                lease_id: &lease_id,
                reason: ReleaseReason::Idle,
                by: ReleasedBy::Machine,
            },
            at(MINUTE),
        )
        .unwrap()
        .unwrap();
        // a lease with no resources yet is released at once
        let view = lease_view(&run, &record, &released_record, &released, at(0));
        assert_eq!(view.state, LeaseState::Released);
        assert_eq!(view.release.unwrap().reason, ReleaseReason::Idle);
        assert_eq!(view.gone_at.unwrap().0, at(MINUTE));
        assert_eq!(view.heartbeat_deadline_at.0, at(15 * MINUTE));

        let past_run_deadline = end_lease(&holding, &admitted, LeaseEnd::Expire, run.deadline_at)
            .unwrap()
            .unwrap();
        assert_eq!(
            past_run_deadline.1.release.unwrap().reason,
            ReleaseReason::HardDeadline
        );
    }

    #[test]
    fn a_lease_runs_once_its_machine_exists_or_renews() {
        let run = run();
        let (record, admitted, holding) = admitted_machine(1, at(0));
        let view =
            |holding: &Holding<MachineKind>| lease_view(&run, &record, &admitted, holding, at(0));
        assert_eq!(view(&holding).state, LeaseState::Provisioning);
        assert_eq!(view(&holding).heartbeat_deadline_at.0, at(15 * MINUTE));
        assert_eq!(
            view(&holding).lease_id,
            MachineId {
                run: run.run_id.clone(),
                generation: Generation::FIRST
            }
        );

        let requested = holding.request(MachineKind::Droplet, at(1)).unwrap();
        assert_eq!(view(&requested).state, LeaseState::Provisioning);
        let created = requested
            .record_created(
                MachineKind::Droplet,
                ResourceId::parse("101").unwrap(),
                at(2),
            )
            .unwrap();
        assert_eq!(view(&created).state, LeaseState::Running);

        let lease_id = record.machine_id(&run.run_id).lease_id().unwrap();
        let renewed = requested.renew(&lease_id, at(MINUTE), &policy()).unwrap();
        assert_eq!(view(&renewed).state, LeaseState::Running);
        assert_eq!(view(&renewed).heartbeat_deadline_at.0, at(11 * MINUTE));

        let releasing = created.revoke(at(3));
        assert_eq!(view(&releasing).state, LeaseState::Releasing);
        // ended outside end_lease, the view still names a reason
        assert_eq!(view(&releasing).release.unwrap().by, ReleasedBy::Cloudlease);
    }

    #[test]
    fn a_machine_refused_for_lack_of_stock_adds_nothing_to_the_run_spend() {
        // phoenixNAP bills its first hour at once, so a refused create counted as a
        // machine would hold a whole hour of the run's cap
        let run = RunRecord {
            billing: Billing::PHOENIXNAP,
            provider: ProviderName::PhoenixNap,
            ..run()
        };
        let (record, admitted, holding) = admitted_machine(1, at(0));
        let refused = |end| {
            let (holding, admitted) = end_lease(&holding, &admitted, end, at(1_000))
                .unwrap()
                .unwrap();
            let record = MachineRecord {
                admission: Admission::Admitted(admitted),
                ..record.clone()
            };
            (record, holding)
        };

        let (record, ended) = refused(LeaseEnd::OutOfStock);
        let stock = entries(&[(&record, Some(&ended))]);
        assert_eq!(run_spend(&run, &stock, at(2_000)).accrued, MicroUsd::ZERO);
        let view = lease_view(&run, &record, record.admitted().unwrap(), &ended, at(0));
        assert_eq!(view.release.unwrap().reason, ReleaseReason::CreateFailed);
        // its holding is still being cleaned up, but it no longer fills the run
        let one = RunRecord {
            max_machines: 1,
            spend_cap: MicroUsd::parse_dollars("36").unwrap(),
            ..run.clone()
        };
        assert_eq!(admit(&one, &stock, at(2_000)), Ok(()));

        // released by the client while its create waited, it keeps that ending and still
        // counts nothing once the provider refuses it
        let lease_id = record.machine_id(&run.run_id).lease_id().unwrap();
        let release = LeaseEnd::Release {
            lease_id: &lease_id,
            reason: ReleaseReason::Done,
            by: ReleasedBy::Client,
        };
        let (released_holding, released) = end_lease(&holding, &admitted, release, at(500))
            .unwrap()
            .unwrap();
        let (late_holding, late) = end_lease(
            &released_holding,
            &released,
            LeaseEnd::OutOfStock,
            at(1_000),
        )
        .unwrap()
        .unwrap();
        assert_eq!(late.release.unwrap().reason, ReleaseReason::Done);
        let late = MachineRecord {
            admission: Admission::Admitted(late),
            ..record.clone()
        };
        let late_entries = entries(&[(&late, Some(&late_holding))]);
        assert_eq!(
            run_spend(&run, &late_entries, at(2_000)).accrued,
            MicroUsd::ZERO
        );

        // any other failed create may have left a server behind, so its hour still counts
        let failed = LeaseEnd::Revoke {
            reason: ReleaseReason::CreateFailed,
            by: ReleasedBy::Cloudlease,
        };
        let (record, ended) = refused(failed);
        let other = entries(&[(&record, Some(&ended))]);
        assert_eq!(
            run_spend(&run, &other, at(2_000)).accrued,
            MicroUsd::parse_dollars("36").unwrap()
        );
    }
    #[test]
    fn a_machine_record_written_before_spot_costs_still_reads() {
        // as the run object stored an admitted machine before it tracked Spot prices
        let legacy = r#"{"generation":1,"request_id":"0193a2b4-1c2d-7e3f-8a9b-000000000001","hostname":"afv-1","request_digest":"41eb991a5b9c1aab07dc85ddcbe9151df58dea5f65753b81ffe9439866b470d1","admission":{"admission":"admitted","token_hash":"5d7624c45768a932ea8a8daeef21419cb5d9c2e5c1c34eea679b67dfaee4c1bf","created_at":1000,"hard_deadline_at":36000000,"permit":"cap_1","permit_returned":false,"release":null,"out_of_stock":false}}"#;
        let record: MachineRecord = serde_json::from_str(legacy).unwrap();
        let (expected, admitted, holding) = admitted_machine(1, at(1_000));
        assert_eq!(record, expected);
        assert_eq!(record.admitted().unwrap().aws_spot, None);
        // and a machine with no Spot record is written as before
        assert_eq!(serde_json::to_string(&record).unwrap(), legacy);

        let aws = RunRecord {
            provider: ProviderName::Aws,
            billing: Billing::AWS,
            ..run()
        };
        // an AWS machine from before has no pool, so neither it nor its run claims a cost
        assert_eq!(
            lease_view(&aws, &record, &admitted, &holding, at(MINUTE)).spot,
            None
        );
        let view = run_view(&aws, &entries(&[(&record, Some(&holding))]), at(MINUTE));
        assert_eq!((view.actual_cost_usd, view.actual_cost_final), (None, None));
    }

    #[test]
    fn an_aws_run_reports_an_actual_cost_only_when_every_machine_has_one() {
        let run = RunRecord {
            provider: ProviderName::Aws,
            billing: Billing::AWS,
            price_per_hour: MicroUsd::parse_dollars("0.03").unwrap(),
            ..run()
        };
        let dollars = |value: &str| MicroUsd::parse_dollars(value).unwrap();
        let placement = SpotPlacement {
            instance_type: InstanceType::parse("c7g.4xlarge").unwrap(),
            availability_zone: AvailabilityZone::parse("us-east-1a").unwrap(),
        };
        let spot = AwsSpot {
            placement: Some(placement),
            ..AwsSpot::new(AwsRegion::parse("us-east-1").unwrap(), dollars("0.0072"))
        };
        let with_spot = |record: &MachineRecord, admitted: &Admitted, spot: AwsSpot| {
            let admitted = Admitted {
                aws_spot: Some(Box::new(spot)),
                ..admitted.clone()
            };
            let record = MachineRecord {
                admission: Admission::Admitted(admitted.clone()),
                ..record.clone()
            };
            (record, admitted)
        };

        // a machine released after 10 minutes, priced from its pool's history: 0.3 cents of
        // compute at 1.8 cents an hour, and the 0.72 cent overhead for the 601 seconds AWS counts
        let (first, first_admitted, first_holding) = admitted_machine(1, at(0));
        let lease_id = first.machine_id(&run.run_id).lease_id().unwrap();
        let (gone, released) = end_lease(
            &first_holding,
            &first_admitted,
            LeaseEnd::Release {
                lease_id: &lease_id,
                reason: ReleaseReason::Done,
                by: ReleasedBy::Machine,
            },
            at(10 * MINUTE),
        )
        .unwrap()
        .unwrap();
        let price = SpotPrice {
            at: at(0),
            per_hour: dollars("0.018"),
        };
        let (first, released) = with_spot(&first, &released, spot.finalize(vec![price], at(0)));
        let view = lease_view(&run, &first, &released, &gone, at(40 * MINUTE))
            .spot
            .unwrap();
        assert_eq!(
            (view.instance_type.as_str(), view.availability_zone.as_str()),
            ("c7g.4xlarge", "us-east-1a")
        );
        assert!(view.finalized);
        assert_eq!(view.actual_cost_usd.unwrap().0, dollars("0.004202"));
        // its persisted form, which later builds must keep reading
        assert_eq!(
            serde_json::to_string(&released.aws_spot).unwrap(),
            r#"{"region":"us-east-1","overhead_per_hour":7200,"placement":{"instance_type":"c7g.4xlarge","availability_zone":"us-east-1a"},"pricing":{"state":"finalized","points":[{"at":0,"per_hour":18000}]}}"#
        );

        // a live machine whose launch price was never read leaves the run's cost unknown
        let (second, second_admitted, second_holding) = admitted_machine(2, at(0));
        let (second, unpriced) = with_spot(&second, &second_admitted, spot.clone());
        let machines = [(&first, Some(&gone)), (&second, Some(&second_holding))];
        let view = run_view(&run, &entries(&machines), at(40 * MINUTE));
        assert_eq!((view.actual_cost_usd, view.actual_cost_final), (None, None));
        assert_eq!(
            view.machines[1].spot.as_ref().unwrap().actual_cost_usd,
            None
        );
        // the ceiling still counts both
        assert_eq!(
            view.accrued_usd.0,
            run_spend(&run, &entries(&machines), at(40 * MINUTE)).accrued
        );

        // once its launch price is known, the run's cost is the sum, and an estimate
        let live = AwsSpot {
            pricing: SpotPricing::Open {
                live: Some(price),
                failures: 0,
                retry_at: None,
            },
            ..spot
        };
        let (second, _) = with_spot(&second, &unpriced, live);
        let machines = [(&first, Some(&gone)), (&second, Some(&second_holding))];
        let view = run_view(&run, &entries(&machines), at(40 * MINUTE));
        // and 40 minutes of the second: 1.2 cents of compute and 0.4802 of overhead
        assert_eq!(view.actual_cost_usd.unwrap().0, dollars("0.021004"));
        assert_eq!(view.actual_cost_final, Some(false));
    }
    #[test]
    fn a_machine_gone_before_a_window_does_not_hide_the_window_actual_cost() {
        let run = RunRecord {
            provider: ProviderName::Aws,
            billing: Billing::AWS,
            price_per_hour: MicroUsd::parse_dollars("0.03").unwrap(),
            ..run()
        };
        let dollars = |value: &str| MicroUsd::parse_dollars(value).unwrap();
        let spot = AwsSpot {
            placement: Some(SpotPlacement {
                instance_type: InstanceType::parse("c7g.4xlarge").unwrap(),
                availability_zone: AvailabilityZone::parse("us-east-1a").unwrap(),
            }),
            ..AwsSpot::new(AwsRegion::parse("us-east-1").unwrap(), dollars("0.0072"))
        };
        let with_spot =
            |record: &MachineRecord, admitted: &Admitted, spot: AwsSpot| MachineRecord {
                admission: Admission::Admitted(Admitted {
                    aws_spot: Some(Box::new(spot)),
                    ..admitted.clone()
                }),
                ..record.clone()
            };

        // a machine whose price was never read, gone after 10 minutes
        let (old, old_admitted, old_holding) = admitted_machine(1, at(0));
        let lease_id = old.machine_id(&run.run_id).lease_id().unwrap();
        let (gone, released) = end_lease(
            &old_holding,
            &old_admitted,
            LeaseEnd::Release {
                lease_id: &lease_id,
                reason: ReleaseReason::Done,
                by: ReleasedBy::Machine,
            },
            at(10 * MINUTE),
        )
        .unwrap()
        .unwrap();
        let old = with_spot(&old, &released, spot.clone());
        // and one priced at 1.8 cents an hour, created an hour in
        let (new, new_admitted, new_holding) = admitted_machine(2, at(60 * MINUTE));
        let priced = AwsSpot {
            pricing: SpotPricing::Open {
                live: Some(SpotPrice {
                    at: at(0),
                    per_hour: dollars("0.018"),
                }),
                failures: 0,
                retry_at: None,
            },
            ..spot
        };
        let new = with_spot(&new, &new_admitted, priced);
        let machines = [(&old, Some(&gone)), (&new, Some(&new_holding))];

        // a window after the old machine was gone counts only the new one: 0.9 cents of
        // compute and 0.3602 of overhead for its 1801 seconds, at 2.52 cents an hour
        assert_eq!(
            run_cost_within(&run, &entries(&machines), at(30 * MINUTE), at(90 * MINUTE)),
            Some((dollars("0.012602"), dollars("0.0252")))
        );
        // a window over the old machine's life cannot know the run's actual cost
        assert_eq!(
            run_cost_within(&run, &entries(&machines), at(0), at(90 * MINUTE)),
            None
        );
        // a window between the two lives costs nothing per hour at its end, ceiling or actual,
        // though the new machine is live by the time the report is made
        let between = SpendWindow::new(at(30 * MINUTE), at(45 * MINUTE)).unwrap();
        let spend = run_spend_within(&run, &entries(&machines), between);
        assert_eq!(spend.per_hour_usd, Dollars(MicroUsd::ZERO));
        assert_eq!(spend.actual_per_hour_usd, Some(Dollars(MicroUsd::ZERO)));
        assert_eq!(spend.actual_accrued_usd, Some(Dollars(MicroUsd::ZERO)));
    }
}
