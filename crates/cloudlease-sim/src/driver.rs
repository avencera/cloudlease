//! The seeded loop: generates client work, cron sweeps, reclaims and provider weather,
//! completes calls in time order, and checks the invariants after every step

use std::{cell::RefCell, collections::BTreeMap, fmt, rc::Rc, time::Duration};

use cloudlease_core::{
    capacity::{CapacityLimit, PermitUnits},
    ids::{Generation, OwnerId},
};
use cloudlease_provider::sweep::{ConfirmPolicy, run_sweep};

use crate::{
    Faults, Sabotage, check,
    cloud::{SimCloud, SimRuntime},
    gate::{Gate, SimGate},
    owner::{App, OwnerState, SimOwners},
    world::{Health, START, Sim, Stats, World, at, elapsed, mins, ms, secs},
};

/// The settings of one simulated run
#[derive(Clone, Debug)]
pub struct Config {
    /// How long clients keep creating machines and the cloud keeps failing
    pub active: Duration,
    /// How long the run continues afterwards, with no new work and a healthy cloud, before
    /// the drained checks
    pub drain: Duration,
    /// Prints every event to standard error as it happens
    pub verbose: bool,
    /// A deliberate bug in the simulated app, to show the checks catch it
    pub sabotage: Option<Sabotage>,
    /// Faults beyond the provider contract cloudlease relies on
    pub faults: Faults,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            active: Duration::from_secs(6 * 60 * 60),
            drain: Duration::from_secs(4 * 60 * 60),
            verbose: false,
            sabotage: None,
            faults: Faults::default(),
        }
    }
}

/// What a passing run did, so a test can tell an idle run from a busy one
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Summary {
    /// Machines clients asked for
    pub machines: u64,
    /// Resources the cloud created, including those whose create response was lost
    pub resources: u64,
    /// Sweeps started
    pub sweeps: u64,
    /// Steps the driver took
    pub steps: u64,
    /// How often each fault path ran
    pub stats: Stats,
}

impl Config {
    /// Applies the settings a replay command carries, read through `var`: `DST_FAULTS`,
    /// `DST_SABOTAGE`, and `DST_ACTIVE_MS` and `DST_DRAIN_MS` for non-default durations
    pub fn with_env(self, var: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let faults = match var("DST_FAULTS").as_deref() {
            None | Some("") => Faults::default(),
            Some("id-read-lag") => Faults { id_read_lag: true },
            Some(other) => return Err(format!("DST_FAULTS knows only id-read-lag, not {other:?}")),
        };
        let sabotage = match var("DST_SABOTAGE").as_deref() {
            None | Some("") => None,
            Some("return-permit-on-release") => Some(Sabotage::ReturnPermitOnRelease),
            Some("keep-permits") => Some(Sabotage::KeepPermits),
            Some(other) => return Err(format!("unknown DST_SABOTAGE {other:?}")),
        };
        let millis = |name: &str, default: Duration| match var(name) {
            None => Ok(default),
            Some(value) => value
                .parse()
                .map(Duration::from_millis)
                .map_err(|_| format!("{name} must be whole milliseconds, not {value:?}")),
        };

        Ok(Self {
            active: millis("DST_ACTIVE_MS", self.active)?,
            drain: millis("DST_DRAIN_MS", self.drain)?,
            faults,
            sabotage,
            ..self
        })
    }

    /// The command that replays `seed` under this configuration with every event printed
    #[must_use]
    pub fn replay_command(&self, seed: u64) -> String {
        let default = Self::default();
        let mut settings = String::new();
        if self.active != default.active {
            settings.push_str(&format!("DST_ACTIVE_MS={} ", self.active.as_millis()));
        }
        if self.drain != default.drain {
            settings.push_str(&format!("DST_DRAIN_MS={} ", self.drain.as_millis()));
        }
        if self.faults.id_read_lag {
            settings.push_str("DST_FAULTS=id-read-lag ");
        }
        match self.sabotage {
            Some(Sabotage::ReturnPermitOnRelease) => {
                settings.push_str("DST_SABOTAGE=return-permit-on-release ");
            }
            Some(Sabotage::KeepPermits) => settings.push_str("DST_SABOTAGE=keep-permits "),
            None => {}
        }

        format!(
            "{settings}DST_SEED={seed} cargo test -p cloudlease-sim --test dst -- --exact replay --nocapture"
        )
    }
}

/// A broken invariant and how to replay it
#[derive(Clone, Debug)]
pub struct Failure {
    /// The seed that reproduces it
    pub seed: u64,
    /// The command that replays it
    pub replay: String,
    /// The simulated time it broke at, since the start
    pub at: String,
    /// The invariant and how it broke
    pub message: String,
    /// The events just before
    pub trace: Vec<String>,
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            formatter,
            "seed {} broke an invariant at {}: {}",
            self.seed, self.at, self.message
        )?;
        writeln!(formatter, "replay: {}", self.replay)?;
        writeln!(formatter, "last events:")?;
        for line in &self.trace {
            writeln!(formatter, "  {line}")?;
        }

        Ok(())
    }
}

