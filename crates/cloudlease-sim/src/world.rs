//! The simulated world: a compressed clock, the fake cloud, the gate, every owner's state, and
//! the calls in flight between them
//!
//! Everything a task can observe lives here behind one `Rc<RefCell<_>>`, and every call that
//! crosses a network boundary is an [`Op`] that completes at a seeded time. The driver
//! completes ops one at a time in time order, so a run is a pure function of its seed.

use std::{
    any::Any,
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    future::Future,
    marker::PhantomData,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
    time::Duration,
};

use cloudlease_core::{
    holding::{HoldingState, Slot},
    ids::{Generation, OwnerId},
    time::UnixMillis,
};

use cloudlease_machines::{object::Reply, wire::ApiError};

use crate::{Faults, cloud::Cloud, exec::Task, gate::Gate, rng::Rng, store::ObjectState};

/// The shared world every task holds
pub(crate) type Sim = Rc<RefCell<World>>;

/// When the simulated clock starts, late 2027, so ceilings and deadlines look like real ones
pub(crate) const START: u64 = 1_820_000_000_000;

/// How many recent events a failure report shows
const TRACE_TAIL: usize = 80;

/// How well the fake cloud is working
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Health {
    /// Rare errors and lost responses
    Healthy,
    /// Frequent errors and lost responses
    Degraded,
    /// Every call fails
    Down,
}

/// A count for each provider the simulated app creates with
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PerProvider {
    /// DigitalOcean droplets
    pub digitalocean: u64,
    /// phoenixNAP servers
    pub phoenixnap: u64,
    /// Latitude.sh servers and user data records
    pub latitude: u64,
    /// EC2 Spot instances
    pub ec2: u64,
    /// GCP Compute Engine VMs
    pub gcp: u64,
}

impl PerProvider {
    /// The count across every provider
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.digitalocean + self.phoenixnap + self.latitude + self.ec2 + self.gcp
    }

    pub(crate) fn add(&mut self, provider: &str) {
        let count = match provider {
            "digitalocean" => &mut self.digitalocean,
            "phoenixnap" => &mut self.phoenixnap,
            "latitude" => &mut self.latitude,
            "ec2" => &mut self.ec2,
            "gcp" => &mut self.gcp,
            other => panic!("no count for provider {other}"),
        };
        *count += 1;
    }
}

/// How often the run went down each fault path, so a test can show they are exercised
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stats {
    /// Creates of a billed resource the provider made but whose response was lost to a reset
    /// or a timeout, by provider
    pub lost_creates: PerProvider,
    /// Provider requests the network delivered twice
    pub duplicated_requests: u64,
    /// Creates delivered twice that made two resources for one generation, by provider
    pub twin_creates: PerProvider,
    /// Provider requests answered 429 with a `Retry-After`
    pub rate_limited: u64,
    /// Billed creates refused for stock, counted per place refused
    pub out_of_stock: u64,
    /// Servers the cloud took back
    pub reclaims: u64,
    /// Resources the sweep deleted
    pub sweep_deletes: u64,
    /// Suspect permits the sweep released
    pub sweep_released: u64,
    /// Gate acquires and releases that acted but lost their answer; a lost snapshot never
    /// acted, so it is a failed call
    pub lost_gate_answers: u64,
    /// Run objects reset mid-flight, by an eviction or a failed flush
    pub resets: u64,
    /// Resets that lost writes not yet flushed
    pub lost_writes: u64,
    /// Storage writes and alarm changes that failed
    pub failed_writes: u64,
    /// Write batches that failed to commit and reset their object
    pub failed_flushes: u64,
    /// Alarm handlers a reset interrupted after they committed an alarm change, which then
    /// stands instead of a retry
    pub unretried_alarms: u64,
    /// Alarms that fired at a time they had since been moved from
    pub early_alarms: u64,
    /// Alarms delivered late
    pub late_alarms: u64,
    /// Completed alarm handlers delivered again
    pub repeated_alarms: u64,
    /// Client calls a run object answered that the client never heard back from
    pub lost_answers: u64,
}

/// What a call does to the world when it completes, returning its typed result
type Apply = Box<dyn FnOnce(&mut World) -> Box<dyn Any>>;

/// Whether a call or task can still bring a permit or a resource into being
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Effect {
    /// It may take a gate permit or create a cloud resource
    Acquires,
    /// It only reads, renews, releases or deletes
    Other,
}

/// One call in flight, applied to the world when it completes
struct Op {
    label: String,
    effect: Effect,
    apply: Apply,
}

