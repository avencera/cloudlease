//! The simulated app: owner objects shaped like the machines app's run object
//!
//! Each owner admits machines through the capacity gate, leases them, creates a user data
//! record and then a billed server for each, ends leases on release, expiry, a failed create
//! or a reclaimed server, and returns each permit once its holding is released. Holdings go
//! through the shared rules in [`cloudlease_provider::owner`] over an in-memory
//! [`OwnerStore`], so the simulation runs the same save, create and alarm code as a Worker.

use std::{collections::BTreeMap, convert::Infallible, time::Duration};

use cloudlease_core::{
    alarm::{Backoff, FAILED_ALARM_RETRY, Wake, next_alarm},
    capacity::{AbsenceProof, AcquireRequest, PermitUnits, ReleaseRequest},
    holding::Holding,
    ids::{Generation, LeaseId, OwnerId, PermitId, ResourceId},
    lease::{Lease, LeasePolicy},
    sweep::{OwnerAnswer, OwnerQuery, answer},
    time::UnixMillis,
};
use cloudlease_provider::{
    error::ProviderErrorCode,
    http::Runtime,
    owner::{self, OwnerError, OwnerStore, clock},
    provider::{CloudProvider, Presence},
    sweep::SweepOwners,
};

use crate::{
    Sabotage,
    cloud::{SimCloud, SimKind, SimRuntime, SimSpec},
    gate::{Acquired, CallError, Delivery, SimGate},
    world::{Sim, at, mins, ms, secs},
};

/// How long a client waits before retrying a create whose gate call failed
const PENDING_RESUME: u64 = secs(30);
/// How long a create may wait on the gate before its record is dropped
const PENDING_EXPIRY: u64 = mins(10);
/// How long a permit outlives the longest lease, for deletion
const PERMIT_MARGIN: u64 = mins(30);
/// How soon a failed permit return is tried again
const PERMIT_RETRY: u64 = secs(60);
/// How long after admission a server's presence is first read
const PRESENCE_GRACE: u64 = mins(2);
/// The grid presence reads run on
const PRESENCE_INTERVAL: u64 = secs(60);
/// How long the sweep waits for one owner
pub(crate) const OWNER_TIMEOUT: u64 = secs(2);
/// The longest lease
pub(crate) const MAX_LEASE: Duration = Duration::from_secs(60 * 60);

pub(crate) fn policy() -> LeasePolicy {
    LeasePolicy::new(Duration::from_secs(120), MAX_LEASE)
        .and_then(|policy| policy.with_boot_grace(Duration::from_secs(300)))
        .expect("a valid lease policy")
}

pub(crate) fn lease_id(generation: Generation) -> LeaseId {
    LeaseId::parse(format!("lease_{generation}")).expect("a valid lease ID")
}

/// One create request of an owner
#[derive(Clone, Debug)]
pub(crate) enum Record {
    /// Waiting on the gate
    Pending { since: u64 },
    /// Holding a permit and a lease
    Admitted(Admitted),
}

#[derive(Clone, Debug)]
pub(crate) struct Admitted {
    pub(crate) permit: PermitId,
    pub(crate) returned: bool,
    pub(crate) out_of_stock: bool,
    created_at: u64,
}

impl Admitted {
    /// Whether the permit should go back now: everything is confirmed gone, or nothing
    /// billed was created
    pub(crate) fn permit_due(&self, holding: Option<&Holding<SimKind>>) -> bool {
        !self.returned && (self.out_of_stock || holding.is_some_and(Holding::is_released))
    }
}

#[derive(Default)]
pub(crate) struct OwnerState {
    pub(crate) holdings: BTreeMap<Generation, Holding<SimKind>>,
    pub(crate) records: BTreeMap<Generation, Record>,
    pub(crate) alarm: Option<u64>,
    pub(crate) alarm_running: bool,
}

