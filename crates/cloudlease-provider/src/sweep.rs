//! The tag sweep: deletes the resources nobody claims and releases permits proven free
//!
//! [`run_sweep`] runs one sweep against any [`SweepOwners`] and [`PermitGate`]; the Worker
//! glue implements them over Durable Object calls and the simulation in `cloudlease-sim` in
//! memory. One sweep:
//!
//! 1. lists every resource with the app's managed tag; if that fails, nothing is deleted
//! 2. reads the capacity gate's suspect permits, when the app has a gate
//! 3. deletes resources past their ceiling, before asking any owner, so a hard deadline never
//!    waits on one
//! 4. asks each owner which of its resources it claims and which generations it has already
//!    ended; an owner that never existed claims nothing, and an owner that fails keeps its
//!    resources below their ceiling until the next sweep
//! 5. deletes every other resource no live lease claims; each delete reports whether the owner
//!    had already ended its lease, so an app can alert on orphans only
//! 6. releases suspect permits once their resources are proven absent

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt::Display,
    future::Future,
    time::Duration,
};

use cloudlease_core::{
    capacity::{AbsenceProof, Permit, PermitKey, PermitStatus, ReleaseRequest},
    ids::{Generation, OwnerId, PermitId},
    sweep::{
        DoomReason, Doomed, Observed, OwnerAnswer, OwnerQuery, OwnerReply, Unlisted, Unrecognized,
        doom_past_ceiling, doom_unclaimed, owner_ended, plan, releasable_permits,
    },
    tags::ResourceKind,
    time::UnixMillis,
};
use serde::Serialize;

use crate::{
    error::ProviderResult,
    http::Runtime,
    provider::{CloudProvider, Presence},
};

/// How long a sweep waits for a deleted resource to disappear
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConfirmPolicy {
    /// Reads after the delete request, at least one
    pub reads: u8,
    /// The pause between reads
    pub pause: Duration,
}

impl Default for ConfirmPolicy {
    /// Up to 10 reads, 3 seconds apart
    fn default() -> Self {
        Self {
            reads: 10,
            pause: Duration::from_secs(3),
        }
    }
}

/// What happened to one doomed resource
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum DeleteOutcome {
    /// Deleted and confirmed absent
    Gone,
    /// Deleted, but the provider still reported it after every confirm read
    StillPresent,
    /// Not attempted because a lower-rank resource of the same generation is not gone yet
    Deferred,
    /// The delete or confirm request failed
    Failed {
        /// The provider message
        message: String,
    },
}

/// One doomed resource and what happened to it
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteReport<K> {
    /// The resource
    pub resource: Observed<K>,
    /// Why it was doomed
    pub reason: DoomReason,
    /// What happened
    pub outcome: DeleteOutcome,
}

impl<K> DeleteReport<K> {
    /// Returns the permit key of a resource that may still exist
    #[must_use]
    pub fn survivor(&self) -> Option<PermitKey> {
        (self.outcome != DeleteOutcome::Gone).then(|| PermitKey {
            owner_id: self.resource.tags.owner.clone(),
            generation: self.resource.tags.generation,
        })
    }
}

/// Deletes doomed resources one generation at a time, lowest delete rank first
///
/// Within a generation, a rank starts only after every resource of the ranks below it is
/// confirmed gone, so a Latitude.sh user data record is not deleted while its server may still
/// boot from it. Resources left over are reported and picked up by the next sweep.
pub async fn delete_doomed<P, R>(
    provider: &P,
    runtime: &R,
    doomed: Vec<Doomed<P::Kind>>,
    confirm: ConfirmPolicy,
) -> Vec<DeleteReport<P::Kind>>
where
    P: CloudProvider,
    R: Runtime,
{
    let mut groups: BTreeMap<(OwnerId, Generation), Vec<Doomed<P::Kind>>> = BTreeMap::new();
    for doomed in doomed {
        let key = (
            doomed.resource.tags.owner.clone(),
            doomed.resource.tags.generation,
        );
        groups.entry(key).or_default().push(doomed);
    }

    let mut reports = Vec::new();
    for mut group in groups.into_values() {
        group.sort_by_key(|doomed| doomed.resource.tags.kind.delete_rank());
        reports.extend(delete_group(provider, runtime, group, confirm).await);
    }

    reports
}

