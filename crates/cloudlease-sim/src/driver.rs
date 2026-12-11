//! The seeded loop: generates client work, cron sweeps, reclaims, resets and weather,
//! delivers alarms, completes calls in time order, and checks the invariants after every
//! step

use std::{cell::RefCell, collections::BTreeMap, fmt, num::NonZeroU64, rc::Rc, time::Duration};

use cloudlease_core::{
    capacity::{AbsenceProof, CapacityLimit, ReleaseRequest},
    ids::{Generation, OwnerId},
};
use cloudlease_machines::{
    boot::{BootFile, BootPayload, Prepare},
    config::MachinesConfig,
    ids::{AppName, ClassName, Hostname, RequestId, RunId, RunName},
    object::Body,
    time::Timestamp,
    wire::{
        Caller, CreateMachineRequest, CreateRunRequest, ErrorCode, LeaseReleaseReason,
        ReleaseLeaseRequest, ReleaseRunRequest, RunAction, RunCall, RunReleaseReason,
    },
};
use cloudlease_provider::sweep::{ConfirmPolicy, run_sweep};

use crate::{
    Faults, Sabotage,
    api::providers,
    app::{APP, CLASSES, Object, SimOwners, config as app_config},
    check,
    client::Clients,
    exec::{Executor, Task},
    gate::{Gate, SimGate},
    http::SimRuntime,
    store::ObjectState,
    world::{Effect, Health, START, Sim, Stats, World, at, elapsed, mins, ms, secs},
};

