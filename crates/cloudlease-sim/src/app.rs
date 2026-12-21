//! The simulated machines app: run objects running the real handlers of
//! [`cloudlease_machines::object`] over the simulated storage, alarm, gate, providers and
//! network
//!
//! The Worker's public routes are left out: a client call here is the [`RunCall`] the public
//! Worker would send the run object after authenticating its caller, and a machine's renew
//! carries the hash of the token it booted with.

use std::rc::Rc;

use cloudlease_core::{
    capacity::CapacityLimit,
    ids::OwnerId,
    sweep::{OwnerAnswer, OwnerQuery, answer},
};
use cloudlease_machines::{
    alert::Alert,
    config::{MachineClass, MachinesConfig},
    ids::ClassName,
    object::{Host, Level, Reply, RunObject},
    provider::MachineKind,
    spend::IndexedRun,
    wire::{ApiError, RunCall},
};
use cloudlease_provider::sweep::SweepOwners;
use serde_json::json;

use crate::{
    Sabotage,
    api::{SimProviders, aws, gcp, providers},
    gate::{CallError, Delivery, ObjectGate, SimGate},
    http::SimRuntime,
    store::{SimAlarm, SimStorage, output_gate},
    world::{Sim, call, secs},
};

/// The client app every simulated run belongs to
pub(crate) const APP: &str = "simapp";

/// How long the sweep waits for one run object
pub(crate) const OWNER_TIMEOUT: u64 = secs(2);

/// The most retries Cloudflare gives an alarm handler that keeps failing
const ALARM_RETRIES: u32 = 6;

/// The classes of the simulated app, covering every provider and GCP's provisioning models
pub(crate) const CLASSES: [&str; 8] = [
    "droplet",
    "metal",
    "lat",
    "spot",
    "gcp-spot",
    "gcp-od",
    "gcp-flex",
    "gcp-flex-q",
];

/// The configuration of the simulated app: one class per provider, shaped like the test
/// Worker's, each lease at most an hour, and an hourly cap a few machines fill
pub(crate) fn config(hourly_cap: CapacityLimit) -> MachinesConfig {
    let json = json!({
        "api_base": "https://machines.sim",
        "max_run_hours": 6,
        "max_machines_per_run": 4,
        "run_spend_cap_usd": "0.50",
        "classes": {
            "droplet": {
                "region": "nyc3",
                "size": "s-1vcpu-1gb",
                "image": "ubuntu-24-04-x64",
                "price_per_hour_usd": "0.02",
                "max_hours": 1,
            },
            "metal": {
                "provider": "phoenixnap",
                "server_type": "s2.c2.large",
                "locations": ["SEA", "NLD"],
                "os": "ubuntu/jammy",
                "ssh_key_ids": ["5fa54d1e91867c03a0a7b4a4"],
                "price_per_hour_usd": "0.02",
                "max_hours": 1,
            },
            "lat": {
                "provider": "latitude",
                "plan": "m4-metal-medium",
                "sites": ["DAL", "CHI"],
                "operating_system": "ubuntu_24_04_x64_lts",
                "price_per_hour_usd": "0.02",
                "max_hours": 1,
            },
            "spot": {
                "provider": "aws",
                "region": aws::REGION,
                "requirements": {
                    "architectures": ["x86_64", "arm64"],
                    "vcpus": { "min": 16, "max": 16 },
                    "memory_gib": { "min": 32, "max": 32 },
                    "local_storage": "excluded",
                    "min_network_gbps": 7,
                    "exclude_types": ["c6*", "c7gn*", "c8g*", "c8i*", "c9*"],
                },
                "root_volume_gib": 20,
                "spot_max_price_usd": "0.022",
                "price_per_hour_usd": "0.03",
                "max_hours": 1,
            },
            "gcp-spot": {
                "provider": "gcp",
                "machine_type": "n2-standard-4",
                "zones": ["us-central1-a", "us-east1-b"],
                "provisioning": "spot",
                "boot_disk_gib": 50,
                "price_per_hour_usd": "0.02",
                "max_hours": 1,
            },
            "gcp-od": {
                "provider": "gcp",
                "machine_type": "e2-standard-4",
                "zones": ["us-central1-a", "us-east1-b"],
                "provisioning": "on_demand",
                "boot_disk_gib": 50,
                "price_per_hour_usd": "0.02",
                "max_hours": 1,
            },
            "gcp-flex": {
                "provider": "gcp",
                "machine_type": "g2-standard-4",
                "zones": ["us-central1-a", "us-east1-b"],
                "provisioning": "flex_start",
                "boot_disk_gib": 100,
                "local_ssd_count": 1,
                "gvnic": true,
                "price_per_hour_usd": "0.03",
                "max_hours": 1,
            },
            "gcp-flex-q": {
                "provider": "gcp",
                "machine_type": "g2-standard-4",
                "zones": ["us-central1-a", "us-east1-b"],
                "provisioning": "flex_start",
                "flex_queue_secs": 300,
                "boot_disk_gib": 100,
                "price_per_hour_usd": "0.03",
                "max_hours": 1,
            },
        },
        "gcp_launch": {
            "project": gcp::PROJECT,
            "service_account_email": gcp::ACCOUNT,
            "network": "global/networks/cloudlease-machines",
            "vm_service_account": gcp::VM_ACCOUNT,
            "external_ip": true,
            "image": "projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64",
            "boot_disk_type": "pd-balanced",
        },
        "aws_launch": {
            aws::REGION: {
                "zones": [
                    { "zone": "us-east-1a", "subnet_id": "subnet-0123456789abcdef0" },
                    { "zone": "us-east-1b", "subnet_id": "subnet-0123456789abcdef1" },
                ],
                "images": {
                    "x86_64": { "image_id": "ami-0123456789abcdef0" },
                    "arm64": { "image_id": "ami-0123456789abcdef1", "root_device_name": "/dev/xvda" },
                },
                "launch_template_id": "lt-0123456789abcdef0",
                "launch_template_version": 3,
            },
        },
        "apps": { APP: { "classes": CLASSES } },
    });

    MachinesConfig::parse(&json.to_string(), hourly_cap).expect("a valid simulated config")
}