async fn delete_group<P, R>(
    provider: &P,
    runtime: &R,
    group: Vec<Doomed<P::Kind>>,
    confirm: ConfirmPolicy,
) -> Vec<DeleteReport<P::Kind>>
where
    P: CloudProvider,
    R: Runtime,
{
    let ranks: BTreeSet<u8> = group
        .iter()
        .map(|doomed| doomed.resource.tags.kind.delete_rank())
        .collect();
    let mut reports = Vec::new();
    let mut blocked = false;

    for rank in ranks {
        let members = group
            .iter()
            .filter(|doomed| doomed.resource.tags.kind.delete_rank() == rank);
        for doomed in members {
            let outcome = if blocked {
                DeleteOutcome::Deferred
            } else {
                delete_one(provider, runtime, &doomed.resource, confirm).await
            };

            reports.push(DeleteReport {
                resource: doomed.resource.clone(),
                reason: doomed.reason,
                outcome,
            });
        }

        blocked = blocked
            || reports
                .iter()
                .any(|report| report.outcome != DeleteOutcome::Gone);
    }

    reports
}

async fn delete_one<P, R>(
    provider: &P,
    runtime: &R,
    resource: &Observed<P::Kind>,
    confirm: ConfirmPolicy,
) -> DeleteOutcome
where
    P: CloudProvider,
    R: Runtime,
{
    let kind = resource.tags.kind;
    if let Err(error) = provider.delete(kind, &resource.id).await {
        return DeleteOutcome::Failed {
            message: error.to_string(),
        };
    }

    for read in 0..confirm.reads.max(1) {
        if read > 0 {
            runtime.sleep(confirm.pause).await;
        }

        match provider.presence(kind, &resource.id).await {
            // the sweep listed it, so a read with no record of it is not a create too new to
            // see
            Ok(Presence::Absent | Presence::Unseen) => return DeleteOutcome::Gone,
            Ok(Presence::Present) => {}
            Err(error) => {
                return DeleteOutcome::Failed {
                    message: error.to_string(),
                };
            }
        }
    }

    DeleteOutcome::StillPresent
}

/// How the sweep reaches the owners of the resources it lists
pub trait SweepOwners<K> {
    /// Why an owner did not answer
    type Error: Display;

    /// Asks one owner which of its resources it claims, as [`answer`](cloudlease_core::sweep::answer) decides
    ///
    /// An owner that does not exist answers with nothing claimed. Implementations bound the
    /// wait, so one stalled owner never holds up the sweep.
    fn ask(
        &self,
        owner: &OwnerId,
        query: &OwnerQuery<K>,
    ) -> impl Future<Output = Result<OwnerAnswer<K>, Self::Error>>;
}

/// The capacity gate as the sweep uses it
pub trait PermitGate {
    /// A failed gate call
    type Error: Display;

    /// Reads every held permit, active and suspect
    fn permits(&self) -> impl Future<Output = Result<Vec<Permit>, Self::Error>>;

    /// Returns a permit whose resources are proven absent
    fn release(&self, request: &ReleaseRequest) -> impl Future<Output = Result<(), Self::Error>>;
}

/// An owner that could not answer
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerFailure {
    /// The owner
    pub owner: OwnerId,
    /// What went wrong
    pub error: String,
}

/// What one sweep saw and did
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SweepReport<K> {
    /// Resources with an exact managed tag set
    pub managed: usize,
    /// Resources with the managed tag in another shape, left alone
    pub unrecognized: Vec<Unrecognized>,
    /// Providers that failed to list, so their resources were neither deleted nor proven gone
    pub unlisted: Vec<Unlisted>,
    /// Owners asked
    pub owners_asked: usize,
    /// Owners that did not answer
    pub owners_failed: Vec<OwnerFailure>,
    /// Every resource the sweep tried to delete, past their ceiling first
    pub deletes: Vec<SweepDelete<K>>,
    /// Suspect permits released after their resources were proven absent
    pub released_permits: Vec<PermitId>,
    /// Capacity gate failures, which never block deletion
    pub capacity_errors: Vec<String>,
}

