//! The fake cloud: resources with delayed visibility, and a [`CloudProvider`] and
//! [`Runtime`] whose every call goes through the world with seeded latency and faults
//!
//! The faults stay inside the provider contract cloudlease relies on:
//!
//! - a create may fail before it acts, or act and lose its response; either way it acts
//!   within [`CREATE_TIMEOUT`] of being sent
//! - `NoCapacity` is only returned by a create that did nothing
//! - `find` and `inventory` see a resource only after a visibility delay of at most
//!   [`MAX_LIST_LAG`], and answer from a snapshot taken any time while the call was in flight
//! - reads and deletes by ID are consistent, unless [`Faults::id_read_lag`](crate::Faults::id_read_lag) is on;
//!   a lagging read answers [`Presence::Unseen`], never [`Presence::Absent`]
//! - a delete may lose its response after acting, and a deleted resource disappears later
//! - a Spot-like reclaim removes a running server at any time

use std::{collections::BTreeMap, time::Duration};

use cloudlease_core::{
    ids::{Generation, OwnerId, ResourceId},
    sweep::{Inventory, Observed, Unlisted},
    tags::{ManagedTags, OwnerTags, ResourceKind},
};
use cloudlease_provider::{
    error::{ProviderError, ProviderErrorCode, ProviderResult},
    http::{LocalFuture, Runtime},
    provider::{CloudProvider, CreateSpec, Presence},
    trust::{Trusted, TrustedBoot},
};
use serde::{Deserialize, Serialize};

use crate::world::{Health, Sim, World, acquiring_call, call, ms, secs};

/// The longest a create takes to act after it is sent, the provider client's request timeout
pub(crate) const CREATE_TIMEOUT: u64 = secs(30);

/// The longest a new resource stays out of tag searches and inventories
///
/// A property of the providers modeled, set apart from
/// [`TAG_SEARCH_SETTLE`](cloudlease_core::holding::TAG_SEARCH_SETTLE) so that a
/// settle window too short to cover a create's latest action plus this lag can fail a run
/// instead of shrinking the lag with it.
pub(crate) const MAX_LIST_LAG: u64 = secs(85);

/// The resource kinds of the simulated app, shaped like Latitude.sh's server and user data
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SimKind {
    /// A billed machine, deleted first
    Server,
    /// An unbilled record the server boots from, deleted after it
    UserData,
}

impl ResourceKind for SimKind {
    const ALL: &'static [Self] = &[Self::Server, Self::UserData];

    fn tag_name(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::UserData => "userdata",
        }
    }

    fn delete_rank(self) -> u8 {
        match self {
            Self::Server => 0,
            Self::UserData => 1,
        }
    }
}

impl SimKind {
    /// Reports whether the kind costs money, so a permit must cover it while it exists
    pub(crate) const fn is_billed(self) -> bool {
        matches!(self, Self::Server)
    }
}

/// A create request for one kind
pub(crate) struct SimSpec(pub(crate) SimKind);

impl CreateSpec for SimSpec {
    type Kind = SimKind;
    // whole machines in an account cloudlease controls; the simulation never builds boot data
    type Boot = TrustedBoot;

    fn kind(&self) -> SimKind {
        self.0
    }
}

/// One resource, kept after it is gone so a late snapshot can still be answered
pub(crate) struct Resource {
    pub(crate) tags: ManagedTags<SimKind>,
    /// When reads by ID first see it; at creation unless [`Faults::id_read_lag`](crate::Faults::id_read_lag) is on
    pub(crate) readable_at: u64,
    pub(crate) visible_at: u64,
    pub(crate) gone_at: Option<u64>,
}

impl Resource {
    pub(crate) fn is_live(&self, now: u64) -> bool {
        self.gone_at.is_none_or(|gone| gone > now)
    }

    fn is_listed(&self, at: u64) -> bool {
        self.visible_at <= at && self.is_live(at)
    }
}

#[derive(Default)]
pub(crate) struct Cloud {
    pub(crate) resources: BTreeMap<ResourceId, Resource>,
    next_id: u64,
}

impl Cloud {
    pub(crate) fn live(&self, now: u64) -> impl Iterator<Item = (&ResourceId, &Resource)> {
        self.resources
            .iter()
            .filter(move |(_, resource)| resource.is_live(now))
    }