pub(crate) struct World {
    pub(crate) now: u64,
    pub(crate) rng: Rng,
    pub(crate) health: Health,
    pub(crate) faults: Faults,
    pub(crate) cloud: Cloud,
    pub(crate) gate: Gate,
    /// Every run object, by owner
    pub(crate) objects: BTreeMap<OwnerId, ObjectState>,
    /// Live isolate GCP adapters keyed by owner (or `None` for the sweep), dropped on reset
    /// and cleared when a run finishes
    pub(crate) gcp_clients: BTreeMap<Option<OwnerId>, crate::api::gcp::SharedGcp>,
    /// Objects a failed write or flush reset, which the driver resets before polling again
    pub(crate) resets: Vec<OwnerId>,
    /// Runs whose clients heard they were created, for the driver to start using
    pub(crate) opened: Vec<OwnerId>,
    /// Machines told their lease ended, which stop renewing
    pub(crate) ended_machines: Vec<(OwnerId, Generation)>,
    /// When the weather last turned healthy, after which the sweep runs again
    pub(crate) healthy_since: u64,
    /// Whether storage writes and flushes may fail
    pub(crate) storage_faults: bool,
    /// Whether alarms may fire late, early or twice
    pub(crate) alarm_faults: bool,
    /// Whether provider requests may fail, lose their answer or arrive twice
    pub(crate) http_faults: bool,
    /// Whether EC2 refuses `DescribeSpotPriceHistory`, as for a policy without the permission
    pub(crate) spot_prices_refused: bool,
    /// Breaches a task noticed itself
    pub(crate) violations: Vec<String>,
    /// Handlers a task started, which the driver moves into the executor
    pub(crate) spawns: Vec<Task>,
    /// Answers of run object handlers not yet read by their clients
    pub(crate) answers: BTreeMap<u64, Result<Reply, ApiError>>,
    next_answer: u64,
    /// How often the fault paths ran
    pub(crate) stats: Stats,
    ops: BTreeMap<(u64, u64), Op>,
    results: BTreeMap<u64, Box<dyn Any>>,
    next_op: u64,
    trace: VecDeque<String>,
    verbose: bool,
}

impl World {
    pub(crate) fn new(seed: u64, gate: Gate, faults: Faults, verbose: bool) -> Self {
        Self {
            now: START,
            rng: Rng::new(seed),
            health: Health::Healthy,
            faults,
            cloud: Cloud::default(),
            gate,
            objects: BTreeMap::new(),
            gcp_clients: BTreeMap::new(),
            resets: Vec::new(),
            opened: Vec::new(),
            ended_machines: Vec::new(),
            healthy_since: START,
            storage_faults: false,
            alarm_faults: false,
            http_faults: false,
            spot_prices_refused: false,
            violations: Vec::new(),
            spawns: Vec::new(),
            answers: BTreeMap::new(),
            next_answer: 0,
            stats: Stats::default(),
            ops: BTreeMap::new(),
            results: BTreeMap::new(),
            next_op: 0,
            trace: VecDeque::with_capacity(TRACE_TAIL),
            verbose,
        }
    }

    /// Marks each twin its holding may rightly claim as claimed now, which the sweep then
    /// leaves alone
    ///
    /// Only a leased slot of the twin's kind with no ID recorded may claim it, as its create's
    /// answer never arrived. This is judged here rather than by [`Holding::claims`], so a
    /// claim rule that keeps a twin too long fails the twin's deadline instead of moving it.
    ///
    /// [`Holding::claims`]: cloudlease_core::holding::Holding::claims
    pub(crate) fn note_claimed_twins(&mut self) {
        let now = self.now;
        for (id, twin) in &mut self.cloud.twins {
            let Some(resource) = self.cloud.resources.get(id) else {
                continue;
            };
            let tags = &resource.tags;
            let claimed = self
                .objects
                .get(&tags.owner)
                .and_then(|state| state.memory.holdings.get(&tags.generation))
                .is_some_and(|holding| match holding.state() {
                    HoldingState::Leased { slots, .. } => {
                        matches!(slots.get(&tags.kind), Some(Slot::Requested { .. }))
                    }
                    _ => false,
                });
            if claimed {
                twin.claimed_at = now;
            }
        }
    }

    pub(crate) fn clock(&self) -> UnixMillis {
        at(self.now)
    }

    /// Records an event for the failure report
    pub(crate) fn log(&mut self, event: impl AsRef<str>) {
        let line = format!("{} {}", elapsed(self.now), event.as_ref());
        if self.verbose {
            eprintln!("{line}");
        }
        if self.trace.len() == TRACE_TAIL {
            self.trace.pop_front();
        }
        self.trace.push_back(line);
    }