impl OwnerState {
    /// Every time the owner must next act
    fn wakes(&self, now: u64) -> Vec<Wake> {
        let mut wakes: Vec<Wake> = self.holdings.values().filter_map(Holding::wake).collect();
        for (generation, record) in &self.records {
            match record {
                Record::Pending { since } => wakes.push(Wake::At(at(since + PENDING_EXPIRY))),
                Record::Admitted(admitted) => {
                    let holding = self.holdings.get(generation);
                    if admitted.permit_due(holding) {
                        wakes.push(Wake::At(at(now + PERMIT_RETRY)));
                    }
                    if holding.is_some_and(|holding| watched(holding, now)) {
                        let first = admitted.created_at + PRESENCE_GRACE;
                        let next = if first > now {
                            first
                        } else {
                            (now / PRESENCE_INTERVAL + 1) * PRESENCE_INTERVAL
                        };
                        wakes.push(Wake::At(at(next)));
                    }
                }
            }
        }

        wakes
    }
}

/// Whether a live lease has a server whose presence the owner watches
fn watched(holding: &Holding<SimKind>, now: u64) -> bool {
    holding.is_live(at(now)) && holding.created(SimKind::Server).is_some()
}

/// One owner's holdings and alarm in the world
pub(crate) struct SimStore {
    sim: Sim,
    owner: OwnerId,
}

impl SimStore {
    fn state<R>(&self, change: impl FnOnce(&mut OwnerState) -> R) -> R {
        let mut world = self.sim.borrow_mut();
        change(world.owners.get_mut(&self.owner).expect("the owner exists"))
    }

    fn set_alarm(&self, alarm: Option<u64>) {
        self.state(|state| state.alarm = alarm);
    }
}

impl OwnerStore<SimKind> for SimStore {
    type Error = Infallible;

    fn get(&self, generation: Generation) -> Result<Option<Holding<SimKind>>, Infallible> {
        Ok(self.state(|state| state.holdings.get(&generation).cloned()))
    }

    fn list(&self) -> Result<Vec<Holding<SimKind>>, Infallible> {
        Ok(self.state(|state| state.holdings.values().cloned().collect()))
    }

    fn put(&self, holding: &Holding<SimKind>, _now: UnixMillis) -> Result<(), Infallible> {
        self.state(|state| state.holdings.insert(holding.generation(), holding.clone()));

        Ok(())
    }

    async fn rearm(&self, wakes: Vec<Wake>, now: UnixMillis) -> Result<(), Infallible> {
        self.set_alarm(next_alarm(wakes, now).map(UnixMillis::as_millis));

        Ok(())
    }

    async fn pull_earlier(&self, wakes: Vec<Wake>, now: UnixMillis) -> Result<(), Infallible> {
        let Some(wanted) = next_alarm(wakes, now).map(UnixMillis::as_millis) else {
            return Ok(());
        };
        self.state(|state| {
            if state.alarm.is_none_or(|current| current > wanted) {
                state.alarm = Some(wanted);
            }
        });

        Ok(())
    }

    async fn rearm_after_failure(&self, now: UnixMillis) -> Result<(), Infallible> {
        self.set_alarm(Some(now.saturating_add(FAILED_ALARM_RETRY).as_millis()));

        Ok(())
    }
}

/// One owner object's request and alarm handlers
pub(crate) struct App {
    sim: Sim,
    owner: OwnerId,
    store: SimStore,
    cloud: SimCloud,
    gate: SimGate,
    runtime: SimRuntime,
    sabotage: Option<Sabotage>,
}

enum Admission {
    Admitted,
    Expired,
    Already,
}

impl App {
    pub(crate) fn new(sim: &Sim, owner: &OwnerId, sabotage: Option<Sabotage>) -> Self {
        Self {
            sim: sim.clone(),
            owner: owner.clone(),
            store: SimStore {
                sim: sim.clone(),
                owner: owner.clone(),
            },
            cloud: SimCloud { sim: sim.clone() },
            gate: SimGate { sim: sim.clone() },
            runtime: SimRuntime { sim: sim.clone() },
            sabotage,
        }
    }