/// The settings of one simulated run
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    /// How long clients keep opening runs and creating machines and the cloud keeps failing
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
    /// Runs clients opened
    pub runs: u64,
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
    /// Applies the settings a replay command carries, read through `var`: `DST_FAULTS` and
    /// `DST_SABOTAGE`, off when unset, and `DST_ACTIVE_MS` and `DST_DRAIN_MS`, left as they
    /// are when unset
    pub fn with_env(self, var: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let mut faults = Faults::default();
        for fault in var("DST_FAULTS").as_deref().unwrap_or_default().split(',') {
            match fault {
                "" => {}
                "id-read-lag" => faults.id_read_lag = true,
                "twin-creates" => faults.twin_creates = true,
                other => {
                    return Err(format!(
                        "DST_FAULTS knows only id-read-lag and twin-creates, not {other:?}"
                    ));
                }
            }
        }
        let sabotage = match var("DST_SABOTAGE").as_deref() {
            None | Some("") => None,
            Some("return-permit-on-release") => Some(Sabotage::ReturnPermitOnRelease),
            Some("keep-permits") => Some(Sabotage::KeepPermits),
            Some("alarm-never-earlier") => Some(Sabotage::AlarmNeverEarlier),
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
    ///
    /// It sets every setting [`Config::with_env`] reads, defaults and empty values too, so
    /// a setting exported in the shell cannot change the replay.
    #[must_use]
    pub fn replay_command(&self, seed: u64) -> String {
        let faults: Vec<&str> = [
            (self.faults.id_read_lag, "id-read-lag"),
            (self.faults.twin_creates, "twin-creates"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
        let sabotage = match self.sabotage {
            Some(Sabotage::ReturnPermitOnRelease) => "return-permit-on-release",
            Some(Sabotage::KeepPermits) => "keep-permits",
            Some(Sabotage::AlarmNeverEarlier) => "alarm-never-earlier",
            None => "",
        };

        format!(
            "DST_ACTIVE_MS={} DST_DRAIN_MS={} DST_FAULTS={} DST_SABOTAGE={sabotage} \
             DST_SEED={seed} cargo test -p cloudlease-sim --test dst -- --exact replay --nocapture",
            self.active.as_millis(),
            self.drain.as_millis(),
            faults.join(","),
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
    /// A client slot opens a run
    OpenRun(u64),
    /// A run's client asks for another machine
    NewMachine(OwnerId),
    /// A run's client releases it
    ReleaseRun(OwnerId),
    /// Machines whose servers came up boot
    Boot,
    /// A machine renews its lease
    Heartbeat(OwnerId, Generation),
    /// A machine's work ends and it or the client releases its lease
    ReleaseLease(OwnerId, Generation),
    Sweep,
    Reclaim,
    Weather,
    Reset,
}

/// A run a client opened
struct Run {
    slot: u64,
    run_id: RunId,
    deadline: u64,
    /// The client heard the run was created
    open: bool,
}

/// A machine whose server came up
struct Machine {
    /// It stops renewing, by crash or because its lease ended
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
    clients: Clients,
    events: BTreeMap<(u64, u64), Event>,
    next_event: u64,
    runs: BTreeMap<OwnerId, Run>,
    machines: BTreeMap<(OwnerId, Generation), Machine>,
    executor: Executor,
    active_until: u64,
    summary: Summary,
}

/// The hourly cap of a run, in the gate's cents per hour, so a few machines fill it
fn hourly_cap(world: &mut World) -> CapacityLimit {
    let cents = u16::try_from(world.rng.range(6, 16)).expect("a small cap");

    CapacityLimit::new(cents, u16::MAX).expect("a positive cap")
}

/// Runs one seeded simulation and checks it
pub fn run(seed: u64, config: &Config) -> Result<Summary, Failure> {
    let gate = Gate::new(CapacityLimit::new(1, 1).expect("one"));
    let mut world = World::new(seed, gate, config.faults, config.verbose);
    let cap = hourly_cap(&mut world);
    world.gate = Gate::new(cap);
    world.storage_faults = true;
    world.alarm_faults = true;
    world.http_faults = true;
    // by seed rather than by draw, so every other choice of the seed stays as it was
    world.spot_prices_refused = seed % 4 == 3;
    let slots = world.rng.range(1, 3);
    let machines_config: Rc<MachinesConfig> = Rc::new(app_config(cap));
    let sim = Rc::new(RefCell::new(world));
    let mut driver = Driver {
        clients: Clients {
            sim: sim.clone(),
            config: machines_config,
            sabotage: config.sabotage,
        },
        sim,
        config: config.clone(),
        events: BTreeMap::new(),
        next_event: 0,
        runs: BTreeMap::new(),
        machines: BTreeMap::new(),
        executor: Executor::default(),
        active_until: START + ms(config.active),
        summary: Summary::default(),
    };
    driver.log(format!(
        "seed {seed}: {slots} client slots, hourly cap {} cents",
        cap.get()
    ));

    for slot in 1..=slots {
        let delay = driver.random(0, mins(5));
        driver.schedule(delay, Event::OpenRun(slot));
    }
    driver.schedule(mins(5), Event::Sweep);
    driver.schedule(secs(30), Event::Boot);
    let delay = driver.random(mins(10), mins(90));
    driver.schedule(delay, Event::Reclaim);
    driver.schedule(0, Event::Weather);
    let delay = driver.random(mins(10), mins(120));
    driver.schedule(delay, Event::Reset);
    // the drain starts healthy whatever the weather was
    driver.schedule(ms(config.active), Event::Weather);

    let result = driver.run_loop(START + ms(config.active) + ms(config.drain));
    let outcome = {
        let world = driver.sim.borrow();
        result
            .and_then(|()| check::drained(&world, driver.executor.acquiring()))
            .map_err(|message| Failure {
                seed,
                replay: config.replay_command(seed),
                at: elapsed(world.now),
                message,
                trace: world.trace(),
            })
            .map(|()| Summary {
                resources: world.cloud.resources.len() as u64,
                stats: world.stats,
                ..driver.summary
            })
    };
    // break the World -> SharedGcp -> SimHttp -> Sim Rc cycle before returning
    driver.sim.borrow_mut().gcp_clients.clear();
    outcome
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

    fn log(&self, event: impl AsRef<str>) {
        self.sim.borrow_mut().log(event);
    }

    fn schedule(&mut self, delay: u64, event: Event) {
        let key = (self.now() + delay, self.next_event);
        self.next_event += 1;
        self.events.insert(key, event);
    }

    fn spawn(&mut self, label: String, effect: Effect, future: impl Future<Output = ()> + 'static) {
        self.executor.spawn(Task::new(label, effect, None, future));
    }

    /// Polls every task, moving handlers they started into the executor, until none is
    /// started anew
    fn poll(&mut self) {
        loop {
            self.executor.poll_all();
            let spawned: Vec<Task> = std::mem::take(&mut self.sim.borrow_mut().spawns);
            if spawned.is_empty() {
                return;
            }
            for task in spawned {
                self.executor.spawn(task);
            }
        }
    }

    /// Resets every object a failed flush reset, dropping its handlers
    fn apply_resets(&mut self) {
        let resets: Vec<OwnerId> = std::mem::take(&mut self.sim.borrow_mut().resets);
        for owner in resets {
            self.reset(&owner);
        }
    }

    fn reset(&mut self, owner: &OwnerId) {
        let cancelled = self.executor.cancel(owner);
        let mut world = self.sim.borrow_mut();
        world.reset_object(owner);
        world.log(format!(
            "{owner}: object reset, dropped {}",
            cancelled.join(", ")
        ));
    }

    fn run_loop(&mut self, end: u64) -> Result<(), String> {
        let mut alarm_started = None;
        loop {
            self.apply_resets();
            self.poll();
            self.apply_resets();
            self.summary.steps += 1;
            self.sim.borrow_mut().note_claimed_twins();
            {
                let world = self.sim.borrow();
                // a write that failed reset the object before the pass could store its expiries
                if let Some((owner, started, failed_writes)) = alarm_started.take()
                    && world.stats.failed_writes == failed_writes
                {
                    check::expired_first(&world, &owner, started)?;
                }
                check::step(&world)?;
            }

            let Some((time, next)) = self.next() else {
                return Ok(());
            };
            if time > end {
                let running: Vec<&str> = self.executor.running().collect();
                if !running.is_empty() {
                    // a sweep or alarm pass can be mid-flight at the deadline; it is
                    // harmless as long as the drained checks hold, which fail on anything
                    // that may still take a permit or create a resource
                    let line = format!("deadline with tasks running: {}", running.join(", "));
                    self.log(line);
                }
                return Ok(());
            }
            self.sim.borrow_mut().now = time;

            match next {
                Next::Op => self.sim.borrow_mut().complete_next(),
                Next::Alarm(owner) => {
                    let failed_writes = self.sim.borrow().stats.failed_writes;
                    if self.fire(&owner) {
                        alarm_started = Some((owner, time, failed_writes));
                    }
                }
                Next::Event(event) => self.dispatch(event),
            }
        }
    }

    /// Delivers `owner`'s alarm, or holds it back late; returns whether a handler started
    fn fire(&mut self, owner: &OwnerId) -> bool {
        let mut world = self.sim.borrow_mut();
        let now = world.now;
        let late = world.rng.range(secs(1), secs(60));
        let roll_late = world.alarm_faults && world.rng.chance(100);
        let state = world.object(owner);
        let extra = state
            .extra_fires
            .first()
            .copied()
            .filter(|fire| *fire <= now);
        if let Some(fire) = extra {
            // an early or repeated delivery leaves the set alarm as it is
            state.extra_fires.remove(&fire);
        } else if state.late_until.is_none() && roll_late {
            state.late_until = Some(now + late);
            world.stats.late_alarms += 1;
            world.log(format!("{owner}: alarm delivered late"));
            return false;
        } else {
            // the alarm is used up as its handler starts, and set again only by the handler
            state.late_until = None;
            state.durable.alarm = None;
            // a change still on its way to storage lands after the handler starts
            if state.memory.alarm_version == state.durable.alarm_version {
                state.memory.alarm = None;
            }
        }
        let state = world.object(owner);
        state.alarm_running = true;
        state.alarm_runs += 1;
        world.log(format!(
            "{owner}: alarm{}",
            if extra.is_some() { " (extra)" } else { "" }
        ));
        drop(world);
        let object = Object::new(&self.sim, owner, &self.clients.config, self.config.sabotage);
        self.executor.spawn(Task::new(
            format!("alarm {owner}"),
            Effect::Other,
            Some(owner.clone()),
            object.alarm(),
        ));

        true
    }

    /// Picks the earliest of the next call completion, alarm and event; calls first on a tie,
    /// then alarms, so a response that is due is seen before anything new starts
    fn next(&mut self) -> Option<(u64, Next)> {
        let world = self.sim.borrow();
        let now = world.now;
        let op = world.next_op_at().map(|time| (time, 0));
        let alarm = world
            .objects
            .iter()
            .filter_map(|(owner, state)| Some((state.next_fire(now)?, owner.clone())))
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
            Event::OpenRun(slot) => {
                if active {
                    self.open_run(slot);
                }
            }
            Event::NewMachine(owner) => {
                let Some(run) = self.runs.get(&owner) else {
                    return;
                };
                // a client asks for no machine its run deadline would cut short
                if !active || !run.open || now + mins(15) > run.deadline {
                    return;
                }
                self.new_machine(&owner);
                let delay = self.random(mins(1), mins(15));
                self.schedule(delay, Event::NewMachine(owner));
            }
            Event::ReleaseRun(owner) => self.release_run(&owner),
            Event::Boot => {
                self.boot();
                self.schedule(secs(30), Event::Boot);
            }
            Event::Heartbeat(owner, generation) => self.heartbeat(owner, generation),
            Event::ReleaseLease(owner, generation) => self.release_lease(&owner, generation),
            Event::Sweep => {
                self.summary.sweeps += 1;
                let sim = self.sim.clone();
                self.spawn("sweep".to_owned(), Effect::Other, sweep(sim));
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
            Event::Reset => {
                if !active {
                    return;
                }
                self.random_reset();
                let delay = self.random(mins(5), mins(60));
                self.schedule(delay, Event::Reset);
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
                if health == Health::Healthy && world.health != Health::Healthy {
                    world.healthy_since = world.now;
                }
                world.health = health;
                // the drain needs every write and alarm to stick so the run can finish
                world.storage_faults = active;
                world.alarm_faults = active;
                world.log(format!("weather: {health:?}"));
                drop(world);
                if active {
                    self.schedule(lasts, Event::Weather);
                }
            }
        }
    }

    fn request_id(&self) -> RequestId {
        let mut world = self.sim.borrow_mut();
        let high = world.rng.next_u64();
        let low = world.rng.next_u64();
        // a version 4 UUID, so it reads as one in a trace
        let value = (u128::from(high) << 64 | u128::from(low)) & !(0xf << 76) & !(0x3 << 62)
            | (0x4 << 76)
            | (0x2 << 62);

        RequestId::parse(&uuid_text(value)).expect("a valid request ID")
    }

    fn open_run(&mut self, slot: u64) {
        let app = AppName::parse(APP).expect("a valid app");
        let request_id = self.request_id();
        let run_id = RunId::derive(&app, request_id);
        let owner = run_id.owner().expect("a run ID names an owner");
        let now = self.now();
        let lifetime = self.random(mins(60), mins(5 * 60));
        let spend_cap_cents = if self.chance(300) {
            NonZeroU64::new(self.random(1, 4))
        } else {
            None
        };
        let class = CLASSES[self
            .sim
            .borrow_mut()
            .rng
            .index(CLASSES.len())
            .expect("classes")];
        let request = CreateRunRequest {
            request_id,
            name: RunName::parse(format!("slot{slot}")).expect("a valid run name"),
            class: ClassName::parse(class).expect("a valid class"),
            max_machines: u16::try_from(self.random(1, 4)).expect("a small count"),
            deadline_at: Timestamp(at(now + lifetime)),
            spend_cap_cents,
        };
        self.summary.runs += 1;
        self.sim
            .borrow_mut()
            .objects
            .insert(owner.clone(), ObjectState::default());
        self.runs.insert(
            owner.clone(),
            Run {
                slot,
                run_id: run_id.clone(),
                deadline: now + lifetime,
                open: false,
            },
        );
        self.log(format!(
            "slot{slot}: opens {owner} of {class} until +{}m",
            lifetime / 60_000
        ));

        // the run's client releases it before its deadline, or lets the deadline end it
        let release = self.random(mins(30), lifetime + mins(10));
        self.schedule(release, Event::ReleaseRun(owner.clone()));

        let clients = self.clients.clone();
        let label = format!("create run {owner}");
        let sim = self.sim.clone();
        self.spawn(label.clone(), Effect::Other, async move {
            let call = RunCall {
                caller: Caller::Client(app),
                run: run_id,
                action: RunAction::Create(request),
            };
            let created = retry(&clients, &owner, &label, call, Effect::Other, 5).await;
            let mut world = sim.borrow_mut();
            world.log(format!("{label}: {}", outcome(created.as_ref())));
            if created.is_some_and(|answer| answer.is_ok()) {
                world.opened.push(owner);
            }
        });
    }

    fn new_machine(&mut self, owner: &OwnerId) {
        let Some(run) = self.runs.get(owner) else {
            return;
        };
        let request_id = self.request_id();
        let number = self.summary.machines + 1;
        let request = CreateMachineRequest {
            request_id,
            hostname: Hostname::parse(format!("sim-{number}")).expect("a valid hostname"),
            boot: BootPayload {
                prepare: Prepare::default(),
                files: vec![BootFile {
                    path: "/etc/sim/config.toml".to_owned(),
                    mode: "0600".to_owned(),
                    content: "joined = true\n".to_owned(),
                }],
                run: vec![vec!["/bin/true".to_owned()]],
            },
            min_runtime_secs: None,
        };
        self.summary.machines += 1;
        let call = RunCall {
            caller: Caller::Client(AppName::parse(APP).expect("a valid app")),
            run: run.run_id.clone(),
            action: RunAction::CreateMachine(request),
        };
        let clients = self.clients.clone();
        let owner = owner.clone();
        let label = format!("create machine {number} of {owner}");
        let sim = self.sim.clone();
        let active_until = self.active_until;
        self.executor.spawn(Task::new(
            label.clone(),
            Effect::Acquires,
            None,
            async move {
                // a client retries a create with the same request ID while its run takes work
                let mut answered = None;
                for attempt in 1..=5 {
                    answered = clients
                        .send(&owner, &label, call.clone(), Effect::Acquires)
                        .await;
                    if !retryable(answered.as_ref()) || attempt == 5 {
                        break;
                    }
                    let wait = sim.borrow_mut().rng.range(secs(30), secs(90));
                    crate::world::call(&sim, wait, format!("{label} backs off"), |_| ()).await;
                    if sim.borrow().now >= active_until {
                        break;
                    }
                }
                let line = format!("{label}: {}", outcome(answered.as_ref()));
                sim.borrow_mut().log(line);
            },
        ));
    }

    fn release_run(&mut self, owner: &OwnerId) {
        let Some(run) = self.runs.get(owner) else {
            return;
        };
        let slot = run.slot;
        let call = RunCall {
            caller: Caller::Client(AppName::parse(APP).expect("a valid app")),
            run: run.run_id.clone(),
            action: RunAction::Release(ReleaseRunRequest {
                reason: RunReleaseReason::Requested,
            }),
        };
        let clients = self.clients.clone();
        let owner = owner.clone();
        let label = format!("release run {owner}");
        let sim = self.sim.clone();
        self.spawn(label.clone(), Effect::Other, async move {
            let released = retry(&clients, &owner, &label, call, Effect::Other, 5).await;
            let line = format!("{label}: {}", outcome(released.as_ref()));
            sim.borrow_mut().log(line);
        });
        if self.now() < self.active_until {
            let delay = self.random(mins(1), mins(10));
            self.schedule(delay, Event::OpenRun(slot));
        }
    }

    /// Starts a machine for every server that came up without one
    fn boot(&mut self) {
        let opened: Vec<OwnerId> = std::mem::take(&mut self.sim.borrow_mut().opened);
        for owner in opened {
            if let Some(run) = self.runs.get_mut(&owner) {
                run.open = true;
                let delay = self.random(0, mins(2));
                self.schedule(delay, Event::NewMachine(owner));
            }
        }

        let now = self.now();
        let servers: Vec<(OwnerId, Generation)> = self
            .sim
            .borrow()
            .cloud
            .live(now)
            .filter(|(_, resource)| {
                resource.tags.kind.is_machine()
                    && (resource.tags.kind
                        != cloudlease_machines::provider::MachineKind::GcpInstance
                        || crate::api::gcp::instance_status(now, &resource.wire) == "RUNNING")
            })
            .map(|(_, resource)| (resource.tags.owner.clone(), resource.tags.generation))
            .collect();
        for key in servers {
            if self.machines.contains_key(&key) {
                continue;
            }
            // some jobs outlive the longest lease and meet its hard deadline
            let lifetime = self.random(mins(2), mins(75));
            let boot = self.random(secs(20), mins(4));
            // a machine that dies stops renewing without releasing
            let releases = !self.chance(150);
            self.machines.insert(
                key.clone(),
                Machine {
                    alive: true,
                    stops_at: now + boot + lifetime,
                },
            );
            self.schedule(boot, Event::Heartbeat(key.0.clone(), key.1));
            if releases {
                self.schedule(boot + lifetime, Event::ReleaseLease(key.0, key.1));
            }
        }
    }

    /// The lease token's hash a machine booted with, which the object stored at admission
    fn token(&self, owner: &OwnerId, generation: Generation) -> Option<Caller> {
        let world = self.sim.borrow();
        let state = world.objects.get(owner)?;
        let admitted = state.memory.records.get(&generation)?.admitted()?;

        Some(Caller::Lease(admitted.token_hash))
    }

    fn heartbeat(&mut self, owner: OwnerId, generation: Generation) {
        let ended: Vec<_> = std::mem::take(&mut self.sim.borrow_mut().ended_machines);
        for key in ended {
            if let Some(machine) = self.machines.get_mut(&key) {
                machine.alive = false;
            }
        }
        let now = self.now();
        let key = (owner.clone(), generation);
        let Some(machine) = self.machines.get(&key) else {
            return;
        };
        if !machine.alive || now >= machine.stops_at {
            return;
        }
        // the machine runs on its server, so it renews only while that runs
        let runs = self.sim.borrow().cloud.live(now).any(|(_, resource)| {
            resource.tags.kind.is_machine()
                && resource.tags.owner == owner
                && resource.tags.generation == generation
        });
        if !runs {
            return;
        }
        if let (Some(caller), Some(run)) = (self.token(&owner, generation), self.runs.get(&owner)) {
            let call = RunCall {
                caller,
                run: run.run_id.clone(),
                action: RunAction::RenewLease(generation),
            };
            let clients = self.clients.clone();
            let label = format!("renew {owner}/{generation}");
            let sim = self.sim.clone();
            let owner = owner.clone();
            self.spawn(label.clone(), Effect::Other, async move {
                let renewed = clients.send(&owner, &label, call, Effect::Other).await;
                let ended = matches!(
                    &renewed,
                    Some(Err(error)) if error.code == ErrorCode::LeaseEnded
                );
                let mut world = sim.borrow_mut();
                world.log(format!("{label}: {}", outcome(renewed.as_ref())));
                if ended {
                    world.ended_machines.push((owner, generation));
                }
            });
        }
        // now and then a heartbeat comes too late and the lease lapses
        let delay = if self.chance(30) {
            self.random(secs(100), secs(200))
        } else {
            self.random(secs(20), secs(70))
        };
        self.schedule(delay, Event::Heartbeat(owner, generation));
    }

    fn release_lease(&mut self, owner: &OwnerId, generation: Generation) {
        let alive = self
            .machines
            .get(&(owner.clone(), generation))
            .is_some_and(|machine| machine.alive);
        let Some(run) = self.runs.get(owner) else {
            return;
        };
        if !alive {
            return;
        }
        // the machine releases its own lease when its work is done, or the client does
        let caller = if self.chance(500) {
            self.token(owner, generation)
        } else {
            Some(Caller::Client(AppName::parse(APP).expect("a valid app")))
        };
        let Some(caller) = caller else {
            return;
        };
        let call = RunCall {
            caller,
            run: run.run_id.clone(),
            action: RunAction::ReleaseLease(
                generation,
                ReleaseLeaseRequest {
                    reason: LeaseReleaseReason::Done,
                },
            ),
        };
        let clients = self.clients.clone();
        let label = format!("release {owner}/{generation}");
        let sim = self.sim.clone();
        let owner = owner.clone();
        let sabotage = self.config.sabotage;
        self.spawn(label.clone(), Effect::Other, async move {
            let released = retry(&clients, &owner, &label, call, Effect::Other, 3).await;
            let mut world = sim.borrow_mut();
            world.log(format!("{label}: {}", outcome(released.as_ref())));
            let accepted = matches!(&released, Some(Ok(reply)) if reply.status == 202);
            if accepted && sabotage == Some(Sabotage::ReturnPermitOnRelease) {
                // the sabotaged app returns the permit as soon as the lease is released
                let permit = world
                    .objects
                    .get(&owner)
                    .and_then(|state| state.memory.records.get(&generation))
                    .and_then(|record| record.admitted())
                    .map(|admitted| admitted.permit.clone());
                if let Some(permit_id) = permit {
                    world.gate.release(&ReleaseRequest {
                        permit_id,
                        owner_id: owner.clone(),
                        generation,
                        owner_absent: AbsenceProof,
                    });
                }
            }
        });
    }

    /// Resets a random run object mid-flight, as a deploy or eviction does
    fn random_reset(&mut self) {
        let owners: Vec<OwnerId> = self.sim.borrow().objects.keys().cloned().collect();
        let busy: Vec<OwnerId> = owners
            .iter()
            .filter(|owner| self.executor.busy(owner))
            .cloned()
            .collect();
        // a reset matters most mid-flight, so it usually hits an object with a handler running
        let pool = if !busy.is_empty() && self.chance(800) {
            busy
        } else {
            owners
        };
        let index = self.sim.borrow_mut().rng.index(pool.len());
        if let Some(index) = index {
            let owner = pool[index].clone();
            self.reset(&owner);
        }
    }

    /// Takes back a random running server, as EC2 does with Spot capacity
    fn reclaim(&mut self) {
        let mut world = self.sim.borrow_mut();
        let now = world.now;
        let servers: Vec<_> = world
            .cloud
            .live(now)
            .filter(|(_, resource)| resource.tags.kind.is_machine())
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
        if let Some(machine) = self.machines.get_mut(&(owner, generation)) {
            machine.alive = false;
        }
    }
}

/// Sends a call until it is answered with anything but a retryable error, at most
/// `attempts` times
async fn retry(
    clients: &Clients,
    owner: &OwnerId,
    label: &str,
    call: RunCall,
    effect: Effect,
    attempts: u32,
) -> crate::client::Answered {
    let mut answered = None;
    for attempt in 1..=attempts {
        answered = clients.send(owner, label, call.clone(), effect).await;
        if !retryable(answered.as_ref()) || attempt == attempts {
            break;
        }
        let wait = clients.sim.borrow_mut().rng.range(secs(20), secs(60));
        crate::world::call(&clients.sim, wait, format!("{label} backs off"), |_| ()).await;
    }

    answered
}

fn retryable(
    answered: Option<
        &Result<cloudlease_machines::object::Reply, cloudlease_machines::wire::ApiError>,
    >,
) -> bool {
    match answered {
        None => true,
        Some(Ok(_)) => false,
        Some(Err(error)) => error.code.retryable(),
    }
}

fn outcome(
    answered: Option<
        &Result<cloudlease_machines::object::Reply, cloudlease_machines::wire::ApiError>,
    >,
) -> String {
    match answered {
        None => "no answer".to_owned(),
        Some(Ok(reply)) => match &reply.body {
            Body::Run(view) => format!("{} run {:?}", reply.status, view.state),
            Body::Lease(view) => format!("{} lease {}", reply.status, view.lease_id),
            Body::Renew(_) => format!("{} renewed", reply.status),
        },
        Some(Err(error)) => format!("{} {}", error.code.as_str(), error.message),
    }
}

fn uuid_text(value: u128) -> String {
    let hex = format!("{value:032x}");

    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

async fn sweep(sim: Sim) {
    let cloud = providers(&sim, None);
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
                "sweep: {} managed, {} deletes, {} owners failed, {} unlisted, permits released {:?}",
                report.managed,
                report.deletes.len(),
                report.owners_failed.len(),
                report.unlisted.len(),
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