    fn add(&mut self, tags: ManagedTags<SimKind>, readable_at: u64, visible_at: u64) -> ResourceId {
        self.next_id += 1;
        let id = ResourceId::parse(format!("r{:05}", self.next_id)).expect("a valid resource ID");
        self.resources.insert(
            id.clone(),
            Resource {
                tags,
                readable_at,
                visible_at,
                gone_at: None,
            },
        );

        id
    }
}

/// What happens to one provider call
enum Fate {
    /// It acts and answers
    Ok,
    /// It fails before acting
    Fail(ProviderError),
    /// It acts and its response is lost
    Lost,
}

impl World {
    fn provider_latency(&mut self) -> u64 {
        if self.rng.chance(50) {
            return self.rng.range(secs(5), CREATE_TIMEOUT);
        }

        self.rng.range(20, secs(3))
    }

    fn fate(&mut self, acts: bool) -> Fate {
        let (fail, lost) = match self.health {
            Health::Healthy => (15, 10),
            Health::Degraded => (300, 100),
            Health::Down => (1_000, 0),
        };
        if self.rng.chance(fail) {
            let error = match self.rng.range(0, 2) {
                0 => ProviderError::new(ProviderErrorCode::ServerError, true, "sim: 503"),
                1 => ProviderError::new(ProviderErrorCode::RateLimited, true, "sim: 429"),
                _ => ProviderError::new(ProviderErrorCode::Network, true, "sim: reset"),
            };
            return Fate::Fail(error);
        }
        if acts && self.rng.chance(lost) {
            return Fate::Lost;
        }

        Fate::Ok
    }

    /// A time while a call sent at `sent` was in flight, which its snapshot may come from
    fn snapshot_at(&mut self, sent: u64) -> u64 {
        self.rng.range(sent, self.now)
    }
}

fn lost() -> ProviderError {
    ProviderError::new(ProviderErrorCode::Timeout, true, "sim: response lost")
}

/// The fake provider
#[derive(Clone)]
pub(crate) struct SimCloud {
    pub(crate) sim: Sim,
}

impl SimCloud {
    /// Returns the time a list call is sent and its latency
    fn sent_now(&self) -> (u64, u64) {
        let mut world = self.sim.borrow_mut();

        (world.now, world.provider_latency())
    }
}

impl CloudProvider for SimCloud {
    type Kind = SimKind;
    type Trust = Trusted;
    type Spec = SimSpec;

    async fn create(&self, owner: &OwnerTags, spec: &SimSpec) -> ProviderResult<ResourceId> {
        let tags = owner.with_kind(spec.0);
        let delay = self.sim.borrow_mut().provider_latency();
        let label = format!("create {:?} {}/{}", spec.0, owner.owner, owner.generation);

        acquiring_call(&self.sim, delay, label, move |world| {
            // stock outages refuse a billed create before it acts, whatever the health
            if tags.kind.is_billed() && world.rng.chance(30) {
                world.stats.out_of_stock += 1;
                return Err(ProviderError::new(
                    ProviderErrorCode::NoCapacity,
                    false,
                    "sim: no stock",
                ));
            }
            let fate = world.fate(true);
            if let Fate::Fail(error) = fate {
                return Err(error);
            }
            let visible_at = world.now + world.rng.range(0, MAX_LIST_LAG);
            let readable_at = if world.faults.id_read_lag {
                world.now + world.rng.range(0, secs(20))
            } else {
                world.now
            };
            let id = world.cloud.add(tags, readable_at, visible_at);
            world.log(format!("cloud: {id} created"));
            match fate {
                Fate::Lost => {
                    world.stats.lost_creates += 1;
                    Err(lost())
                }
                _ => Ok(id),
            }
        })
        .await
    }