#[derive(Clone, Debug)]
enum Event {
    StartMachine(OwnerId),
    Heartbeat(OwnerId, Generation),
    Release(OwnerId, Generation),
    Sweep,
    Reclaim,
    Weather,
    Crash,
}

/// A client running on a machine
struct Client {
    alive: bool,
    stops_at: u64,
}

/// What the driver does next
enum Next {
    Op,
    Alarm(OwnerId),
    Event(Event),
}

struct Driver {
    sim: Sim,
    config: Config,
    events: BTreeMap<(u64, u64), Event>,
    next_event: u64,
    clients: BTreeMap<(OwnerId, Generation), Client>,
    generations: BTreeMap<OwnerId, Generation>,
    executor: crate::exec::Executor,
    active_until: u64,
    summary: Summary,
}

/// Runs one seeded simulation and checks it
pub fn run(seed: u64, config: &Config) -> Result<Summary, Failure> {
    let gate = Gate::new(CapacityLimit::new(1, 1).expect("one"));
    let mut world = World::new(seed, gate, config.faults, config.verbose);
    let limit = u16::try_from(world.rng.range(3, 8)).expect("a small limit");
    world.gate = Gate::new(CapacityLimit::new(limit, u16::MAX).expect("a positive limit"));
    let owners = world.rng.range(1, 3);
    let mut driver = Driver {
        sim: Rc::new(RefCell::new(world)),
        config: config.clone(),
        events: BTreeMap::new(),
        next_event: 0,
        clients: BTreeMap::new(),
        generations: BTreeMap::new(),
        executor: crate::exec::Executor::default(),
        active_until: START + ms(config.active),
        summary: Summary::default(),
    };
    driver
        .sim
        .borrow_mut()
        .log(format!("seed {seed}: {owners} owners, limit {limit}"));

    for index in 1..=owners {
        let owner = OwnerId::parse(format!("run{index}")).expect("a valid owner ID");
        driver
            .sim
            .borrow_mut()
            .owners
            .insert(owner.clone(), OwnerState::default());
        let delay = driver.random(0, mins(5));
        driver.schedule(delay, Event::StartMachine(owner));
    }
    driver.schedule(mins(5), Event::Sweep);
    let delay = driver.random(mins(10), mins(90));
    driver.schedule(delay, Event::Reclaim);
    driver.schedule(0, Event::Weather);
    let delay = driver.random(mins(10), mins(120));
    driver.schedule(delay, Event::Crash);
    // the drain starts healthy whatever the weather was
    driver.schedule(ms(config.active), Event::Weather);

    let result = driver.run_loop(START + ms(config.active) + ms(config.drain));
    let world = driver.sim.borrow();
    result
        .and_then(|()| check::drained(&world, driver.executor.acquiring()))
        .map_err(|message| Failure {
            seed,
            replay: config.replay_command(seed),
            at: elapsed(world.now),
            message,
            trace: world.trace(),
        })?;

    Ok(Summary {
        resources: world.cloud.resources.len() as u64,
        stats: world.stats,
        ..driver.summary
    })
}

impl Driver {
    fn random(&self, low: u64, high: u64) -> u64 {
        self.sim.borrow_mut().rng.range(low, high)
    }

    fn chance(&self, per_mille: u64) -> bool {
        self.sim.borrow_mut().rng.chance(per_mille)
    }

    fn now(&self) -> u64 {
        self.sim.borrow().now
    }

    fn schedule(&mut self, delay: u64, event: Event) {
        let key = (self.now() + delay, self.next_event);
        self.next_event += 1;
        self.events.insert(key, event);
    }

    fn app(&self, owner: &OwnerId) -> App {
        App::new(&self.sim, owner, self.config.sabotage)
    }

    fn run_loop(&mut self, end: u64) -> Result<(), String> {
        let mut alarm_started = None;
        loop {
            self.executor.poll_all();
            self.summary.steps += 1;
            {
                let world = self.sim.borrow();
                if let Some((owner, started)) = alarm_started.take() {
                    check::expired_first(&world, &owner, started)?;
                }
                check::step(&world)?;
            }

            let Some((time, next)) = self.next() else {
                return Ok(());
            };
            if time > end {
                let world = self.sim.borrow();
                let running: Vec<&str> = self.executor.running().collect();
                if !running.is_empty() || world.ops_in_flight() > 0 {
                    // a sweep or alarm pass can be mid-flight at the deadline; it is
                    // harmless as long as the drained checks hold, which fail on anything
                    // that may still take a permit or create a resource
                    drop(world);
                    self.sim.borrow_mut().log(format!(
                        "deadline with tasks running: {}",
                        running.join(", ")
                    ));
                }
                return Ok(());
            }
            self.sim.borrow_mut().now = time;

            match next {
                Next::Op => self.sim.borrow_mut().complete_next(),
                Next::Alarm(owner) => {
                    let mut world = self.sim.borrow_mut();
                    let state = world.owners.get_mut(&owner).expect("the owner exists");
                    state.alarm = None;
                    state.alarm_running = true;
                    world.log(format!("{owner}: alarm"));
                    drop(world);
                    alarm_started = Some((owner.clone(), time));
                    self.executor
                        .spawn(format!("alarm {owner}"), self.app(&owner).alarm());
                }
                Next::Event(event) => self.dispatch(event),
            }
        }
    }

