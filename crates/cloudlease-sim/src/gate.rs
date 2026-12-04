//! The capacity gate held in memory, with the rules of the Worker's gate object, and a
//! client whose calls cross a faulty network
//!
//! The gate mirrors `cloudlease_worker::capacity::CapacityGate`: a retried acquire for the
//! same owner and generation returns the held permit, a grant counts active and suspect
//! permits against the limit, and a release deletes only the permit whose full identity
//! matches. Expiry is judged by the clock, as the sweep does.

use std::{collections::BTreeMap, fmt, time::Duration};

use cloudlease_core::{
    capacity::{
        AcquireDecision, AcquireRequest, CapacityLimit, Permit, PermitTtl, ReleaseRequest,
        decide_acquire,
    },
    ids::{OwnerId, PermitId},
    time::UnixMillis,
};
use cloudlease_machines::object::{self, Acquired};
use cloudlease_provider::sweep::PermitGate;

use crate::{
    Sabotage,
    store::output_gate,
    world::{Sim, World, acquiring_call, call, secs},
};

/// The longest permit lifetime the gate accepts
pub(crate) const MAX_TTL: Duration = Duration::from_secs(6 * 60 * 60);

pub(crate) struct Gate {
    pub(crate) permits: BTreeMap<PermitId, Permit>,
    pub(crate) limit: CapacityLimit,
    next_id: u64,
}

impl Gate {
    pub(crate) const fn new(limit: CapacityLimit) -> Self {
        Self {
            permits: BTreeMap::new(),
            limit,
            next_id: 0,
        }
    }

    pub(crate) fn held_units(&self) -> u64 {
        self.permits
            .values()
            .map(|permit| u64::from(permit.units.get()))
            .sum()
    }

    fn acquire(&mut self, request: &AcquireRequest, now: UnixMillis) -> Acquired {
        let existing = self
            .permits
            .values()
            .find(|permit| permit.key() == request.key());
        match decide_acquire(existing, self.held_units(), request.units, self.limit) {
            AcquireDecision::Existing(permit) => Acquired::Granted(permit.clone()),
            AcquireDecision::Exhausted => Acquired::Exhausted,
            AcquireDecision::Grant => {
                self.next_id += 1;
                let permit_id =
                    PermitId::parse(format!("cap_{}", self.next_id)).expect("a valid permit ID");
                let ttl = PermitTtl::new(Duration::from_millis(request.ttl_ms), MAX_TTL)
                    .expect("the app asks for a lifetime within the gate's maximum");
                let permit =
                    Permit::grant(permit_id.clone(), request.key(), request.units, now, ttl)
                        .expect("a permit lifetime within range");
                self.permits.insert(permit_id, permit.clone());

                Acquired::Granted(permit)
            }
        }
    }

    pub(crate) fn release(&mut self, request: &ReleaseRequest) -> bool {
        // the full identity must match, so a stale caller cannot release a newer permit
        let matches = self.permits.get(&request.permit_id).is_some_and(|permit| {
            permit.owner_id == request.owner_id && permit.generation == request.generation
        });
        if matches {
            self.permits.remove(&request.permit_id);
        }

        matches
    }
}

/// A failed call to the gate or an owner
#[derive(Debug)]
pub(crate) struct CallError(pub(crate) &'static str);

impl fmt::Display for CallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

/// What happens to one call between Durable Objects
pub(crate) enum Delivery {
    Ok,
    /// It fails before the callee acts
    Fail,
    /// The callee acts and the answer is lost
    Lost,
}

impl World {
    /// The latency of a call between objects, which rarely takes seconds
    pub(crate) fn object_latency(&mut self) -> u64 {
        if self.rng.chance(20) {
            return self.rng.range(secs(1), secs(4));
        }

        self.rng.range(1, 200)
    }

    pub(crate) fn delivery(&mut self) -> Delivery {
        if self.rng.chance(20) {
            return Delivery::Fail;
        }
        if self.rng.chance(20) {
            return Delivery::Lost;
        }

        Delivery::Ok
    }
}

/// The gate as an owner or the sweep reaches it
#[derive(Clone)]
pub(crate) struct SimGate {
    pub(crate) sim: Sim,
}

impl SimGate {
    pub(crate) async fn acquire(&self, request: AcquireRequest) -> Result<Acquired, CallError> {
        let delay = self.sim.borrow_mut().object_latency();
        let label = format!("acquire {}/{}", request.owner_id, request.generation);

        acquiring_call(&self.sim, delay, label, move |world| {
            let delivery = world.delivery();
            if matches!(delivery, Delivery::Fail) {
                return Err(CallError("gate unreachable"));
            }
            let now = world.clock();
            let acquired = world.gate.acquire(&request, now);
            world.log(format!("gate: {acquired:?}"));
            match delivery {
                Delivery::Lost => {
                    world.stats.lost_gate_answers += 1;
                    Err(CallError("gate answer lost"))
                }
                _ => Ok(acquired),
            }
        })
        .await
    }

    pub(crate) async fn give_back(&self, request: ReleaseRequest) -> Result<(), CallError> {
        let delay = self.sim.borrow_mut().object_latency();
        let label = format!(
            "release {} of {}/{}",
            request.permit_id, request.owner_id, request.generation
        );

        call(&self.sim, delay, label, move |world| {
            let delivery = world.delivery();
            if matches!(delivery, Delivery::Fail) {
                return Err(CallError("gate unreachable"));
            }
            let released = world.gate.release(&request);
            world.log(format!("gate: released {}: {released}", request.permit_id));
            match delivery {
                Delivery::Lost => {
                    world.stats.lost_gate_answers += 1;
                    Err(CallError("gate answer lost"))
                }
                _ => Ok(()),
            }
        })
        .await
    }
}

impl PermitGate for SimGate {
    type Error = CallError;

    async fn permits(&self) -> Result<Vec<Permit>, CallError> {
        let delay = self.sim.borrow_mut().object_latency();

        call(&self.sim, delay, "gate snapshot".to_owned(), |world| {
            if !matches!(world.delivery(), Delivery::Ok) {
                return Err(CallError("gate snapshot failed"));
            }
            Ok(world.gate.permits.values().cloned().collect())
        })
        .await
    }

    async fn release(&self, request: &ReleaseRequest) -> Result<(), CallError> {
        self.give_back(request.clone()).await
    }
}

/// The gate as a run object reaches it, through the object's output gate
pub(crate) struct ObjectGate {
    pub(crate) gate: SimGate,
    pub(crate) owner: OwnerId,
    pub(crate) sabotage: Option<Sabotage>,
}

impl object::Gate for ObjectGate {
    type Error = CallError;

    async fn acquire(&self, request: &AcquireRequest) -> Result<Acquired, CallError> {
        output_gate(&self.gate.sim, &self.owner).await;
        self.gate.acquire(request.clone()).await
    }

    async fn release(&self, request: &ReleaseRequest) -> Result<(), CallError> {
        output_gate(&self.gate.sim, &self.owner).await;
        if self.sabotage == Some(Sabotage::KeepPermits) {
            // the sabotaged app believes it returned the permit
            return Ok(());
        }
        self.gate.give_back(request.clone()).await
    }
}