    fn now(&self) -> u64 {
        self.sim.borrow().now
    }

    fn log(&self, event: impl AsRef<str>) {
        let line = format!("{}: {}", self.owner, event.as_ref());
        self.sim.borrow_mut().log(line);
    }

    async fn save(&self, holding: &Holding<SimKind>, now: u64) {
        let Ok(()) = owner::save(&self.store, holding, at(now)).await;
    }

    /// Takes a gate permit, starts a lease and creates the machine's resources
    ///
    /// A failed gate call leaves the record pending, and the client retries the same create
    /// after [`PENDING_RESUME`] while the record lasts, so a retried acquire meets the permit
    /// a lost answer granted.
    pub(crate) async fn create_machine(self, generation: Generation, units: PermitUnits) {
        let now = self.now();
        self.store.state(|state| {
            state
                .records
                .insert(generation, Record::Pending { since: now })
        });
        self.pull_alarm(now).await;

        let request = AcquireRequest {
            owner_id: self.owner.clone(),
            generation,
            ttl_ms: ms(MAX_LEASE) + PERMIT_MARGIN,
            units,
        };
        let mut attempts = 0;
        let permit = loop {
            match self.gate.acquire(request.clone()).await {
                Ok(Acquired::Granted(permit)) => break permit,
                Ok(Acquired::Exhausted) => {
                    self.store.state(|state| state.records.remove(&generation));
                    self.log(format!("{generation}: capacity exhausted"));
                    return;
                }
                Err(error) => {
                    self.log(format!("{generation}: acquire failed: {error}"));
                    attempts += 1;
                    if attempts == 3 {
                        return;
                    }
                    self.runtime
                        .sleep(Duration::from_millis(PENDING_RESUME))
                        .await;
                    let pending = self.store.state(|state| {
                        matches!(state.records.get(&generation), Some(Record::Pending { .. }))
                    });
                    if !pending {
                        return;
                    }
                }
            }
        };

        let now = self.now();
        let admission = self
            .store
            .state(|state| match state.records.get(&generation) {
                None => Admission::Expired,
                Some(Record::Admitted(_)) => Admission::Already,
                Some(Record::Pending { .. }) => {
                    state.records.insert(
                        generation,
                        Record::Admitted(Admitted {
                            permit: permit.permit_id.clone(),
                            returned: false,
                            out_of_stock: false,
                            created_at: now,
                        }),
                    );
                    Admission::Admitted
                }
            });
        match admission {
            Admission::Admitted => {}
            Admission::Already => return,
            Admission::Expired => {
                // the generation is never handed out again, so only the permit needs undoing
                self.log(format!(
                    "{generation}: record expired while the gate answered"
                ));
                self.give_back(generation, permit.permit_id).await;
                return;
            }
        }

        let lease = Lease::start(lease_id(generation), &policy(), at(now), None)
            .expect("a lease starts at the current time");
        let holding = Holding::leased(self.owner.clone(), generation, lease);
        self.save(&holding, now).await;
        self.log(format!("{generation}: leased under {}", permit.permit_id));

        let mut billed = false;
        for kind in [SimKind::UserData, SimKind::Server] {
            let now = self.now();
            let created = owner::create(
                &self.store,
                &self.cloud,
                &self.runtime,
                generation,
                &SimSpec(kind),
                at(now),
            )
            .await;
            match created {
                Ok((id, _)) => {
                    self.log(format!("{generation}: recorded {kind:?} {id}"));
                    billed |= kind.is_billed();
                }
                Err(OwnerError::Holding(error)) => {
                    self.log(format!("{generation}: ended during its create: {error}"));
                    return;
                }
                Err(error) => {
                    let out_of_stock = !billed
                        && matches!(&error, OwnerError::Provider(error) if error.code == ProviderErrorCode::NoCapacity);
                    self.log(format!("{generation}: create of {kind:?} failed: {error}"));
                    self.create_failed(generation, out_of_stock).await;
                    return;
                }
            }
        }
    }