/// Everything a run object reaches beyond its storage and alarm
pub(crate) struct SimHost {
    sim: Sim,
    owner: OwnerId,
    runtime: SimRuntime,
    config: Rc<MachinesConfig>,
    sabotage: Option<Sabotage>,
}

impl SimHost {
    pub(crate) fn new(
        sim: &Sim,
        owner: &OwnerId,
        config: &Rc<MachinesConfig>,
        sabotage: Option<Sabotage>,
    ) -> Self {
        Self {
            sim: sim.clone(),
            owner: owner.clone(),
            runtime: SimRuntime { sim: sim.clone() },
            config: Rc::clone(config),
            sabotage,
        }
    }

    /// A call from this object to another object, which waits on the output gate and may
    /// fail before or after the callee acts
    async fn object_call(&self, label: String) -> Result<(), String> {
        output_gate(&self.sim, &self.owner).await;
        let delay = self.sim.borrow_mut().object_latency();

        call(&self.sim, delay, label, |world| match world.delivery() {
            Delivery::Ok => Ok(()),
            Delivery::Fail => Err("sim: object unreachable".to_owned()),
            Delivery::Lost => Err("sim: object answer lost".to_owned()),
        })
        .await
    }
}

impl Host for SimHost {
    type Runtime = SimRuntime;
    type Provider = SimProviders;
    type Gate = ObjectGate;

    fn runtime(&self) -> &SimRuntime {
        &self.runtime
    }

    fn config(&self) -> Result<MachinesConfig, ApiError> {
        Ok((*self.config).clone())
    }

    fn require_provider(&self, _name: &ClassName, _class: &MachineClass) -> Result<(), ApiError> {
        Ok(())
    }

    fn provider(&self) -> SimProviders {
        providers(&self.sim, Some(&self.owner))
    }

    fn gate(&self) -> Result<ObjectGate, String> {
        Ok(ObjectGate {
            gate: SimGate {
                sim: self.sim.clone(),
            },
            owner: self.owner.clone(),
            sabotage: self.sabotage,
        })
    }

    async fn index_run(&self, run: &IndexedRun) -> Result<(), String> {
        self.object_call(format!("index {}", run.run_id)).await
    }

    async fn notify(&self, alert: &Alert) {
        if let Err(error) = self.object_call(format!("alert {}", alert.title)).await {
            self.log(Level::Error, &format!("alert not sent: {error}"));
        }
    }

    fn random_bytes(&self) -> Result<[u8; 32], String> {
        let mut world = self.sim.borrow_mut();
        let mut bytes = [0_u8; 32];
        for chunk in bytes.chunks_mut(8) {
            chunk.copy_from_slice(&world.rng.next_u64().to_le_bytes());
        }

        Ok(bytes)
    }

