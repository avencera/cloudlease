//! Which tagged resources a sweep deletes and which permits it releases
//!
//! The sweep is deny by default. It lists every resource with the app's managed tag and asks
//! each owner which of its resources it claims. A resource is kept only when its owner
//! answers and claims it; an owner that does not exist claims nothing, so its resources are
//! deleted. A resource past its [`Ceiling`](crate::tags::Ceiling) is deleted before any owner
//! is asked, so a hard deadline never waits on an owner.
//!
//! Owners also say which of the queried generations they ended themselves, whether still
//! releasing or already released. A doomed resource of such a generation is the owner's own
//! cleanup racing the sweep; any other doomed resource is an orphan or outlived a lease its
//! owner failed to end, which an app may want to alert on.
//!
//! ```text
//! inventory --plan--> SweepPlan --doom_past_ceiling--> delete and confirm
//!                         \--owners answer--> doom_unclaimed --> delete and confirm
//!                                         \--> owner_ended, releasable permits
//! ```

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    capacity::{Permit, PermitKey, PermitStatus},
    holding::{Holding, HoldingState},
    ids::{Generation, OwnerId, ResourceId},
    tags::{ManagedTags, ResourceKind, UnrecognizedReason},
    time::UnixMillis,
};

/// A provider resource with an exact managed tag set
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Observed<K> {
    /// The provider ID
    pub id: ResourceId,
    /// The parsed tags
    pub tags: ManagedTags<K>,
}

/// A provider resource that carries the managed tag but not an exact managed set
///
/// The sweep never deletes these; it reports them for an operator.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Unrecognized {
    /// The provider's name for the resource type, such as `droplet`
    pub provider_kind: String,
    /// The provider ID
    pub id: String,
    /// The provider name
    pub name: String,
    /// Why the tags are not an exact managed set
    pub reason: UnrecognizedReason,
    /// The raw tags
    pub tags: Vec<String>,
}

/// A provider whose resources could not be listed, in an inventory that spans several
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Unlisted {
    /// The provider, such as `phoenixnap`
    pub provider: String,
    /// Why its list failed
    pub error: String,
}

/// Every resource with the app's managed tag
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Inventory<K> {
    /// Resources with exact managed tags
    pub managed: Vec<Observed<K>>,
    /// Resources with the managed tag but another shape
    pub unrecognized: Vec<Unrecognized>,
    /// Providers that failed to list, whose resources are missing from `managed`
    pub unlisted: Vec<Unlisted>,
}

impl<K> Inventory<K> {
    /// Reports whether every managed-tagged resource was listed and recognized
    ///
    /// Absence can be proven from an inventory only when it is complete.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.unrecognized.is_empty() && self.unlisted.is_empty()
    }
}

/// The question the sweep asks one owner
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    rename_all = "camelCase",
    bound(
        serialize = "K: ResourceKind",
        deserialize = "K: ResourceKind + DeserializeOwned"
    )
)]
pub struct OwnerQuery<K> {
    /// The owner's resources in the inventory
    pub resources: Vec<Observed<K>>,
    /// Generations the owner reports on: those of its resources, including resources past
    /// their ceiling, and those of its suspect permits
    pub generations: BTreeSet<Generation>,
    /// When the sweep listed the inventory; a generation released after it may have been
    /// confirmed gone while the sweep was deleting the same resource
    pub listed_at: UnixMillis,
}

/// One owner's answer to an [`OwnerQuery`]
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    rename_all = "camelCase",
    bound(deserialize = "K: Ord + DeserializeOwned")
)]
pub struct OwnerAnswer<K> {
    /// Exact observations a live lease claims, since provider IDs can repeat across kinds
    pub claimed: BTreeSet<Observed<K>>,
    /// Queried generations that are not yet confirmed gone
    pub busy: BTreeSet<Generation>,
    /// Queried generations whose lease the owner ended: still releasing, or released after
    /// the sweep listed the inventory
    ///
    /// A late release counts: the sweep deletes past-ceiling resources before it asks, so an
    /// owner cleaning up the same resource may confirm it gone and record it released first.
    /// A generation released before the listing whose resource was still listed leaked, so
    /// it does not count.
    #[serde(default)]
    pub ended: BTreeSet<Generation>,
}

impl<K> Default for OwnerAnswer<K> {
    fn default() -> Self {
        Self {
            claimed: BTreeSet::new(),
            busy: BTreeSet::new(),
            ended: BTreeSet::new(),
        }
    }
}

/// Answers a sweep query from an owner's holdings
///
/// A generation is busy while it is leased or still releasing, since its owner may yet
/// create or delete resources; only a released or unknown generation can have its permit
/// released by the sweep. The ended generations are reported apart, so the sweep can tell
/// the owner's own cleanup from an orphan.
#[must_use]
pub fn answer<'a, K: ResourceKind>(
    holdings: impl IntoIterator<Item = &'a Holding<K>>,
    query: &OwnerQuery<K>,
    now: UnixMillis,
) -> OwnerAnswer<K> {
    let holdings: Vec<_> = holdings.into_iter().collect();
    let claimed = query
        .resources
        .iter()
        .filter(|resource| {
            holdings
                .iter()
                .any(|holding| holding.claims(&resource.id, &resource.tags, now))
        })
        .cloned()
        .collect();
    let reported = |keep: &dyn Fn(&Holding<K>) -> bool| -> BTreeSet<Generation> {
        query
            .generations
            .iter()
            .copied()
            .filter(|generation| {
                holdings
                    .iter()
                    .any(|holding| holding.generation() == *generation && keep(holding))
            })
            .collect()
    };

    OwnerAnswer {
        claimed,
        busy: reported(&|holding| !holding.is_released()),
        ended: reported(&|holding| match holding.state() {
            HoldingState::Releasing { .. } => true,
            HoldingState::Released { at, .. } => *at >= query.listed_at,
            HoldingState::Leased { .. } => false,
        }),
    }
}