    /// Ends a lease whose create failed, so its cleanup finds anything that was created
    async fn create_failed(&self, generation: Generation, out_of_stock: bool) {
        let now = self.now();
        let holding = self
            .store
            .state(|state| state.holdings.get(&generation).cloned());
        if let Some(holding) = holding
            && holding.lease().is_some()
        {
            self.save(&holding.revoke(at(now)), now).await;
        }
        if out_of_stock {
            self.store.state(|state| {
                if let Some(Record::Admitted(admitted)) = state.records.get_mut(&generation) {
                    admitted.out_of_stock = true;
                }
            });
            // nothing billed was created, so the permit goes back now
            self.return_permits().await;
        }
    }

    /// Accepts a client heartbeat
    pub(crate) async fn renew(self, generation: Generation) {
        let now = self.now();
        let holding = self
            .store
            .state(|state| state.holdings.get(&generation).cloned());
        let Some(holding) = holding else {
            return;
        };
        match holding.renew(&lease_id(generation), at(now), &policy()) {
            Ok(renewed) => self.save(&renewed, now).await,
            Err(error) => self.log(format!("{generation}: renew refused: {error}")),
        }
    }

    /// Ends a lease at the client's request
    pub(crate) async fn release(self, generation: Generation) {
        let now = self.now();
        let holding = self
            .store
            .state(|state| state.holdings.get(&generation).cloned());
        let Some(holding) = holding else {
            return;
        };
        match holding.release(&lease_id(generation), at(now)) {
            Ok(released) => {
                self.save(&released, now).await;
                self.log(format!("{generation}: released by its client"));
                if self.sabotage == Some(Sabotage::ReturnPermitOnRelease) {
                    self.store.state(|state| {
                        if let Some(Record::Admitted(admitted)) = state.records.get_mut(&generation)
                        {
                            admitted.out_of_stock = true;
                        }
                    });
                }
            }
            Err(error) => self.log(format!("{generation}: release refused: {error}")),
        }
    }

    /// The alarm handler
    pub(crate) async fn alarm(self) {
        let now = self.now();
        self.store.state(|state| {
            state.records.retain(|_, record| {
                !matches!(record, Record::Pending { since } if now >= *since + PENDING_EXPIRY)
            });
        });

        let processed = owner::run_alarm(
            &self.store,
            &self.cloud,
            &self.runtime,
            at(now),
            &Backoff::default(),
        )
        .await;
        match processed {
            Ok(processed) => {
                for holding in processed.released {
                    self.log(format!("{}: released", holding.generation()));
                }
                for error in processed.errors {
                    self.log(format!("cleanup will retry: {error}"));
                }
            }
            Err(error) => {
                // only a holding rule can fail the pass here, and that is a bug
                let breach = format!("{}: alarm pass failed: {error}", self.owner);
                self.sim.borrow_mut().violations.push(breach);
                self.store.state(|state| state.alarm_running = false);
                return;
            }
        }

        self.return_permits().await;
        let now = clock(&self.runtime, at(now)).as_millis();
        self.end_interrupted(now).await;

        let now = self.now();
        let wakes = self.store.state(|state| state.wakes(now));
        let Ok(()) = self.store.rearm(wakes, at(now)).await;
        self.store.state(|state| state.alarm_running = false);
    }

    /// Moves the alarm earlier for any of the owner's own wakes
    async fn pull_alarm(&self, now: u64) {
        let wakes = self.store.state(|state| state.wakes(now));
        let Ok(()) = self.store.pull_earlier(wakes, at(now)).await;
    }