    /// Picks the earliest of the next call completion, alarm and event; calls first on a tie,
    /// then alarms, so a response that is due is seen before anything new starts
    fn next(&mut self) -> Option<(u64, Next)> {
        let world = self.sim.borrow();
        let now = world.now;
        let op = world.next_op_at().map(|time| (time, 0));
        let alarm = world
            .owners
            .iter()
            .filter(|(_, state)| !state.alarm_running)
            .filter_map(|(owner, state)| state.alarm.map(|alarm| (alarm.max(now), owner.clone())))
            .min();
        drop(world);
        let event = self
            .events
            .first_key_value()
            .map(|((time, _), _)| (*time, 2));

        let earliest = [op, alarm.as_ref().map(|(time, _)| (*time, 1)), event]
            .into_iter()
            .flatten()
            .min()?;
        let next = match earliest.1 {
            0 => Next::Op,
            1 => Next::Alarm(alarm.expect("an alarm").1),
            _ => Next::Event(self.events.pop_first().expect("an event").1),
        };

        Some((earliest.0, next))
    }

    fn dispatch(&mut self, event: Event) {
        let now = self.now();
        let active = now < self.active_until;
        match event {
            Event::StartMachine(owner) => {
                if !active {
                    return;
                }
                let running = self
                    .clients
                    .iter()
                    .filter(|((client_owner, _), client)| {
                        client_owner == &owner && client.alive && client.stops_at > now
                    })
                    .count();
                if running < 3 {
                    self.start_machine(&owner);
                }
                let delay = self.random(mins(1), mins(15));
                self.schedule(delay, Event::StartMachine(owner));
            }
            Event::Heartbeat(owner, generation) => {
                let Some(client) = self.clients.get(&(owner.clone(), generation)) else {
                    return;
                };
                if !client.alive || now >= client.stops_at {
                    return;
                }
                // the client runs on the server, so it heartbeats only while that runs
                let runs = self.sim.borrow().cloud.live(now).any(|(_, resource)| {
                    resource.tags.kind.is_billed()
                        && resource.tags.owner == owner
                        && resource.tags.generation == generation
                });
                if runs {
                    self.executor.spawn(
                        format!("renew {owner}/{generation}"),
                        self.app(&owner).renew(generation),
                    );
                }
                // now and then a heartbeat comes too late and the lease lapses
                let delay = if self.chance(30) {
                    self.random(secs(100), secs(200))
                } else {
                    self.random(secs(20), secs(70))
                };
                self.schedule(delay, Event::Heartbeat(owner, generation));
            }
            Event::Release(owner, generation) => {
                let alive = self
                    .clients
                    .get(&(owner.clone(), generation))
                    .is_some_and(|client| client.alive);
                if alive {
                    self.executor.spawn(
                        format!("release {owner}/{generation}"),
                        self.app(&owner).release(generation),
                    );
                }
            }
            Event::Sweep => {
                self.summary.sweeps += 1;
                self.executor
                    .spawn("sweep".to_owned(), sweep(self.sim.clone()));
                self.schedule(mins(5), Event::Sweep);
            }
            Event::Reclaim => {
                if !active {
                    return;
                }
                self.reclaim();
                let delay = self.random(mins(10), mins(90));
                self.schedule(delay, Event::Reclaim);
            }
            Event::Crash => {
                if !active {
                    return;
                }
                self.crash();
                let delay = self.random(mins(5), mins(60));
                self.schedule(delay, Event::Crash);
            }
            Event::Weather => {
                let (health, lasts) = if active {
                    match self.random(0, 9) {
                        0..=6 => (Health::Healthy, self.random(mins(10), mins(90))),
                        7 | 8 => (Health::Degraded, self.random(mins(5), mins(30))),
                        _ => (Health::Down, self.random(mins(2), mins(40))),
                    }
                } else {
                    (Health::Healthy, 0)
                };
                let mut world = self.sim.borrow_mut();
                world.health = health;
                world.log(format!("weather: {health:?}"));
                drop(world);
                if active {
                    self.schedule(lasts, Event::Weather);
                }
            }
        }
    }