/// One resource the sweep tried to delete
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SweepDelete<K> {
    /// What happened to it
    #[serde(flatten)]
    pub report: DeleteReport<K>,
    /// Whether its owner answered that it had already ended its lease; false marks an orphan,
    /// a resource that outlived a lease its owner did not end, or an owner that did not answer
    pub owner_ended: bool,
}

impl<K> SweepReport<K> {
    /// Reports whether every provider listed, every doomed resource was confirmed gone, and
    /// every owner answered
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.unlisted.is_empty()
            && self.owners_failed.is_empty()
            && self.capacity_errors.is_empty()
            && self
                .deletes
                .iter()
                .all(|delete| delete.report.outcome == DeleteOutcome::Gone)
    }
}

/// Runs one sweep at `now`
///
/// Only a failed inventory fails the sweep, before anything is deleted; owner and gate
/// failures are reported and retried by the next sweep.
pub async fn run_sweep<P, R, O, G>(
    provider: &P,
    runtime: &R,
    owners: &O,
    gate: Option<&G>,
    confirm: ConfirmPolicy,
    now: UnixMillis,
) -> ProviderResult<SweepReport<P::Kind>>
where
    P: CloudProvider,
    R: Runtime,
    O: SweepOwners<P::Kind>,
    G: PermitGate,
{
    let inventory = provider.inventory().await?;
    let mut capacity_errors = Vec::new();

    let (gate, permits) = match gate {
        Some(gate) => match gate.permits().await {
            // the gate's alarm may not have run yet, so judge expiry by the clock
            Ok(permits) => (
                Some(gate),
                permits
                    .iter()
                    .map(|permit| permit.at(now))
                    .filter(|permit| permit.status == PermitStatus::Suspect)
                    .collect(),
            ),
            Err(error) => {
                capacity_errors.push(error.to_string());
                (None, Vec::new())
            }
        },
        None => (None, Vec::new()),
    };
    let suspect_keys: Vec<PermitKey> = permits.iter().map(Permit::key).collect();

    let plan = plan(&inventory, &suspect_keys, now);
    let mut reports = delete_doomed(provider, runtime, doom_past_ceiling(&plan), confirm).await;

    let mut replies = BTreeMap::new();
    let mut owners_failed = Vec::new();
    for (owner, query) in &plan.owners {
        let reply = match owners.ask(owner, query).await {
            Ok(answer) => OwnerReply::Answered(answer),
            Err(error) => {
                owners_failed.push(OwnerFailure {
                    owner: owner.clone(),
                    error: error.to_string(),
                });
                OwnerReply::Failed
            }
        };
        replies.insert(owner.clone(), reply);
    }

    let unclaimed = doom_unclaimed(&plan, &replies);
    reports.extend(delete_doomed(provider, runtime, unclaimed, confirm).await);
    let deletes: Vec<_> = reports
        .into_iter()
        .map(|report| SweepDelete {
            owner_ended: owner_ended(&replies, &report.resource),
            report,
        })
        .collect();

    let gone: HashSet<&Observed<P::Kind>> = deletes
        .iter()
        .filter(|delete| delete.report.outcome == DeleteOutcome::Gone)
        .map(|delete| &delete.report.resource)
        .collect();
    let survivors: BTreeSet<PermitKey> = inventory
        .managed
        .iter()
        .filter(|resource| !gone.contains(*resource))
        .map(|resource| PermitKey {
            owner_id: resource.tags.owner.clone(),
            generation: resource.tags.generation,
        })
        .collect();

    let mut released_permits = Vec::new();
    if let Some(gate) = gate {
        let releasable =
            releasable_permits(inventory.is_complete(), &permits, &survivors, &replies);
        for permit in releasable {
            let request = ReleaseRequest {
                permit_id: permit.permit_id.clone(),
                owner_id: permit.owner_id.clone(),
                generation: permit.generation,
                owner_absent: AbsenceProof,
            };
            match gate.release(&request).await {
                Ok(()) => released_permits.push(permit.permit_id),
                Err(error) => capacity_errors.push(error.to_string()),
            }
        }
    }

    Ok(SweepReport {
        managed: inventory.managed.len(),
        unrecognized: inventory.unrecognized,
        unlisted: inventory.unlisted,
        owners_asked: plan.owners.len(),
        owners_failed,
        deletes,
        released_permits,
        capacity_errors,
    })
}