    pub(crate) fn trace(&self) -> Vec<String> {
        self.trace.iter().cloned().collect()
    }

    /// Returns an ID no handler answer has used
    pub(crate) const fn answer_id(&mut self) -> u64 {
        self.next_answer += 1;
        self.next_answer
    }

    /// Schedules a call that completes after `delay`, returning its ID
    fn schedule<T: 'static>(
        &mut self,
        delay: u64,
        label: String,
        effect: Effect,
        apply: impl FnOnce(&mut Self) -> T + 'static,
    ) -> u64 {
        let id = self.next_op;
        self.next_op += 1;
        self.ops.insert(
            (self.now + delay, id),
            Op {
                label,
                effect,
                apply: Box::new(move |world| Box::new(apply(world))),
            },
        );

        id
    }

    /// Returns when the next call completes
    pub(crate) fn next_op_at(&self) -> Option<u64> {
        self.ops.keys().next().map(|(at, _)| *at)
    }

    /// Returns the labels of calls in flight that may still take a permit or create a
    /// resource, including those whose caller an object reset dropped
    pub(crate) fn acquiring_ops(&self) -> impl Iterator<Item = &str> {
        self.ops
            .values()
            .filter(|op| op.effect == Effect::Acquires)
            .map(|op| op.label.as_str())
    }

    /// Completes the earliest call, which must be due at the current time
    pub(crate) fn complete_next(&mut self) {
        let Some(((due, id), op)) = self.ops.pop_first() else {
            return;
        };
        debug_assert_eq!(due, self.now, "ops complete at their due time");
        let result = (op.apply)(self);
        self.log(format!("done {}", op.label));
        self.results.insert(id, result);
    }

    fn take<T: 'static>(&mut self, id: u64) -> Option<T> {
        let result = self.results.remove(&id)?;

        Some(
            *result
                .downcast::<T>()
                .unwrap_or_else(|_| panic!("op {id} completed with another type")),
        )
    }
}

/// Starts a call through the world and returns a future of its result
pub(crate) fn call<T: 'static>(
    sim: &Sim,
    delay: u64,
    label: String,
    apply: impl FnOnce(&mut World) -> T + 'static,
) -> Call<T> {
    call_with(sim, delay, label, Effect::Other, apply)
}

/// Starts a call that may take a gate permit or create a cloud resource
pub(crate) fn acquiring_call<T: 'static>(
    sim: &Sim,
    delay: u64,
    label: String,
    apply: impl FnOnce(&mut World) -> T + 'static,
) -> Call<T> {
    call_with(sim, delay, label, Effect::Acquires, apply)
}

fn call_with<T: 'static>(
    sim: &Sim,
    delay: u64,
    label: String,
    effect: Effect,
    apply: impl FnOnce(&mut World) -> T + 'static,
) -> Call<T> {
    let mut world = sim.borrow_mut();
    world.log(format!("send {label} (+{delay}ms)"));
    let id = world.schedule(delay, label, effect, apply);

    Call {
        sim: Rc::clone(sim),
        id,
        result: PhantomData,
    }
}

/// A call in flight; ready once the driver completes it
pub(crate) struct Call<T> {
    sim: Sim,
    id: u64,
    result: PhantomData<fn() -> T>,
}

impl<T: 'static> Future for Call<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<T> {
        // the driver re-polls every task after each completion, so no waker is needed
        match self.sim.borrow_mut().take::<T>(self.id) {
            Some(result) => Poll::Ready(result),
            None => Poll::Pending,
        }
    }
}

pub(crate) fn at(millis: u64) -> UnixMillis {
    UnixMillis::new(millis).expect("simulated times stay within the safe integer range")
}

pub(crate) const fn ms(duration: Duration) -> u64 {
    // simulated durations are hours at most
    duration.as_millis() as u64
}

pub(crate) const fn secs(seconds: u64) -> u64 {
    seconds * 1_000
}

pub(crate) const fn mins(minutes: u64) -> u64 {
    minutes * 60_000
}

/// Formats a simulated time as hours, minutes and seconds since the start
pub(crate) fn elapsed(now: u64) -> String {
    let millis = now.saturating_sub(START);
    let seconds = millis / 1_000;

    format!(
        "+{:02}:{:02}:{:02}.{:03}",
        seconds / 3_600,
        seconds / 60 % 60,
        seconds % 60,
        millis % 1_000
    )
}