/// What the sweep must ask and delete before it hears from owners
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SweepPlan<K> {
    /// Resources past their ceiling, deleted without asking their owner
    pub past_ceiling: Vec<Observed<K>>,
    /// One query per owner with resources or suspect permits
    pub owners: BTreeMap<OwnerId, OwnerQuery<K>>,
}

/// Plans a sweep from the inventory and the suspect permits
#[must_use]
pub fn plan<K: ResourceKind>(
    inventory: &Inventory<K>,
    suspect_permits: &[PermitKey],
    now: UnixMillis,
) -> SweepPlan<K> {
    let mut past_ceiling = Vec::new();
    let mut owners: BTreeMap<OwnerId, OwnerQuery<K>> = BTreeMap::new();

    for resource in &inventory.managed {
        // the owner is asked about a resource past its ceiling too, after the sweep deleted it,
        // only to learn whether it was already deleting it
        let query = owners
            .entry(resource.tags.owner.clone())
            .or_insert_with(|| empty_query(now));
        query.generations.insert(resource.tags.generation);
        if resource.tags.ceiling.is_reached_at(now) {
            past_ceiling.push(resource.clone());
            continue;
        }

        query.resources.push(resource.clone());
    }

    for permit in suspect_permits {
        owners
            .entry(permit.owner_id.clone())
            .or_insert_with(|| empty_query(now))
            .generations
            .insert(permit.generation);
    }

    SweepPlan {
        past_ceiling,
        owners,
    }
}

const fn empty_query<K>(listed_at: UnixMillis) -> OwnerQuery<K> {
    OwnerQuery {
        listed_at,
        resources: Vec::new(),
        generations: BTreeSet::new(),
    }
}

/// An owner's reply, or the lack of one
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OwnerReply<K> {
    /// The owner answered
    Answered(OwnerAnswer<K>),
    /// The owner could not be reached or failed; its resources are kept this round
    Failed,
}

/// Why the sweep deletes a resource
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DoomReason {
    /// The resource is past its ceiling
    PastCeiling,
    /// No live lease of its owner claims it, including when the owner does not exist
    Unclaimed,
}

/// A resource the sweep deletes
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Doomed<K> {
    /// The resource
    pub resource: Observed<K>,
    /// Why it is deleted
    pub reason: DoomReason,
}

/// Selects the resources past their ceiling, which the sweep deletes before asking any owner
///
/// The ceiling tag alone decides, so a stalled or broken owner never delays a hard deadline.
#[must_use]
pub fn doom_past_ceiling<K: ResourceKind>(plan: &SweepPlan<K>) -> Vec<Doomed<K>> {
    plan.past_ceiling
        .iter()
        .map(|resource| Doomed {
            resource: resource.clone(),
            reason: DoomReason::PastCeiling,
        })
        .collect()
}

/// Selects the resources below their ceiling that no live lease claims
///
/// An owner missing from `replies` counts as [`OwnerReply::Failed`], so a resource is never
/// deleted because a reply was lost.
#[must_use]
pub fn doom_unclaimed<K: ResourceKind>(
    plan: &SweepPlan<K>,
    replies: &BTreeMap<OwnerId, OwnerReply<K>>,
) -> Vec<Doomed<K>> {
    plan.owners
        .iter()
        .filter_map(|(owner, query)| answer_of(replies, owner).map(|answer| (query, answer)))
        .flat_map(|(query, answer)| {
            query
                .resources
                .iter()
                .filter(|resource| !answer.claimed.contains(*resource))
                .map(|resource| Doomed {
                    resource: resource.clone(),
                    reason: DoomReason::Unclaimed,
                })
        })
        .collect()
}

/// Reports whether a doomed resource's owner said it had already ended its generation
///
/// When true the delete is the owner's own cleanup racing the sweep; when false the resource
/// is an orphan, outlived a lease its owner did not end, or its owner did not answer.
#[must_use]
pub fn owner_ended<K>(replies: &BTreeMap<OwnerId, OwnerReply<K>>, resource: &Observed<K>) -> bool {
    answer_of(replies, &resource.tags.owner)
        .is_some_and(|answer| answer.ended.contains(&resource.tags.generation))
}

fn answer_of<'a, K>(
    replies: &'a BTreeMap<OwnerId, OwnerReply<K>>,
    owner: &OwnerId,
) -> Option<&'a OwnerAnswer<K>> {
    match replies.get(owner) {
        Some(OwnerReply::Answered(answer)) => Some(answer),
        Some(OwnerReply::Failed) | None => None,
    }
}

/// Selects the suspect permits a sweep may release
///
/// A permit is released only when the inventory was complete, no resource of its owner and
/// generation survived the sweep, and its owner answered without marking the generation
/// busy.
#[must_use]
pub fn releasable_permits<K>(
    inventory_complete: bool,
    permits: &[Permit],
    survivors: &BTreeSet<PermitKey>,
    replies: &BTreeMap<OwnerId, OwnerReply<K>>,
) -> Vec<Permit> {
    if !inventory_complete {
        return Vec::new();
    }

    permits
        .iter()
        .filter(|permit| permit.status == PermitStatus::Suspect)
        .filter(|permit| !survivors.contains(&permit.key()))
        .filter(|permit| match replies.get(&permit.owner_id) {
            Some(OwnerReply::Answered(answer)) => !answer.busy.contains(&permit.generation),
            Some(OwnerReply::Failed) | None => false,
        })
        .cloned()
        .collect()
}