    fn start_machine(&mut self, owner: &OwnerId) {
        let generation = self
            .generations
            .get(owner)
            .map_or(Some(Generation::FIRST), |last| last.next())
            .expect("generations stay in range");
        self.generations.insert(owner.clone(), generation);
        self.summary.machines += 1;
        let units = PermitUnits::new(u16::try_from(self.random(1, 2)).expect("one or two"))
            .expect("positive units");
        self.executor.spawn_acquiring(
            format!("create {owner}/{generation}"),
            self.app(owner).create_machine(generation, units),
        );

        let now = self.now();
        // some jobs outlive the longest lease and meet its hard deadline
        let lifetime = self.random(mins(2), mins(75));
        let boot = self.random(secs(30), mins(6));
        // a client that dies stops heartbeating without releasing
        let releases = !self.chance(150);
        self.clients.insert(
            (owner.clone(), generation),
            Client {
                alive: true,
                stops_at: now + lifetime,
            },
        );
        self.schedule(boot, Event::Heartbeat(owner.clone(), generation));
        if releases {
            self.schedule(lifetime, Event::Release(owner.clone(), generation));
        }
    }

    /// Resets a random owner object mid-flight, as a deploy or eviction does: its request
    /// and alarm handlers stop at their current await, its storage stays, and an
    /// interrupted alarm runs again
    fn crash(&mut self) {
        let mut world = self.sim.borrow_mut();
        // a reset matters most mid-flight, so it usually hits an owner with a handler running
        let busy: Vec<OwnerId> = world
            .owners
            .keys()
            .filter(|owner| {
                self.executor
                    .running()
                    .any(|label| label.contains(&format!(" {owner}")))
            })
            .cloned()
            .collect();
        let owners: Vec<OwnerId> = if !busy.is_empty() && world.rng.chance(800) {
            busy
        } else {
            world.owners.keys().cloned().collect()
        };
        let Some(index) = world.rng.index(owners.len()) else {
            return;
        };
        let owner = owners[index].clone();
        drop(world);
        let prefix = format!(" {owner}");
        let cancelled = self
            .executor
            .cancel(|label| label.contains(&format!("{prefix}/")) || label.ends_with(&prefix));
        let mut world = self.sim.borrow_mut();
        let now = world.now;
        let state = world.owners.get_mut(&owner).expect("the owner exists");
        if state.alarm_running {
            state.alarm_running = false;
            // Cloudflare retries an interrupted alarm, first after two seconds
            let retry = now + secs(2);
            state.alarm = Some(state.alarm.map_or(retry, |alarm| alarm.min(retry)));
        }
        world.stats.crashes += 1;
        world.log(format!(
            "{owner}: object reset, dropped {}",
            cancelled.join(", ")
        ));
    }

    /// Takes back a random running server, as EC2 does with Spot capacity
    fn reclaim(&mut self) {
        let mut world = self.sim.borrow_mut();
        let now = world.now;
        let servers: Vec<_> = world
            .cloud
            .live(now)
            .filter(|(_, resource)| resource.tags.kind.is_billed())
            .map(|(id, resource)| {
                (
                    id.clone(),
                    resource.tags.owner.clone(),
                    resource.tags.generation,
                )
            })
            .collect();
        let Some(index) = world.rng.index(servers.len()) else {
            return;
        };
        let (id, owner, generation) = servers[index].clone();
        if let Some(resource) = world.cloud.resources.get_mut(&id) {
            resource.gone_at = Some(now);
        }
        world.stats.reclaims += 1;
        world.log(format!("cloud: reclaimed {id} of {owner}/{generation}"));
        drop(world);
        if let Some(client) = self.clients.get_mut(&(owner, generation)) {
            client.alive = false;
        }
    }
}

async fn sweep(sim: Sim) {
    let cloud = SimCloud { sim: sim.clone() };
    let runtime = SimRuntime { sim: sim.clone() };
    let owners = SimOwners { sim: sim.clone() };
    let gate = SimGate { sim: sim.clone() };
    let now = at(sim.borrow().now);

    let report = run_sweep(
        &cloud,
        &runtime,
        &owners,
        Some(&gate),
        ConfirmPolicy::default(),
        now,
    )
    .await;
    let mut world = sim.borrow_mut();
    let line = match report {
        Ok(report) => {
            world.stats.sweep_deletes += report.deletes.len() as u64;
            world.stats.sweep_released += report.released_permits.len() as u64;
            format!(
                "sweep: {} managed, {} deletes, {} owners failed, permits released {:?}",
                report.managed,
                report.deletes.len(),
                report.owners_failed.len(),
                report
                    .released_permits
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            )
        }
        Err(error) => format!("sweep: inventory failed: {error}"),
    };
    world.log(line);
}