    /// Returns the permit of every machine whose resources are confirmed gone or whose
    /// create was refused for stock
    async fn return_permits(&self) {
        if self.sabotage == Some(Sabotage::KeepPermits) {
            return;
        }
        let due: Vec<(Generation, PermitId)> = self.store.state(|state| {
            state
                .records
                .iter()
                .filter_map(|(generation, record)| match record {
                    Record::Admitted(admitted)
                        if admitted.permit_due(state.holdings.get(generation)) =>
                    {
                        Some((*generation, admitted.permit.clone()))
                    }
                    _ => None,
                })
                .collect()
        });

        for (generation, permit) in due {
            if self.give_back(generation, permit).await {
                self.store.state(|state| {
                    if let Some(Record::Admitted(admitted)) = state.records.get_mut(&generation) {
                        admitted.returned = true;
                    }
                });
            }
        }
    }

    async fn give_back(&self, generation: Generation, permit: PermitId) -> bool {
        let request = ReleaseRequest {
            permit_id: permit,
            owner_id: self.owner.clone(),
            generation,
            owner_absent: AbsenceProof,
        };
        match self.gate.give_back(request).await {
            Ok(()) => true,
            Err(error) => {
                self.log(format!("{generation}: permit return will retry: {error}"));
                false
            }
        }
    }

    /// Ends the lease of every watched server the provider no longer has
    async fn end_interrupted(&self, now: u64) {
        let targets: Vec<(Generation, ResourceId)> = self.store.state(|state| {
            state
                .records
                .iter()
                .filter_map(|(generation, record)| {
                    let Record::Admitted(admitted) = record else {
                        return None;
                    };
                    let holding = state.holdings.get(generation)?;
                    if now < admitted.created_at + PRESENCE_GRACE || !watched(holding, now) {
                        return None;
                    }
                    Some((*generation, holding.created(SimKind::Server)?.clone()))
                })
                .collect()
        });

        for (generation, id) in targets {
            match self.cloud.presence(SimKind::Server, &id).await {
                Ok(Presence::Present) => {}
                // checks start PRESENCE_GRACE after the create, past a read's lag
                Ok(Presence::Absent | Presence::Unseen) => self.end_absent(generation, &id).await,
                Err(error) => self.log(format!("{generation}: presence read failed: {error}")),
            }
        }
    }

    /// Ends the lease of `generation` as interrupted if it still holds the absent `id`
    async fn end_absent(&self, generation: Generation, id: &ResourceId) {
        let now = self.now();
        let holding = self
            .store
            .state(|state| state.holdings.get(&generation).cloned());
        let Some(holding) = holding else {
            return;
        };
        if !holding.is_live(at(now)) || holding.created(SimKind::Server) != Some(id) {
            return;
        }
        self.save(&holding.revoke(at(now)), now).await;
        self.log(format!("{generation}: server {id} is gone, lease ended"));
    }
}

/// The owners as the sweep reaches them
pub(crate) struct SimOwners {
    pub(crate) sim: Sim,
}

impl SweepOwners<SimKind> for SimOwners {
    type Error = CallError;

    async fn ask(
        &self,
        owner: &OwnerId,
        query: &OwnerQuery<SimKind>,
    ) -> Result<OwnerAnswer, CallError> {
        let latency = self.sim.borrow_mut().object_latency();
        let timed_out = latency > OWNER_TIMEOUT;
        let owner = owner.clone();
        let query = query.clone();

        crate::world::call(
            &self.sim,
            latency.min(OWNER_TIMEOUT),
            format!("ask {owner}"),
            move |world| {
                if timed_out {
                    return Err(CallError("owner did not answer in time"));
                }
                if !matches!(world.delivery(), Delivery::Ok) {
                    return Err(CallError("owner unreachable"));
                }
                // an owner object that never existed has no holdings and claims nothing
                let holdings: Vec<_> = world
                    .owners
                    .get(&owner)
                    .map(|state| state.holdings.values().cloned().collect())
                    .unwrap_or_default();

                Ok(answer(&holdings, &query, world.clock()))
            },
        )
        .await
    }
}