    fn log(&self, level: Level, message: &str) {
        let level = match level {
            Level::Warn => "warn",
            Level::Error => "error",
        };
        self.sim
            .borrow_mut()
            .log(format!("{}: {level}: {message}", self.owner));
    }
}

/// One run object handler's dependencies
pub(crate) struct Object {
    sim: Sim,
    owner: OwnerId,
    host: SimHost,
    storage: SimStorage,
    alarm: SimAlarm,
}

impl Object {
    pub(crate) fn new(
        sim: &Sim,
        owner: &OwnerId,
        config: &Rc<MachinesConfig>,
        sabotage: Option<Sabotage>,
    ) -> Self {
        Self {
            sim: sim.clone(),
            owner: owner.clone(),
            host: SimHost::new(sim, owner, config, sabotage),
            storage: SimStorage {
                sim: sim.clone(),
                owner: owner.clone(),
            },
            alarm: SimAlarm {
                sim: sim.clone(),
                owner: owner.clone(),
                sabotage,
            },
        }
    }

    /// Serves one call and returns the answer once the writes before it are durable
    pub(crate) async fn handle(self, call: RunCall) -> Result<Reply, ApiError> {
        let answer = RunObject::new(&self.host, &self.storage, &self.alarm)
            .handle(call)
            .await;
        output_gate(&self.sim, &self.owner).await;

        answer
    }

    /// Runs the alarm handler, then frees the object for its next alarm
    ///
    /// Cloudflare retries a handler that fails, with backoff from two seconds, and may
    /// deliver one that succeeded again.
    pub(crate) async fn alarm(self) {
        let result = RunObject::new(&self.host, &self.storage, &self.alarm)
            .alarm()
            .await;
        output_gate(&self.sim, &self.owner).await;

        let mut world = self.sim.borrow_mut();
        let now = world.now;
        let repeat = world.alarm_faults && world.rng.chance(50);
        let repeat_after = world.rng.range(0, secs(5));
        let state = world.object(&self.owner);
        state.alarm_running = false;
        match result {
            Ok(()) => {
                state.alarm_failures = 0;
                if repeat {
                    state.extra_fires.insert(now + repeat_after);
                }
            }
            Err(error) => {
                state.alarm_failures += 1;
                if state.alarm_failures <= ALARM_RETRIES {
                    let backoff = secs(2) << (state.alarm_failures - 1);
                    state.extra_fires.insert(now + backoff);
                }
                world.log(format!("{}: alarm failed: {error}", self.owner));
            }
        }
        if repeat {
            world.stats.repeated_alarms += 1;
        }
    }
}

/// The run objects as the sweep reaches them
pub(crate) struct SimOwners {
    pub(crate) sim: Sim,
}

impl SweepOwners<MachineKind> for SimOwners {
    type Error = CallError;

    async fn ask(
        &self,
        owner: &OwnerId,
        query: &OwnerQuery<MachineKind>,
    ) -> Result<OwnerAnswer<MachineKind>, CallError> {
        let (there, back) = {
            let mut world = self.sim.borrow_mut();
            (world.object_latency(), world.object_latency())
        };
        let deadline = self.sim.borrow().now + OWNER_TIMEOUT;
        let reached = call(
            &self.sim,
            there.min(OWNER_TIMEOUT),
            format!("ask {owner}"),
            |world| matches!(world.delivery(), Delivery::Ok),
        )
        .await;
        if there > OWNER_TIMEOUT || !reached {
            return Err(CallError("owner unreachable"));
        }
        // an object that never existed has no holdings and claims nothing
        let exists = self.sim.borrow().objects.contains_key(owner);
        if exists {
            // the object answers from its storage, after the writes it read are durable
            output_gate(&self.sim, owner).await;
        }
        let answered = {
            let world = self.sim.borrow();
            let holdings: Vec<_> = world
                .objects
                .get(owner)
                .map(|state| state.memory.holdings.values().cloned().collect())
                .unwrap_or_default();
            answer(&holdings, query, world.clock())
        };
        let now = self.sim.borrow().now;
        if now + back > deadline {
            // the sweep stops waiting at its timeout, whatever comes back later
            let wait = deadline.saturating_sub(now);
            call(&self.sim, wait, format!("ask {owner} timed out"), |_| ()).await;
            return Err(CallError("owner did not answer in time"));
        }

        call(&self.sim, back, format!("answer {owner}"), move |world| {
            matches!(world.delivery(), Delivery::Ok)
        })
        .await
        .then_some(answered)
        .ok_or(CallError("owner answer lost"))
    }
}
