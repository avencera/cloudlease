//! A clock and single-call executor for GitHub job simulations

use std::{
    cell::RefCell,
    future::Future,
    rc::Rc,
    task::{Context, Poll, Waker},
    time::Duration,
};

use cloudlease_core::{capacity::CapacityLimit, time::UnixMillis};
use cloudlease_machines::{
    config::MachinesConfig,
    ids::{MachineId, RunId},
    object::{Body, Reply},
    wire::{ApiError, Caller, RunAction, RunCall},
};
use cloudlease_provider::sweep::{ConfirmPolicy, run_sweep};
use serde_json::json;

use crate::{
    Faults,
    api::{gcp, providers},
    app::{Object, SimOwners},
    check,
    gate::{Gate, SimGate},
    http::SimRuntime,
    rng::Rng,
    world::{Sim, World, ms},
};

/// A seeded Spot fleet with synchronous calls and explicit alarm delivery
pub struct Fleet {
    sim: Sim,
    config: Rc<MachinesConfig>,
    events: Rng,
}

impl Fleet {
    /// Starts with two single-zone Spot classes and a $12 hourly limit
    #[must_use]
    pub fn new(seed: u64) -> Self {
        let cap = CapacityLimit::new(1200, u16::MAX).unwrap();
        let class = |machine_type: &str, price: &str| {
            json!({
                "provider":"gcp", "provisioning":"spot", "machine_type":machine_type,
                "zones":["us-central1-a"], "boot_disk_gib":50,
                "price_per_hour_usd":price, "max_hours":1
            })
        };
        let settings = json!({
            "api_base":"https://machines.sim", "max_run_hours":1,
            "max_machines_per_run":1, "run_spend_cap_usd":"1.15",
            "classes":{"gcp-64c-n4d":class("n4d-highcpu-64","1.10"),"gcp-60c":class("c3d-highcpu-60","1.15")},
            "gcp_launch":{
                "project":gcp::PROJECT,"service_account_email":gcp::ACCOUNT,
                "network":"global/networks/cloudlease-machines","vm_service_account":gcp::VM_ACCOUNT,
                "external_ip":true,"image":"projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64",
                "boot_disk_type":"pd-balanced"
            },
            "apps":{"github-actions":{"classes":["gcp-64c-n4d","gcp-60c"]}}
        });
        Self {
            sim: Rc::new(RefCell::new(World::new(
                seed,
                Gate::new(cap),
                Faults::default(),
                false,
            ))),
            config: Rc::new(MachinesConfig::parse(&settings.to_string(), cap).unwrap()),
            events: Rng::new(seed),
        }
    }

    /// Returns the same catalog the run objects use
    pub fn config(&self) -> &MachinesConfig {
        &self.config
    }

    /// Reads the simulated clock
    pub fn now(&self) -> UnixMillis {
        self.sim.borrow().clock()
    }

    /// Chooses a replayable event independently of transport timing
    pub fn choose(&mut self, low: u64, high: u64) -> u64 {
        self.events.range(low, high)
    }

    fn execute<F: Future>(&self, future: F) -> F::Output {
        let mut cx = Context::from_waker(Waker::noop());
        let mut future = std::pin::pin!(future);
        loop {
            let poll = future.as_mut().poll(&mut cx);
            let mut world = self.sim.borrow_mut();
            check::step(&world).unwrap();
            if let Poll::Ready(result) = poll {
                return result;
            }
            world.now = world.next_op_at().expect("pending call");
            world.complete_next();
        }
    }

    /// Sends one authenticated call, optionally replaying a specific provider schedule
    pub fn call(&self, call: RunCall, schedule: Option<u64>) -> Result<Body, ApiError> {
        let owner = call.run.owner().unwrap();
        self.sim
            .borrow_mut()
            .objects
            .entry(owner.clone())
            .or_default();
        let saved =
            schedule.map(|seed| std::mem::replace(&mut self.sim.borrow_mut().rng, Rng::new(seed)));
        let object = Object::new(&self.sim, &owner, &self.config, None);
        let result = self
            .execute(object.handle(call))
            .map(|Reply { body, .. }| body);
        if let Some(rng) = saved {
            self.sim.borrow_mut().rng = rng;
        }
        result
    }

    /// Renews with the hash of the token delivered to this machine
    pub fn heartbeat(&self, lease: &MachineId) {
        let owner = lease.run.owner().unwrap();
        let token = self.sim.borrow().objects[&owner].memory.records[&lease.generation]
            .admitted()
            .unwrap()
            .token_hash;
        let call = RunCall {
            caller: Caller::Lease(token),
            run: lease.run.clone(),
            action: RunAction::RenewLease(lease.generation),
        };
        assert!(matches!(self.call(call, None), Ok(Body::Renew(_))));
    }

    /// Removes a live VM without sending a lease or run release
    pub fn preempt(&self, run: &RunId) -> bool {
        let owner = run.owner().unwrap();
        let mut world = self.sim.borrow_mut();
        let now = world.now;
        let Some(vm) = world
            .cloud
            .resources
            .values_mut()
            .find(|vm| vm.tags.owner == owner && vm.is_live(now))
        else {
            return false;
        };
        vm.gone_at = Some(now);
        true
    }

    /// Runs every alarm due through the specified interval
    pub fn advance(&self, duration: Duration) {
        let end = self.sim.borrow().now + ms(duration);
        loop {
            let mut world = self.sim.borrow_mut();
            let next = world
                .objects
                .iter()
                .filter_map(|(owner, state)| Some((state.next_fire(world.now)?, owner.clone())))
                .min();
            let Some((due, owner)) = next.filter(|(due, _)| *due <= end) else {
                world.now = world.now.max(end);
                check::step(&world).unwrap();
                return;
            };
            world.now = due;
            let state = world.object(&owner);
            if !state.extra_fires.remove(&due) {
                state.memory.alarm = None;
                state.durable.alarm = None;
            }
            state.alarm_running = true;
            state.alarm_runs += 1;
            drop(world);
            self.execute(Object::new(&self.sim, &owner, &self.config, None).alarm());
        }
    }

    /// Sweeps provider tags and suspect gate permits
    pub fn sweep(&self) {
        let sim = self.sim.clone();
        self.execute(run_sweep(
            &providers(&sim, None),
            &SimRuntime { sim: sim.clone() },
            &SimOwners { sim: sim.clone() },
            Some(&SimGate { sim }),
            ConfirmPolicy::default(),
            self.now(),
        ))
        .unwrap();
    }

    /// Counts created runs, live resources and outstanding permits
    pub fn counts(&self) -> (usize, usize, usize) {
        let world = self.sim.borrow();
        (
            world
                .objects
                .values()
                .filter(|s| s.memory.run.is_some())
                .count(),
            world.cloud.live(world.now).count(),
            world.gate.permits.len(),
        )
    }

    /// Checks every holding, pending create, resource and permit after drain
    pub fn assert_drained(&self) {
        check::drained(&self.sim.borrow(), std::iter::empty()).unwrap();
    }
}