    async fn delete(&self, kind: SimKind, id: &ResourceId) -> ProviderResult<()> {
        let id = id.clone();
        let delay = self.sim.borrow_mut().provider_latency();

        call(
            &self.sim,
            delay,
            format!("delete {kind:?} {id}"),
            move |world| {
                let fate = world.fate(true);
                if let Fate::Fail(error) = fate {
                    return Err(error);
                }
                let now = world.now;
                let removal = if world.rng.chance(100) {
                    world.rng.range(secs(30), secs(300))
                } else {
                    world.rng.range(0, secs(20))
                };
                // each kind has its own endpoint, so an ID sent as the wrong kind deletes nothing
                if let Some(resource) = world.cloud.resources.get_mut(&id)
                    && resource.tags.kind == kind
                    && resource.readable_at <= now
                    && resource.gone_at.is_none()
                {
                    resource.gone_at = Some(now + removal);
                }
                match fate {
                    Fate::Lost => Err(lost()),
                    _ => Ok(()),
                }
            },
        )
        .await
    }

    async fn presence(&self, kind: SimKind, id: &ResourceId) -> ProviderResult<Presence> {
        let id = id.clone();
        let delay = self.sim.borrow_mut().provider_latency();

        call(
            &self.sim,
            delay,
            format!("presence {kind:?} {id}"),
            move |world| {
                if let Fate::Fail(error) = world.fate(false) {
                    return Err(error);
                }
                let now = world.now;
                // an ID read as the wrong kind is not found there, as a real endpoint answers
                match world.cloud.resources.get(&id) {
                    Some(resource) if resource.tags.kind != kind => Ok(Presence::Absent),
                    // a lagging read has no record of the ID yet, as EC2 answers
                    // `InvalidInstanceID.NotFound` right after a launch
                    Some(resource) if resource.readable_at > now => Ok(Presence::Unseen),
                    Some(resource) if resource.is_live(now) => Ok(Presence::Present),
                    _ => Ok(Presence::Absent),
                }
            },
        )
        .await
    }

    async fn find(
        &self,
        owner: &OwnerId,
        generation: Generation,
        kind: SimKind,
    ) -> ProviderResult<Vec<ResourceId>> {
        let owner = owner.clone();
        let (sent, delay) = self.sent_now();
        let label = format!("find {kind:?} {owner}/{generation}");

        call(&self.sim, delay, label, move |world| {
            if let Fate::Fail(error) = world.fate(false) {
                return Err(error);
            }
            let snapshot = world.snapshot_at(sent);
            Ok(world
                .cloud
                .resources
                .iter()
                .filter(|(_, resource)| {
                    resource.is_listed(snapshot)
                        && resource.tags.owner == owner
                        && resource.tags.generation == generation
                        && resource.tags.kind == kind
                })
                .map(|(id, _)| id.clone())
                .collect())
        })
        .await
    }

    async fn inventory(&self) -> ProviderResult<Inventory<SimKind>> {
        let (sent, delay) = self.sent_now();

        call(&self.sim, delay, "inventory".to_owned(), move |world| {
            if let Fate::Fail(error) = world.fate(false) {
                return Err(error);
            }
            // one region of several failing to list leaves the inventory incomplete
            let unlisted = match world.health {
                Health::Healthy => world.rng.chance(20),
                Health::Degraded | Health::Down => world.rng.chance(250),
            };
            if unlisted {
                return Ok(Inventory {
                    managed: Vec::new(),
                    unrecognized: Vec::new(),
                    unlisted: vec![Unlisted {
                        provider: "sim".to_owned(),
                        error: "sim: list failed".to_owned(),
                    }],
                });
            }
            let snapshot = world.snapshot_at(sent);
            Ok(Inventory {
                managed: world
                    .cloud
                    .resources
                    .iter()
                    .filter(|(_, resource)| resource.is_listed(snapshot))
                    .map(|(id, resource)| Observed {
                        id: id.clone(),
                        tags: resource.tags.clone(),
                    })
                    .collect(),
                unrecognized: Vec::new(),
                unlisted: Vec::new(),
            })
        })
        .await
    }
}

/// The simulated clock, timers and randomness
#[derive(Clone)]
pub(crate) struct SimRuntime {
    pub(crate) sim: Sim,
}

impl Runtime for SimRuntime {
    fn now_millis(&self) -> u64 {
        self.sim.borrow().now
    }

    fn sleep(&self, duration: Duration) -> LocalFuture<'_, ()> {
        Box::pin(call(&self.sim, ms(duration), "sleep".to_owned(), |_| ()))
    }

    fn random_u64(&self) -> u64 {
        self.sim.borrow_mut().rng.next_u64()
    }
}
