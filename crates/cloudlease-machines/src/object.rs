//! The run object: one per run, the owner of every machine of the run
//!
//! Every lease ending goes through [`end_lease`], so each record says who ended its lease and
//! why. Every handler that changes state re-arms the alarm last, from storage, for the
//! earliest of: a lease deadline, a cleanup retry, the moment the run's spend would reach its
//! cap, a stale pending create, and a permit that still has to be returned.
//!
//! The object reaches everything outside itself through four seams, so the same handlers run
//! in the Worker's Durable Object and in the deterministic simulation (`cloudlease-sim`):
//!
//! - [`Storage`]: the run, machine records and holdings, read and written synchronously as
//!   a Durable Object's SQLite storage is
//! - [`Alarm`]: the object's single alarm
//! - [`Gate`]: the hourly spend gate's permits
//! - [`Host`]: the clock, configuration, providers, run index, alerts and randomness

use std::{
    cell::Cell, collections::BTreeMap, error::Error as StdError, fmt, future::Future,
    num::NonZeroU64, time::Duration,
};

use cloudlease_core::{
    alarm::{self, Alarm, Backoff, Wake},
    capacity::{AbsenceProof, AcquireRequest, Permit, ReleaseRequest},
    deletes::DeleteTarget,
    holding::{Holding, HoldingError, HoldingState},
    ids::{Generation, IdError, ResourceId},
    lease::{Lease, LeaseError},
    time::UnixMillis,
};
use cloudlease_provider::{
    aws::{
        AvailabilityZone, AwsInstanceSpec, IdempotencyKey, InstanceName, InstanceType,
        RegionalSpec, SpotPool, SpotPriceQuery, UserData,
    },
    digitalocean::{BootScript, DoSpec, DropletSpec, ResourceName},
    error::{ProviderError, ProviderErrorCode},
    gcp::{GcpInstanceSpec, GcpStartupScript},
    http::Runtime,
    latitude::{self, UserDataSpec},
    owner::{self, OwnerError, OwnerStore},
    phoenixnap::{self, ServerSpec},
    provider::{CloudProvider, CreateSpec},
};
use serde::Serialize;
use thiserror::Error;

use crate::{
    alert::{ALERT_COOLDOWN, Alert, AlertCooldown, Priority},
    boot::{LeaseFile, MachineReport, TrustedBoot, check_fits, render_user_data},
    config::{
        AwsClass, DigitalOceanClass, GcpClass, LatitudeClass, MAX_RUN_LIFETIME, MachineClass,
        MachinesConfig, PhoenixNapClass, ProviderClass, aws_overhead_per_hour,
    },
    cpu::{CpuCheck, CpuWindow},
    ids::{AppName, ClassName, RequestId, RunId},
    inspect::{RunSummary, SummaryRequest, run_summary},
    money::MicroUsd,
    provider::{
        LatPlacement, LatitudeSpec, MachineKind, MachineLiveness, MachineSpec, PnapPlacement,
        ProviderName, SpotCalls,
    },
    run::{
        Admission, Admitted, LeaseEnd, MachineEntry, MachineRecord, RunEnd, RunRecord, admit,
        check_runtime, confirm, end_lease, lease_view, presence_target, presence_wake, run_spend,
        run_view,
    },
    spend::{IndexedRun, RunSpend, SpendWindow, run_spend_within},
    spot::{AwsSpot, SpotPlacement, SpotPrice, SpotPricing},
    time::Timestamp,
    token::LeaseToken,
    wire::{
        ApiError, Caller, CreateMachineRequest, CreateRunRequest, ErrorCode, LeaseView,
        ReleaseLeaseRequest, ReleaseReason, ReleasedBy, RenewView, RunAction, RunCall, RunView,
    },
};

/// How long a pending create may wait on the gate before a retry of the same request takes
/// it over
pub const PENDING_RESUME: Duration = Duration::from_secs(30);

/// How long a pending create whose client never retried keeps its generation before the run
/// object drops it
pub const PENDING_EXPIRY: Duration = Duration::from_secs(10 * 60);

/// How long a permit outlives its lease's hard deadline before the gate calls it suspect
pub const PERMIT_MARGIN: Duration = Duration::from_secs(30 * 60);

/// How soon the run object retries returning a permit the gate did not take back
pub const PERMIT_RETRY: Duration = Duration::from_secs(60);

/// The longest permit lifetime the gate grants: the longest lease plus a margin for deletion
pub const MAX_PERMIT_TTL: Duration = MAX_RUN_LIFETIME.saturating_add(Duration::from_secs(60 * 60));

/// The run object's records and holdings
///
/// Reads and writes are synchronous, as in a Durable Object's SQLite storage, so no other
/// request runs between a read and the write built on it. Only the [`Alarm`], [`Gate`] and
/// [`Host`] calls let other requests in.
pub trait Storage {
    /// A storage failure, kept whole in [`ObjectError::Store`] so the host can raise it as
    /// it came
    type Error: StdError + 'static;

    /// Reads the run, which exists once it was created
    fn run(&self) -> Result<Option<RunRecord>, Self::Error>;

    /// Writes the run
    fn put_run(&self, run: &RunRecord) -> Result<(), Self::Error>;

    /// Reads every machine record, oldest generation first
    fn records(&self) -> Result<Vec<MachineRecord>, Self::Error>;

    /// Reads the record of one generation
    fn record(&self, generation: Generation) -> Result<Option<MachineRecord>, Self::Error>;

    /// Reads the record a request ID created
    fn by_request(&self, request_id: RequestId) -> Result<Option<MachineRecord>, Self::Error>;

    /// Writes a machine record
    fn put_record(&self, record: &MachineRecord) -> Result<(), Self::Error>;

    /// Deletes a record that was never admitted, freeing its request ID
    fn delete_record(&self, generation: Generation) -> Result<(), Self::Error>;

    /// Takes the next generation from the run's counter, which only goes up
    ///
    /// A pending record that expires or is refused is deleted, so the highest recorded
    /// generation can go down; the counter never hands its generation out again, so a gate
    /// reply still in flight for it cannot land on a later request.
    fn next_generation(&self) -> Result<Generation, Self::Error>;

    /// Reads one holding
    fn holding(&self, generation: Generation) -> Result<Option<Holding<MachineKind>>, Self::Error>;

    /// Reads every holding, oldest generation first
    fn holdings(&self) -> Result<Vec<Holding<MachineKind>>, Self::Error>;

    /// Writes a holding, replacing the one with the same generation
    fn put_holding(
        &self,
        holding: &Holding<MachineKind>,
        now: UnixMillis,
    ) -> Result<(), Self::Error>;
}

/// The gate's answer to an acquire
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Acquired {
    /// The permit, new or already held for this owner and generation
    Granted(Permit),
    /// Every unit of capacity is held
    Exhausted,
}

/// The hourly spend gate as the run object reaches it
pub trait Gate {
    /// A failed call, which may or may not have acted
    type Error: fmt::Display;

    /// Takes a permit, or returns the one already held for the same owner and generation
    fn acquire(
        &self,
        request: &AcquireRequest,
    ) -> impl Future<Output = Result<Acquired, Self::Error>>;

    /// Returns a permit
    fn release(&self, request: &ReleaseRequest) -> impl Future<Output = Result<(), Self::Error>>;
}

/// How bad a logged event is
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Level {
    /// Something a later pass retries
    Warn,
    /// Something an operator should read
    Error,
}

/// Everything the run object reaches beyond its storage, alarm and gate
pub trait Host {
    /// The clock, timers and randomness
    type Runtime: Runtime;
    /// The providers of every class
    type Provider: CloudProvider<Kind = MachineKind, Spec = MachineSpec>
        + MachineLiveness
        + SpotCalls;
    /// The hourly spend gate
    type Gate: Gate;

    /// Returns the clock
    fn runtime(&self) -> &Self::Runtime;

    /// Reads and checks the configuration
    fn config(&self) -> Result<MachinesConfig, ApiError>;

    /// Refuses a class whose provider has no usable credentials, before anything is stored
    /// or created
    fn require_provider(&self, name: &ClassName, class: &MachineClass) -> Result<(), ApiError>;

    /// Builds the providers, each from its own settings
    fn provider(&self) -> Self::Provider;

    /// Connects to the gate
    fn gate(&self) -> Result<Self::Gate, String>;

    /// Records the run in the run index
    fn index_run(&self, run: &IndexedRun) -> impl Future<Output = Result<(), String>>;

    /// Sends an alert, logging rather than failing when it cannot
    fn notify(&self, alert: &Alert) -> impl Future<Output = ()>;

    /// Returns 32 random bytes for a lease token
    fn random_bytes(&self) -> Result<[u8; 32], String>;

    /// Logs an event
    fn log(&self, level: Level, message: &str);
}

/// A failure of a run object handler that is no answer to its caller
#[derive(Debug, Error)]
pub enum ObjectError {
    /// The storage or alarm failed, with the error it raised
    #[error("{0}")]
    Store(Box<dyn StdError>),
    /// Stored data contradicts itself
    #[error("storage: {0}")]
    Corrupt(String),
    /// The gate could not be reached
    #[error("{0}")]
    Gate(String),
    /// A holding transition was rejected
    #[error("holding: {0}")]
    Holding(#[from] HoldingError),
    /// The provider failed
    #[error("provider: {0}")]
    Provider(#[from] ProviderError),
    /// An identifier was invalid
    #[error("id: {0}")]
    Id(#[from] IdError),
    /// The owner holds no record of this generation
    #[error("no holding for generation {0}")]
    UnknownGeneration(Generation),
    /// A setting or boot script is invalid
    #[error("configuration: {0}")]
    Config(String),
}

type ObjectResult<T> = Result<T, ObjectError>;

impl From<OwnerError<Self>> for ObjectError {
    fn from(error: OwnerError<Self>) -> Self {
        match error {
            OwnerError::Store(error) => error,
            OwnerError::Holding(error) => Self::Holding(error),
            OwnerError::Provider(error) => Self::Provider(error),
            OwnerError::UnknownGeneration(generation) => Self::UnknownGeneration(generation),
        }
    }
}

fn store(error: impl StdError + 'static) -> ObjectError {
    ObjectError::Store(Box::new(error))
}

/// A successful answer to a [`RunCall`]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reply {
    /// The HTTP status
    pub status: u16,
    /// The JSON body
    pub body: Body,
}

/// The body of a [`Reply`]
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Body {
    /// A run
    Run(RunView),
    /// A lease
    Lease(LeaseView),
    /// A renewed lease's deadlines
    Renew(RenewView),
    /// The saved check with its server timestamp
    Cpu(CpuCheck),
}

type Answer = Result<Reply, ApiError>;

const fn reply(status: u16, body: Body) -> Answer {
    Ok(Reply { status, body })
}

/// Turns any failure into a retryable `500 internal`
pub fn internal(error: impl fmt::Display) -> ApiError {
    ApiError::new(ErrorCode::Internal, error.to_string())
}

/// One run object handler's view of the object
pub struct RunObject<'a, H, S, A> {
    host: &'a H,
    storage: &'a S,
    alarm: &'a A,
}

/// The holdings and alarm as the shared owner code sees them
struct Owned<'a, S, A> {
    storage: &'a S,
    alarm: &'a A,
}

impl<S: Storage, A: Alarm> OwnerStore<MachineKind> for Owned<'_, S, A>
where
    A::Error: StdError + 'static,
{
    type Error = ObjectError;

    fn get(&self, generation: Generation) -> ObjectResult<Option<Holding<MachineKind>>> {
        self.storage.holding(generation).map_err(store)
    }

    fn list(&self) -> ObjectResult<Vec<Holding<MachineKind>>> {
        self.storage.holdings().map_err(store)
    }

    fn put(&self, holding: &Holding<MachineKind>, now: UnixMillis) -> ObjectResult<()> {
        self.storage.put_holding(holding, now).map_err(store)
    }

    /// Re-arms from the holdings' wakes and the run's own
    ///
    /// The shared owner code knows only the holdings, but a pending create, an unreturned
    /// permit, the spend cap and presence checks need the alarm too. The alarm pass makes
    /// gate and provider calls after this, and a reset during one may leave no retry behind
    /// an alarm it deleted, so the alarm set here must already cover them.
    async fn rearm(&self, mut wakes: Vec<Wake>, now: UnixMillis) -> ObjectResult<()> {
        if let Some(loaded) = load(self.storage)? {
            wakes.extend(loaded.wakes(now));
        }

        alarm::rearm(self.alarm, wakes, now).await.map_err(store)
    }

    async fn pull_earlier(&self, wakes: Vec<Wake>, now: UnixMillis) -> ObjectResult<()> {
        alarm::pull_earlier(self.alarm, wakes, now)
            .await
            .map_err(store)
    }

    async fn rearm_after_failure(&self, now: UnixMillis) -> ObjectResult<()> {
        alarm::rearm_after_failure(self.alarm, now)
            .await
            .map_err(store)
    }
}

struct Loaded {
    run: RunRecord,
    records: Vec<MachineRecord>,
    holdings: BTreeMap<Generation, Holding<MachineKind>>,
}

/// Reads the run and its machines, or `None` before the run exists
fn load<S: Storage>(storage: &S) -> ObjectResult<Option<Loaded>> {
    let Some(run) = storage.run().map_err(store)? else {
        return Ok(None);
    };
    let holdings = storage
        .holdings()
        .map_err(store)?
        .into_iter()
        .map(|holding| (holding.generation(), holding))
        .collect();

    Ok(Some(Loaded {
        run,
        records: storage.records().map_err(store)?,
        holdings,
    }))
}

struct Machine<'a> {
    record: &'a MachineRecord,
    admitted: &'a Admitted,
    holding: &'a Holding<MachineKind>,
}

impl Loaded {
    /// Every moment the run object must next act: its holdings' deadlines, the spend cap,
    /// expiring pending creates, presence checks and permit returns to retry
    fn wakes(&self, now: UnixMillis) -> Vec<Wake> {
        let mut wakes: Vec<Wake> = self.holdings.values().filter_map(Holding::wake).collect();
        if self.run.ended.is_none() {
            let spend = run_spend(&self.run, &self.entries(), now);
            wakes.extend(spend.reaches_cap_at(self.run.spend_cap, now).map(Wake::At));
        }
        for record in &self.records {
            if let Admission::Pending { since } = record.admission {
                wakes.push(Wake::At(since.saturating_add(PENDING_EXPIRY)));
            }
        }
        wakes.extend(presence_wake(&self.run, &self.entries(), now).map(Wake::At));
        let unreturned = self
            .machines()
            .any(|machine| machine.admitted.permit_due(machine.holding));
        if unreturned {
            wakes.push(Wake::At(now.saturating_add(PERMIT_RETRY)));
        }
        // a gone machine's price history is read until it settles or the reads give up
        let reads = self
            .machines()
            .filter(|machine| machine.holding.is_released() && !machine.admitted.out_of_stock)
            .filter_map(|machine| machine.admitted.aws_spot.as_ref()?.next_read(now));
        wakes.extend(reads.map(Wake::At));

        wakes
    }

    fn entries(&self) -> Vec<MachineEntry<'_>> {
        self.records
            .iter()
            .map(|record| MachineEntry {
                record,
                holding: self.holdings.get(&record.generation),
            })
            .collect()
    }

    /// The run's machines other than the create at `generation`, which a runtime check
    /// prices as the new machine instead of as a pending one
    fn entries_besides(&self, generation: Option<Generation>) -> Vec<MachineEntry<'_>> {
        let mut entries = self.entries();
        entries.retain(|entry| Some(entry.record.generation) != generation);
        entries
    }

    fn view(&self, now: UnixMillis) -> RunView {
        run_view(&self.run, &self.entries(), now)
    }

    fn machines(&self) -> impl Iterator<Item = Machine<'_>> {
        self.records.iter().filter_map(|record| {
            Some(Machine {
                record,
                admitted: record.admitted()?,
                holding: self.holdings.get(&record.generation)?,
            })
        })
    }

    fn machine(&self, generation: Generation) -> Option<Machine<'_>> {
        self.machines()
            .find(|machine| machine.record.generation == generation)
    }

    fn lease_view(&self, generation: Generation, now: UnixMillis) -> Result<LeaseView, ApiError> {
        let machine = self
            .machine(generation)
            .ok_or_else(|| internal(format!("machine {generation} has no lease")))?;

        Ok(lease_view(
            &self.run,
            machine.record,
            machine.admitted,
            machine.holding,
            now,
        ))
    }
}

fn not_found(caller: &Caller, code: ErrorCode, message: &str) -> ApiError {
    // a bearer that is no client token proves nothing until it matches a lease
    match caller {
        Caller::Lease(_) => unauthorized(),
        Caller::Client(_) => ApiError::new(code, message),
    }
}

fn unauthorized() -> ApiError {
    ApiError::new(ErrorCode::Unauthorized, "a valid bearer token is required")
}

fn lease_ended() -> ApiError {
    ApiError::new(ErrorCode::LeaseEnded, "the lease has ended")
}

fn client_app(caller: &Caller) -> Result<&AppName, ApiError> {
    match caller {
        Caller::Client(app) => Ok(app),
        Caller::Lease(_) => Err(unauthorized()),
    }
}

impl<'a, H, S, A> RunObject<'a, H, S, A>
where
    H: Host,
    S: Storage,
    A: Alarm,
    A::Error: StdError + 'static,
{
    /// Opens the object over its host, storage and alarm for one handler
    pub const fn new(host: &'a H, storage: &'a S, alarm: &'a A) -> Self {
        Self {
            host,
            storage,
            alarm,
        }
    }

    const fn owned(&self) -> Owned<'a, S, A> {
        Owned {
            storage: self.storage,
            alarm: self.alarm,
        }
    }

    fn now(&self) -> UnixMillis {
        owner::clock(self.host.runtime(), UnixMillis::EPOCH)
    }

    fn load(&self) -> ObjectResult<Option<Loaded>> {
        load(self.storage)
    }

    /// Changes the stored run and returns it as written, or `None` before the run exists
    ///
    /// Read and write happen with no await between them, so a request that changed the run
    /// while the caller awaited a provider or the gate is never undone by the caller's
    /// older copy.
    fn update_run(&self, change: impl FnOnce(&mut RunRecord)) -> ObjectResult<Option<RunRecord>> {
        let Some(mut run) = self.storage.run().map_err(store)? else {
            return Ok(None);
        };
        change(&mut run);
        self.storage.put_run(&run).map_err(store)?;

        Ok(Some(run))
    }

    fn put_admitted(&self, record: &MachineRecord, admitted: Admitted) -> ObjectResult<()> {
        self.storage
            .put_record(&MachineRecord {
                admission: Admission::Admitted(admitted),
                ..record.clone()
            })
            .map_err(store)
    }

    /// Changes the stored admitted part of one machine, writing it only when `change` says it
    /// changed it
    ///
    /// Read and write happen with no await between them, as in [`RunObject::update_run`].
    fn update_admitted(
        &self,
        generation: Generation,
        change: impl FnOnce(&mut Admitted) -> bool,
    ) -> ObjectResult<()> {
        let Some(record) = self.storage.record(generation).map_err(store)? else {
            return Ok(());
        };
        let Some(mut admitted) = record.admitted().cloned() else {
            return Ok(());
        };
        if change(&mut admitted) {
            self.put_admitted(&record, admitted)?;
        }

        Ok(())
    }

    /// Changes one machine's AWS Spot record, if it has one, logging rather than failing
    /// when storage does
    ///
    /// A machine's actual cost is only reported, so no failure to record it may fail a
    /// create, a release or a cleanup pass.
    fn update_spot(&self, generation: Generation, change: impl FnOnce(&AwsSpot) -> AwsSpot) {
        let updated = self.update_admitted(generation, |admitted| {
            let Some(spot) = &admitted.aws_spot else {
                return false;
            };
            let next = change(spot);
            let changed = next != **spot;
            admitted.aws_spot = Some(Box::new(next));
            changed
        });
        if let Err(error) = updated {
            self.host.log(
                Level::Error,
                &format!("recording the Spot price of machine {generation}: {error}"),
            );
        }
    }

    /// Records the pool EC2 launched a machine in
    fn record_placement(&self, generation: Generation, pool: &SpotPool) {
        let placement = SpotPlacement {
            instance_type: pool.instance_type.clone(),
            availability_zone: pool.availability_zone.clone(),
        };
        self.update_spot(generation, |spot| AwsSpot {
            placement: Some(placement),
            ..spot.clone()
        });
    }

    /// Reads a live machine's pool price, which estimates its cost until it is gone
    ///
    /// It runs on the alarm rather than in the create, so a slow price read never holds up
    /// the create's answer. A refused read stops all reads of the machine's prices; any
    /// other failure waits [`crate::spot::FINALIZE_RETRY`] before the next.
    async fn read_launch_price(
        &self,
        provider: &H::Provider,
        due: &SpotDue,
        placement: &SpotPlacement,
        now: UnixMillis,
    ) {
        let query = SpotPriceQuery {
            instance_type: placement.instance_type.clone(),
            availability_zone: placement.availability_zone.clone(),
            start: now,
            end: now,
        };
        let points = match provider.spot_price_history(&due.spot.region, query).await {
            Ok(points) => points,
            Err(error) if error.code == ProviderErrorCode::PermissionDenied => {
                self.host.log(
                    Level::Warn,
                    &format!(
                        "the actual cost of {} is unknown: reading Spot prices was refused \
                         ({error}); grant ec2:DescribeSpotPriceHistory",
                        due.hostname
                    ),
                );
                self.update_spot(due.generation, AwsSpot::abandon);
                return;
            }
            Err(error) => {
                self.host.log(
                    Level::Warn,
                    &format!(
                        "reading the Spot price of {} will retry: {error}",
                        due.hostname
                    ),
                );
                self.update_spot(due.generation, |spot| spot.wait_to_retry(now));
                return;
            }
        };
        let prices: Vec<_> = points.iter().filter_map(SpotPrice::parse).collect();
        let live = prices
            .iter()
            .filter(|price| price.at <= now)
            .max_by_key(|price| price.at)
            .or_else(|| prices.iter().min_by_key(|price| price.at))
            .copied();
        let Some(live) = live else {
            self.host.log(
                Level::Warn,
                &format!(
                    "EC2 reported no Spot price for {}; will retry",
                    due.hostname
                ),
            );
            self.update_spot(due.generation, |spot| spot.wait_to_retry(now));
            return;
        };
        self.update_spot(due.generation, |spot| AwsSpot {
            pricing: match &spot.pricing {
                SpotPricing::Open { failures, .. } => SpotPricing::Open {
                    live: Some(live),
                    failures: *failures,
                    retry_at: None,
                },
                settled => settled.clone(),
            },
            ..spot.clone()
        });
    }

    /// Settles what each gone Spot machine of the run cost, reads the price of each live one
    /// not yet priced, and finds the pool of one whose launch answer was lost while EC2 still
    /// describes it
    ///
    /// Every read is best effort: a failure is logged, retried a bounded number of times,
    /// and never holds up a delete, a release or a permit. One pass makes at most one read.
    async fn settle_spot_costs(&self, provider: &H::Provider, now: UnixMillis) -> ObjectResult<()> {
        let Some(loaded) = self.load()? else {
            return Ok(());
        };
        if loaded.run.provider != ProviderName::Aws {
            return Ok(());
        }
        let mut due: Vec<_> = loaded
            .machines()
            .filter(|machine| !machine.admitted.out_of_stock)
            .filter_map(|machine| {
                let spot = machine.admitted.aws_spot.as_deref()?;
                // a failed history read waits out its retry interval
                let due = spot.next_read(now).is_some_and(|at| at <= now);
                due.then(|| SpotDue {
                    generation: machine.record.generation,
                    hostname: machine.record.hostname.to_string(),
                    from: machine.admitted.created_at,
                    gone_at: released_at(machine.holding),
                    instance: visible_instance(machine.holding),
                    spot: spot.clone(),
                })
            })
            .collect();
        // gone machines first, so a live one's failing reads never starve their final bills,
        // then reads that never failed, then failing ones in turn so none starves the rest
        due.sort_by_key(|due| (due.gone_at.is_none(), due.spot.retry_at()));

        // at most one EC2 call a pass, since a stalled read holds up the next pass and its
        // deadlines; a gone machine left over wakes the next pass at once, and a live one is
        // read on a presence check
        for due in due {
            match (&due.spot.placement, due.gone_at, &due.instance) {
                (None, None, Some(id)) => {
                    self.recover_placement(provider, &due, id).await;
                    return Ok(());
                }
                (None, Some(_), _) => {
                    self.host.log(
                        Level::Warn,
                        &format!(
                            "the Spot pool of {} was never learned, so its actual cost is unknown",
                            due.hostname
                        ),
                    );
                    self.update_spot(due.generation, AwsSpot::abandon);
                }
                (Some(placement), Some(gone_at), _) => {
                    self.finalize_spot(provider, &due, placement, gone_at).await;
                    return Ok(());
                }
                (Some(placement), None, _) if due.spot.lacks_launch_price() => {
                    self.read_launch_price(provider, &due, placement, now).await;
                    return Ok(());
                }
                _ => {}
            }
        }

        Ok(())
    }

    async fn recover_placement(&self, provider: &H::Provider, due: &SpotDue, id: &ResourceId) {
        let instance = match provider.describe_aws_instance(&due.spot.region, id).await {
            Ok(instance) => instance,
            Err(error) => {
                self.host.log(
                    Level::Warn,
                    &format!(
                        "reading the Spot pool of {} will retry: {error}",
                        due.hostname
                    ),
                );
                let now = self.now();
                self.update_spot(due.generation, |spot| spot.wait_to_retry(now));
                return;
            }
        };
        let pool = instance.pool().and_then(|(instance_type, zone)| {
            Some(SpotPlacement {
                instance_type: InstanceType::parse(instance_type).ok()?,
                availability_zone: AvailabilityZone::parse(zone).ok()?,
            })
        });
        let now = self.now();
        self.update_spot(due.generation, |spot| match pool {
            Some(placement) => AwsSpot {
                placement: Some(placement),
                ..spot.clone()
            },
            None => spot.wait_to_retry(now),
        });
    }

    async fn finalize_spot(
        &self,
        provider: &H::Provider,
        due: &SpotDue,
        placement: &SpotPlacement,
        gone_at: UnixMillis,
    ) {
        let query = SpotPriceQuery {
            instance_type: placement.instance_type.clone(),
            availability_zone: placement.availability_zone.clone(),
            start: due.from,
            end: gone_at.max(due.from),
        };
        match provider.spot_price_history(&due.spot.region, query).await {
            Ok(points) => {
                let prices = points.iter().filter_map(SpotPrice::parse).collect();
                self.update_spot(due.generation, |spot| spot.finalize(prices, due.from));
            }
            Err(error) if error.code == ProviderErrorCode::PermissionDenied => {
                self.host.log(
                    Level::Warn,
                    &format!(
                        "the actual cost of {} is unknown: reading Spot price history was \
                         refused ({error}); grant ec2:DescribeSpotPriceHistory",
                        due.hostname
                    ),
                );
                self.update_spot(due.generation, AwsSpot::abandon);
            }
            Err(error) => {
                self.host.log(
                    Level::Warn,
                    &format!(
                        "reading the Spot price history of {} will retry: {error}",
                        due.hostname
                    ),
                );
                self.update_spot(due.generation, |spot| spot.finalize_failed(self.now()));
            }
        }
    }

    async fn save(&self, holding: &Holding<MachineKind>, now: UnixMillis) -> ObjectResult<()> {
        owner::save(&self.owned(), holding, now).await
    }

    /// Answers the run's spend within a window, or `None` before the run exists
    pub fn spend(&self, window: SpendWindow) -> ObjectResult<Option<RunSpend>> {
        Ok(self
            .load()?
            .map(|loaded| run_spend_within(&loaded.run, &loaded.entries(), window)))
    }

    /// Summarizes the run for the runs report, its spend counted from its creation to the
    /// report's `as_of`, or `None` before the run exists
    pub fn summary(&self, request: SummaryRequest) -> ObjectResult<Option<RunSummary>> {
        Ok(self
            .load()?
            .map(|loaded| run_summary(&loaded.run, &loaded.entries(), request.as_of)))
    }

    /// Runs the alarm handler, leaving a retry alarm behind when it fails
    pub async fn alarm(&self) -> ObjectResult<()> {
        let now = self.now();
        if let Err(error) = self.alarm_pass(now).await {
            // a failing pass must leave an alarm, or nothing enforces the run's deadlines
            alarm::rearm_after_failure(self.alarm, now)
                .await
                .map_err(store)?;
            return Err(error);
        }

        Ok(())
    }

    /// Answers one call from the public Worker, which authenticated its caller
    pub async fn handle(&self, call: RunCall) -> Answer {
        let now = self.now();
        let RunCall {
            caller,
            run,
            action,
        } = call;

        match action {
            RunAction::Create(request) => self.create_run(&caller, &run, request, now).await,
            RunAction::Read => {
                let loaded = self.client_run(&caller)?;
                reply(200, Body::Run(loaded.view(now)))
            }
            RunAction::Release(_) => self.release_run(&caller, now).await,
            RunAction::CreateMachine(request) => self.create_machine(&caller, request, now).await,
            RunAction::ReadLease(generation) => self.read_lease(&caller, generation, now).await,
            RunAction::ReleaseLease(generation, request) => {
                self.release_lease(&caller, generation, request, now).await
            }
            RunAction::RenewLease(generation) => self.renew_lease(&caller, generation, now).await,
            RunAction::RecordCpu(generation, window) => {
                self.record_cpu(&caller, generation, window, now)
            }
        }
    }

    fn record_cpu(
        &self,
        caller: &Caller,
        generation: Generation,
        window: CpuWindow,
        now: UnixMillis,
    ) -> Answer {
        let mut loaded = self.loaded_for(caller, ErrorCode::LeaseNotFound)?;
        let (machine, by) = lease_access(&loaded, caller, generation)?;
        if by != ReleasedBy::Machine {
            return Err(ApiError::new(
                ErrorCode::Forbidden,
                "only the lease's own token can submit CPU checks",
            ));
        }
        if loaded.run.ended.is_some()
            || machine.admitted.release.is_some()
            || machine
                .holding
                .lease()
                .is_none_or(|lease| lease.expiry(now).is_some())
        {
            return Err(lease_ended());
        }
        let check = CpuCheck {
            lease_id: machine.record.machine_id(&loaded.run.run_id),
            recorded_at: Timestamp(now),
            window,
        };
        loaded.run.cpu_checks.record(check.clone());
        self.storage.put_run(&loaded.run).map_err(internal)?;
        reply(201, Body::Cpu(check))
    }

    async fn create_run(
        &self,
        caller: &Caller,
        run_id: &RunId,
        request: CreateRunRequest,
        now: UnixMillis,
    ) -> Answer {
        let app = client_app(caller)?;
        if *run_id != RunId::derive(app, request.request_id) {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                "the run does not match the request",
            ));
        }
        if let Some(loaded) = self.load().map_err(internal)? {
            if loaded.run.app == *app && loaded.run.matches(&request) {
                // the first attempt may have failed to index the run
                self.index_run(&loaded.run).await?;
                return reply(200, Body::Run(loaded.view(now)));
            }
            return Err(ApiError::new(
                ErrorCode::RequestConflict,
                "the request_id was already used with a different body",
            ));
        }

        let config = self.host.config()?;
        let class = config.class_for(app, &request.class).map_err(|_| {
            ApiError::new(
                ErrorCode::UnknownClass,
                format!("{app} may not use class {}", request.class),
            )
        })?;
        check_run_request(&config, &request, now)?;
        self.host.require_provider(&request.class, class)?;
        let spend_cap = run_spend_cap(&config, request.spend_cap_cents)?;

        let run = RunRecord {
            run_id: run_id.clone(),
            app: app.clone(),
            request_id: request.request_id,
            name: request.name,
            class: request.class,
            max_machines: request.max_machines,
            deadline_at: request.deadline_at.0,
            created_at: now,
            price_per_hour: class.price_per_hour,
            gate_units: class.gate_units,
            provider: class.provider.name(),
            billing: class.billing,
            spend_cap,
            heartbeat: class.heartbeat,
            requested_spend_cap_cents: request.spend_cap_cents,
            ended: None,
            create_failure_alerted: false,
            cpu_checks: Default::default(),
        };
        self.storage.put_run(&run).map_err(internal)?;
        // after the write, so a concurrent retry finds the run; a failure here answers 500
        // and the client's retry indexes it
        self.index_run(&run).await?;

        reply(201, Body::Run(run_view(&run, &[], now)))
    }

    async fn release_run(&self, caller: &Caller, now: UnixMillis) -> Answer {
        self.client_run(caller)?;
        self.update_run(|run| {
            run.ended.get_or_insert(RunEnd::Requested { at: now });
        })
        .map_err(internal)?;
        // a shutdown this cuts short resumes on the alarm, which applies the saved end
        let loaded = self.client_run(caller)?;
        self.revoke_all(&loaded, now).await?;

        self.rearm(now).await.map_err(internal)?;
        let loaded = self.client_run(caller)?;
        reply(202, Body::Run(loaded.view(now)))
    }

    async fn create_machine(
        &self,
        caller: &Caller,
        request: CreateMachineRequest,
        now: UnixMillis,
    ) -> Answer {
        // every run that admits a machine is in the index, whether or not its create indexed
        // it; this comes before the run is loaded for admission, so no other create can
        // change the run's machines between the load and the admission check
        self.index_run(&self.client_run(caller)?.run).await?;
        let loaded = self.client_run(caller)?;
        let boot = TrustedBoot::new(request.boot.clone())
            .map_err(|error| ApiError::new(ErrorCode::InvalidBoot, error.to_string()))?;

        let existing = self
            .storage
            .by_request(request.request_id)
            .map_err(internal)?;
        if let Some(record) = &existing {
            if !record.matches(&request) {
                return Err(ApiError::new(
                    ErrorCode::RequestConflict,
                    "the request_id was already used with a different body",
                ));
            }
            match record.admission {
                Admission::Admitted(_) => {
                    return reply(200, Body::Lease(loaded.lease_view(record.generation, now)?));
                }
                Admission::Pending { since } if now < since.saturating_add(PENDING_RESUME) => {
                    return Err(ApiError::new(
                        ErrorCode::Busy,
                        "the same request is still being handled",
                    ));
                }
                // the first attempt stalled or failed on the gate; this retry takes over
                Admission::Pending { .. } => {}
            }
        }

        let config = self.host.config()?;
        let class = run_class(&config, &loaded.run)?;
        self.host.require_provider(&loaded.run.class, class)?;
        check_fits(&boot, &config.api_base, class.provider.machine_report())
            .and_then(|script| class.provider.check_user_data(&script))
            .map_err(|error| ApiError::new(ErrorCode::InvalidBoot, error.to_string()))?;

        let min_runtime = request
            .min_runtime_secs
            .map(|secs| Duration::from_secs(secs.get()));
        let record = match existing {
            // a resumed create may already hold a permit whose grant never answered, so its
            // minimum runtime is checked only after the gate, which recovers and returns it
            Some(record) => record,
            None => {
                admit(&loaded.run, &loaded.entries(), now)?;
                check_gcp_duration(&loaded.run, class, now)?;
                if let Some(min_runtime) = min_runtime {
                    check_runtime(
                        &loaded.run,
                        &loaded.entries(),
                        class.max_lifetime,
                        min_runtime,
                        now,
                    )?;
                }
                let generation = self.storage.next_generation().map_err(internal)?;
                let record = MachineRecord::pending(generation, &request, now);
                self.storage.put_record(&record).map_err(internal)?;
                // the record reserves spend and a slot until it expires, so its expiry must be
                // armed before the gate call, which this object may not outlive
                self.rearm(now).await.map_err(internal)?;
                record
            }
        };

        let create = Create {
            config: &config,
            class,
            boot: &boot,
            min_runtime,
        };
        let answered = self.admit_and_provision(record, &create, now).await;
        // a pending record counts toward max_machines, so one left by a failure must still
        // expire on the alarm
        if answered.is_err()
            && let Err(error) = self.rearm(self.now().max(now)).await
        {
            self.host.log(
                Level::Error,
                &format!("re-arming after a failed create: {error}"),
            );
        }

        answered
    }

    /// Takes a gate permit for a pending record, starts its lease and creates its resources
    async fn admit_and_provision(
        &self,
        record: MachineRecord,
        create: &Create<'_>,
        now: UnixMillis,
    ) -> Answer {
        let Create {
            config,
            class,
            boot,
            min_runtime,
        } = *create;
        let generation = record.generation;
        let loaded = self
            .load()
            .map_err(internal)?
            .ok_or_else(|| internal("the run vanished"))?;
        let owner = loaded.run.run_id.owner().map_err(internal)?;
        let token = self.mint_token()?;

        let gate = self.host.gate().map_err(internal)?;
        let acquire = AcquireRequest {
            owner_id: owner.clone(),
            generation,
            ttl_ms: permit_ttl(&loaded.run, class, now),
            units: loaded.run.gate_units,
        };
        // on a gate error the record stays pending, and a retry after PENDING_RESUME resumes
        let permit = match gate.acquire(&acquire).await.map_err(internal)? {
            Acquired::Granted(permit) => permit,
            Acquired::Exhausted => {
                self.storage.delete_record(generation).map_err(internal)?;
                self.host.notify(&hourly_cap_alert(&loaded.run)).await;
                return Err(ApiError::new(
                    ErrorCode::SpendCapReached,
                    "the hourly spend cap is reached: machines already running cost as much \
                     per hour as cloudlease allows",
                ));
            }
        };

        // the run and the record may have changed while the gate answered
        let now = self.now().max(now);
        let loaded = self
            .load()
            .map_err(internal)?
            .ok_or_else(|| internal("the run vanished"))?;
        let Some(current) = self.storage.record(generation).map_err(internal)? else {
            // the pending record expired while the gate answered; its generation is never
            // handed out again, so only the permit needs undoing
            self.return_permit(&gate, &permit).await;
            return Err(ApiError::new(
                ErrorCode::Busy,
                "the create waited too long on the capacity gate; retry it",
            ));
        };
        if current.admitted().is_some() {
            return reply(200, Body::Lease(loaded.lease_view(generation, now)?));
        }

        let started = confirm(&loaded.run, &loaded.entries(), now).and_then(|()| {
            check_gcp_duration(&loaded.run, class, now)?;
            // other creates may have taken the room the need was checked against
            if let Some(min_runtime) = min_runtime {
                check_runtime(
                    &loaded.run,
                    &loaded.entries_besides(Some(generation)),
                    class.max_lifetime,
                    min_runtime,
                    now,
                )?;
            }
            let lease_id = current
                .machine_id(&loaded.run.run_id)
                .lease_id()
                .map_err(internal)?;
            let policy = loaded
                .run
                .heartbeat
                .lease_policy(class.max_lifetime)
                .map_err(internal)?;
            Lease::start(lease_id, &policy, now, Some(loaded.run.deadline_at)).map_err(internal)
        });
        let lease = match started {
            Ok(lease) => lease,
            Err(error) => {
                self.return_permit(&gate, &permit).await;
                self.storage.delete_record(generation).map_err(internal)?;
                return Err(error);
            }
        };

        let admitted = Admitted {
            token_hash: token.hash(),
            created_at: now,
            hard_deadline_at: lease.hard_deadline(),
            permit: permit.permit_id,
            permit_returned: false,
            release: None,
            out_of_stock: false,
            aws_spot: None,
            first_renewed_at: None,
        };
        self.put_admitted(&current, admitted.clone())
            .map_err(internal)?;
        let holding = Holding::<MachineKind>::leased(owner, generation, lease);
        self.save(&holding, now).await.map_err(internal)?;
        // the new machine brings the spend check closer, and the provider calls below can
        // take seconds; owner saves during them only ever move the alarm earlier
        self.rearm(now).await.map_err(internal)?;

        let machine = NewMachine {
            run: &loaded.run,
            class,
            config,
            record: &current,
            admitted: &admitted,
            token: &token,
            boot,
        };
        if let Err(failure) = self.create_resources(&machine).await {
            self.create_failed(&loaded.run, &current, failure).await?;
        }

        self.rearm(now).await.map_err(internal)?;
        let loaded = self
            .load()
            .map_err(internal)?
            .ok_or_else(|| internal("the run vanished"))?;
        reply(201, Body::Lease(loaded.lease_view(generation, now)?))
    }

    async fn create_resources(&self, machine: &NewMachine<'_>) -> Result<(), CreateFailure> {
        let NewMachine {
            run,
            class,
            config,
            record,
            admitted,
            token,
            boot,
        } = *machine;
        let provider = self.host.provider();
        let lease_id = record.machine_id(&run.run_id).to_string();
        let lease = LeaseFile {
            lease_id: &lease_id,
            token: token.expose(),
            api_base: &config.api_base,
            hard_deadline_at: Timestamp(admitted.hard_deadline_at),
            heartbeat_ttl_secs: run.heartbeat.ttl().as_secs(),
        };
        let provisioning = Provisioning {
            object: self,
            provider: &provider,
            record,
            lease: &lease,
            boot,
            created: Cell::new(false),
        };

        let provisioned = match &class.provider {
            ProviderClass::DigitalOcean(droplet) => provisioning.droplet(droplet).await,
            ProviderClass::PhoenixNap(server) => provisioning.server(server).await,
            ProviderClass::Latitude(server) => provisioning.latitude(server).await,
            ProviderClass::Aws(instance) => provisioning.aws(instance).await,
            ProviderClass::Gcp(instance) => provisioning.gcp(instance).await,
        };
        provisioned.map_err(|error| CreateFailure {
            out_of_stock: !provisioning.created.get() && is_out_of_stock(&error),
            error,
        })
    }

    /// Ends a lease whose create failed, so its cleanup finds anything that was created
    async fn create_failed(
        &self,
        run: &RunRecord,
        record: &MachineRecord,
        failure: CreateFailure,
    ) -> Result<(), ApiError> {
        let CreateFailure {
            error,
            out_of_stock,
        } = failure;
        // a lease that ended while the create was in flight is already being cleaned up
        if matches!(error, ObjectError::Holding(_)) {
            self.host.log(
                Level::Warn,
                &format!(
                    "machine {} ended during its create: {error}",
                    record.hostname
                ),
            );
            return Ok(());
        }
        // decoded with `aws sts decode-authorization-message`; it names the refused resource and
        // its condition keys, so it goes to the Worker's log only, never to the ntfy alert
        if let ObjectError::Provider(provider) = &error
            && let Some(encoded) = &provider.authorization_message
        {
            self.host.log(
                Level::Error,
                &format!(
                    "create of {} was refused; authorization message: {encoded}",
                    record.hostname
                ),
            );
        }

        let now = self.now();
        let loaded = self
            .load()
            .map_err(internal)?
            .ok_or_else(|| internal("the run vanished"))?;
        if let Some(machine) = loaded.machine(record.generation) {
            let end = if out_of_stock {
                LeaseEnd::OutOfStock
            } else {
                LeaseEnd::Revoke {
                    reason: ReleaseReason::CreateFailed,
                    by: ReleasedBy::Cloudlease,
                }
            };
            self.end_machine(&machine, end, now).await?;
        }
        // nothing was created, so the permit goes back now instead of after the tag search's
        // settle window, where repeated refusals during a stock outage would fill the hourly
        // cap; if the gate call fails, the alarm retries it
        if out_of_stock {
            self.return_permits().await.map_err(internal)?;
        }

        let mut first_failure = false;
        self.update_run(|run| {
            first_failure = !run.create_failure_alerted;
            run.create_failure_alerted = true;
        })
        .map_err(internal)?;
        if !first_failure {
            self.host.log(
                Level::Error,
                &format!("create of {} failed: {error}", record.hostname),
            );
            return Ok(());
        }
        let kind = match &error {
            ObjectError::Provider(provider) => format!("{:?}", provider.code),
            ObjectError::Config(_) => "config".to_owned(),
            ObjectError::Gate(_) => "gate".to_owned(),
            _ => "other".to_owned(),
        };
        self.host
            .notify(&Alert {
                title: format!("cloudlease: machine create failed in run {}", run.name),
                message: format!(
                    "Run {} ({}, class {}): creating {} failed: {error}. Later failures for \
                     this class and error are logged, not alerted for 30 minutes.",
                    run.run_id, run.name, run.class, record.hostname
                ),
                priority: Priority::Default,
                cooldown: Some(AlertCooldown {
                    key: format!("create-failed:{}:{}:{kind}", run.app, run.class),
                    duration: ALERT_COOLDOWN,
                }),
            })
            .await;

        Ok(())
    }

    async fn release_lease(
        &self,
        caller: &Caller,
        generation: Generation,
        request: ReleaseLeaseRequest,
        now: UnixMillis,
    ) -> Answer {
        let loaded = self.loaded_for(caller, ErrorCode::LeaseNotFound)?;
        let (machine, by) = lease_access(&loaded, caller, generation)?;
        let lease_id = machine
            .record
            .machine_id(&loaded.run.run_id)
            .lease_id()
            .map_err(internal)?;
        let release = LeaseEnd::Release {
            lease_id: &lease_id,
            reason: request.reason.into(),
            by,
        };

        let status = match self.end_machine(&machine, release, now).await {
            Ok(true) => 202,
            Ok(false) => 200,
            // it lapsed before an alarm stored that; store it now, and the lease is unchanged
            // from the caller's point of view: already ending
            Err(error) if error.code == ErrorCode::LeaseEnded => {
                self.end_machine(&machine, LeaseEnd::Expire, now).await?;
                200
            }
            Err(error) => return Err(error),
        };

        self.rearm(now).await.map_err(internal)?;
        let loaded = self.loaded_for(caller, ErrorCode::LeaseNotFound)?;
        reply(status, Body::Lease(loaded.lease_view(generation, now)?))
    }

    async fn read_lease(&self, caller: &Caller, generation: Generation, now: UnixMillis) -> Answer {
        let loaded = self.loaded_for(caller, ErrorCode::LeaseNotFound)?;
        let (machine, by) = lease_access(&loaded, caller, generation)?;
        // a lease past a deadline has ended even when its alarm has not run yet
        if self.end_machine(&machine, LeaseEnd::Expire, now).await? {
            self.rearm(now).await.map_err(internal)?;
        }

        let loaded = self.loaded_for(caller, ErrorCode::LeaseNotFound)?;
        let (machine, _) = lease_access(&loaded, caller, generation)?;
        // a lease token stops working once its lease ends
        if by == ReleasedBy::Machine && machine.holding.lease().is_none() {
            return Err(lease_ended());
        }

        reply(200, Body::Lease(loaded.lease_view(generation, now)?))
    }

    async fn renew_lease(
        &self,
        caller: &Caller,
        generation: Generation,
        now: UnixMillis,
    ) -> Answer {
        let loaded = self.loaded_for(caller, ErrorCode::LeaseNotFound)?;
        let (machine, by) = lease_access(&loaded, caller, generation)?;
        if by == ReleasedBy::Client {
            return Err(ApiError::new(
                ErrorCode::Forbidden,
                "only the lease's own token renews it",
            ));
        }
        let lease_id = machine
            .record
            .machine_id(&loaded.run.run_id)
            .lease_id()
            .map_err(internal)?;
        // a run end saved by a shutdown that stopped partway still ends this lease
        if let Some(end) = loaded.run.ended
            && self.end_machine(&machine, end.lease_end(), now).await?
        {
            self.rearm(now).await.map_err(internal)?;
            return Err(lease_ended());
        }
        let policy = loaded.run.heartbeat.renew_policy().map_err(internal)?;

        match machine.holding.renew(&lease_id, now, &policy) {
            Ok(renewed) => {
                if machine.admitted.first_renewed_at.is_none() {
                    let admitted = Admitted {
                        first_renewed_at: Some(now),
                        ..machine.admitted.clone()
                    };
                    self.put_admitted(machine.record, admitted)
                        .map_err(internal)?;
                }
                self.save(&renewed, now).await.map_err(internal)?;
                self.rearm(now).await.map_err(internal)?;
                let heartbeat = renewed
                    .lease()
                    .map_or(machine.admitted.hard_deadline_at, Lease::heartbeat_due_at);
                reply(
                    200,
                    Body::Renew(RenewView {
                        heartbeat_deadline_at: Timestamp(heartbeat),
                        hard_deadline_at: Timestamp(machine.admitted.hard_deadline_at),
                        idle_hold_until: machine
                            .admitted
                            .idle_hold_until(&loaded.run, now)
                            .map(Timestamp),
                    }),
                )
            }
            Err(HoldingError::Lease(LeaseError::Expired(_))) => {
                self.end_machine(&machine, LeaseEnd::Expire, now).await?;
                self.rearm(now).await.map_err(internal)?;
                Err(lease_ended())
            }
            Err(HoldingError::InvalidTransition { .. }) => Err(lease_ended()),
            Err(error) => Err(internal(error)),
        }
    }

    async fn alarm_pass(&self, now: UnixMillis) -> ObjectResult<()> {
        let Some(loaded) = self.load()? else {
            return Ok(());
        };

        for machine in loaded.machines() {
            self.end_machine(&machine, LeaseEnd::Expire, now)
                .await
                .map_err(api_failure)?;
        }
        for record in &loaded.records {
            let stale = matches!(
                record.admission,
                Admission::Pending { since } if now >= since.saturating_add(PENDING_EXPIRY)
            );
            if stale {
                self.storage
                    .delete_record(record.generation)
                    .map_err(store)?;
            }
        }

        let loaded = self
            .load()?
            .ok_or_else(|| ObjectError::Corrupt("the run vanished".into()))?;
        let spend = run_spend(&loaded.run, &loaded.entries(), now);
        if loaded.run.ended.is_some() {
            // resumes a shutdown that a failure cut short; leases it already ended are left
            self.revoke_all(&loaded, now).await.map_err(api_failure)?;
        } else if spend.has_reached(loaded.run.spend_cap) {
            self.hit_spend_cap(now).await?;
        }

        let provider = self.host.provider();
        let processed = owner::run_alarm(
            &self.owned(),
            &provider,
            self.host.runtime(),
            now,
            &Backoff::default(),
        )
        .await?;
        for error in processed.errors {
            self.host
                .log(Level::Warn, &format!("cleanup will retry: {error}"));
        }

        self.return_permits().await?;
        // last, so slow presence reads never hold up a delete or permit already due; a lease
        // ended here is cleaned up on the next pass, which its releasing holding asks for now
        let now = self.now().max(now);
        self.end_interrupted(&provider, now).await?;
        // after every delete and permit, so a slow or refused price read holds up neither
        self.settle_spot_costs(&provider, now).await?;
        self.rearm(now).await
    }

    /// Ends the lease of every watched machine the provider no longer has, such as an AWS
    /// Spot instance EC2 took back
    ///
    /// The ended lease is cleaned up like any other: its delete finds the instance gone,
    /// its holding is released and its permit returned. A failed read is logged and left to
    /// the next check, and the heartbeat still ends a lease whose machine stopped renewing.
    async fn end_interrupted(&self, provider: &H::Provider, now: UnixMillis) -> ObjectResult<()> {
        let Some(loaded) = self.load()? else {
            return Ok(());
        };
        let targets: Vec<_> = loaded
            .machines()
            .filter_map(|machine| {
                let (kind, id) =
                    presence_target(&loaded.run, machine.admitted, machine.holding, now)?;
                Some((machine.record.generation, kind, id.clone()))
            })
            .collect();

        for (generation, kind, id) in targets {
            match provider.is_machine_live(kind, &id).await {
                Ok(true) => {}
                // checks start PRESENCE_GRACE after the create, past EC2's read delay; for
                // GCP, a stopped or terminated VM also ends the lease as interrupted so
                // cleanup deletes the VM and its disks right away
                Ok(false) => {
                    self.end_absent(generation, &id, now).await?;
                }
                Err(error) => {
                    self.host.log(
                        Level::Warn,
                        &format!("presence check of {id} will retry: {error}"),
                    );
                }
            }
        }

        Ok(())
    }

    /// Ends the lease of `generation` as interrupted if it still holds the absent `id`
    ///
    /// The run object serves other requests while a presence read is in flight, so the lease
    /// is read again here: a release or expiry that landed meanwhile keeps its own reason.
    async fn end_absent(
        &self,
        generation: Generation,
        id: &ResourceId,
        now: UnixMillis,
    ) -> ObjectResult<()> {
        let Some(loaded) = self.load()? else {
            return Ok(());
        };
        let Some(machine) = loaded.machine(generation) else {
            return Ok(());
        };
        // the time after the read, so a lease whose deadline passed meanwhile is left to
        // expire with its own reason
        let now = self.now().max(now);
        let current = presence_target(&loaded.run, machine.admitted, machine.holding, now);
        if current.is_none_or(|(_, current)| current != id) {
            return Ok(());
        }

        let end = LeaseEnd::Revoke {
            reason: ReleaseReason::Interrupted,
            by: ReleasedBy::Cloudlease,
        };
        self.end_machine(&machine, end, now)
            .await
            .map_err(api_failure)?;
        self.host.log(
            Level::Warn,
            &format!(
                "machine {} of run {} is gone from {}; its lease ended as interrupted",
                machine.record.hostname, loaded.run.run_id, loaded.run.provider
            ),
        );

        Ok(())
    }

    /// Saves the spend cap as the run's end, then revokes every live lease
    ///
    /// The end is saved first and alerted once. If a revoke fails partway, the next alarm
    /// applies the saved end to the leases left, and a renew of one of them ends it instead.
    async fn hit_spend_cap(&self, now: UnixMillis) -> ObjectResult<()> {
        self.update_run(|run| {
            run.ended.get_or_insert(RunEnd::SpendCap { at: now });
        })?;
        let loaded = self
            .load()?
            .ok_or_else(|| ObjectError::Corrupt("the run vanished".into()))?;
        let revoked = self.revoke_all(&loaded, now).await;
        let ended = revoked.as_ref().map_or(0, |ended| *ended);

        let run = &loaded.run;
        let spend = run_spend(run, &loaded.entries(), now);
        self.host
            .notify(&Alert {
                title: format!("cloudlease: run {} reached its spend cap", run.name),
                message: format!(
                    "Run {} ({}, class {}) has spent {} of its {} cap. Its {ended} live \
                     machines are being deleted and it takes no new ones.",
                    run.run_id, run.name, run.class, spend.accrued, run.spend_cap
                ),
                priority: Priority::High,
                cooldown: None,
            })
            .await;

        revoked.map(drop).map_err(api_failure)
    }

    /// Returns the gate permit of every machine whose resources are confirmed gone or whose
    /// create was refused for stock
    async fn return_permits(&self) -> ObjectResult<()> {
        let Some(loaded) = self.load()? else {
            return Ok(());
        };
        let owner = loaded.run.run_id.owner()?;
        let due: Vec<_> = loaded
            .machines()
            .filter(|machine| machine.admitted.permit_due(machine.holding))
            .map(|machine| (machine.record.clone(), machine.admitted.clone()))
            .collect();
        if due.is_empty() {
            return Ok(());
        }

        let gate = self.host.gate().map_err(ObjectError::Gate)?;
        for (record, admitted) in due {
            let request = ReleaseRequest {
                permit_id: admitted.permit.clone(),
                owner_id: owner.clone(),
                generation: record.generation,
                owner_absent: AbsenceProof,
            };
            if let Err(error) = gate.release(&request).await {
                self.host
                    .log(Level::Warn, &format!("permit return will retry: {error}"));
                continue;
            }

            // read afresh: an alarm pass may have settled the machine's Spot price while the
            // gate answered, and the copy taken before the await would undo that
            self.update_admitted(record.generation, |admitted| {
                let changed = !admitted.permit_returned;
                admitted.permit_returned = true;
                changed
            })?;
        }

        Ok(())
    }

    /// Sets the alarm for the earliest moment the run object must act
    async fn rearm(&self, now: UnixMillis) -> ObjectResult<()> {
        let Some(loaded) = self.load()? else {
            return Ok(());
        };

        alarm::rearm(self.alarm, loaded.wakes(now), now)
            .await
            .map_err(store)
    }

    /// Records the run in the run index, or fails the request so its retry tries again
    async fn index_run(&self, run: &RunRecord) -> Result<(), ApiError> {
        self.host
            .index_run(&IndexedRun::of(run))
            .await
            .map_err(|error| internal(format!("the run index did not record the run: {error}")))
    }

    fn mint_token(&self) -> Result<LeaseToken, ApiError> {
        let bytes = self
            .host
            .random_bytes()
            .map_err(|error| internal(format!("random bytes: {error}")))?;

        Ok(LeaseToken::from_random(bytes))
    }

    fn client_run(&self, caller: &Caller) -> Result<Loaded, ApiError> {
        let app = client_app(caller)?;
        let loaded = self.load().map_err(internal)?;

        // another app's run is reported as missing, so its existence leaks nothing
        loaded
            .filter(|loaded| loaded.run.app == *app)
            .ok_or_else(|| ApiError::new(ErrorCode::RunNotFound, "no such run"))
    }

    fn loaded_for(&self, caller: &Caller, missing: ErrorCode) -> Result<Loaded, ApiError> {
        self.load()
            .map_err(internal)?
            .ok_or_else(|| not_found(caller, missing, "no such lease"))
    }

    /// Revokes every live lease of an ended run as its saved end says, returning how many it
    /// ended
    ///
    /// Leases already ended are left as they are, so applying the end again is safe. Every
    /// lease is tried even when one fails, and the first failure is returned after.
    async fn revoke_all(&self, loaded: &Loaded, now: UnixMillis) -> Result<usize, ApiError> {
        let Some(end) = loaded.run.ended else {
            return Ok(0);
        };
        let mut ended = 0;
        let mut first_error = None;
        for machine in loaded.machines() {
            match self.end_machine(&machine, end.lease_end(), now).await {
                Ok(true) => ended += 1,
                Ok(false) => {}
                Err(error) => {
                    self.host.log(
                        Level::Error,
                        &format!(
                            "revoking {} after the run ended will retry: {}",
                            machine.record.hostname, error.message
                        ),
                    );
                    first_error.get_or_insert(error);
                }
            }
        }

        first_error.map_or(Ok(ended), Err)
    }

    /// Ends one machine's lease and stores the record and holding, or returns `false` when
    /// there was nothing to end
    async fn end_machine(
        &self,
        machine: &Machine<'_>,
        end: LeaseEnd<'_>,
        now: UnixMillis,
    ) -> Result<bool, ApiError> {
        let ended = match end_lease(machine.holding, machine.admitted, end, now) {
            Ok(ended) => ended,
            Err(HoldingError::Lease(LeaseError::Expired(_))) => return Err(lease_ended()),
            Err(error) => return Err(internal(error)),
        };
        let Some((holding, admitted)) = ended else {
            return Ok(false);
        };

        self.put_admitted(machine.record, admitted)
            .map_err(internal)?;
        self.save(&holding, now).await.map_err(internal)?;

        Ok(true)
    }

    async fn return_permit(&self, gate: &H::Gate, permit: &Permit) {
        // nothing was created under this permit; if the return fails, it turns suspect at its
        // expiry and the sweep returns it, since no holding claims its generation
        let request = ReleaseRequest {
            permit_id: permit.permit_id.clone(),
            owner_id: permit.owner_id.clone(),
            generation: permit.generation,
            owner_absent: AbsenceProof,
        };
        if let Err(error) = gate.release(&request).await {
            self.host
                .log(Level::Warn, &format!("unused permit not returned: {error}"));
        }
    }
}

/// What a machine create reads from the configuration
#[derive(Clone, Copy)]
struct Create<'a> {
    config: &'a MachinesConfig,
    class: &'a MachineClass,
    boot: &'a TrustedBoot,
    /// How long the machine must be able to work once booted, as the client asked
    min_runtime: Option<Duration>,
}

/// Everything the resources of one admitted machine are built from
#[derive(Clone, Copy)]
struct NewMachine<'a> {
    run: &'a RunRecord,
    class: &'a MachineClass,
    config: &'a MachinesConfig,
    record: &'a MachineRecord,
    admitted: &'a Admitted,
    token: &'a LeaseToken,
    boot: &'a TrustedBoot,
}

/// Returns the run's class as configured now, if it still costs and bills what the run was
/// opened at, with the same provider
///
/// Both caps count every machine of a run at the price and billing stored when the run was
/// created, so a class repriced since then would be undercounted; such a run takes no new
/// machines.
fn run_class<'a>(
    config: &'a MachinesConfig,
    run: &RunRecord,
) -> Result<&'a MachineClass, ApiError> {
    let class = config.class_for(&run.app, &run.class).map_err(|_| {
        ApiError::new(
            ErrorCode::RunEnded,
            format!(
                "class {} is no longer configured; start a new run",
                run.class
            ),
        )
    })?;
    let repriced = class.price_per_hour != run.price_per_hour
        || class.gate_units != run.gate_units
        || class.billing != run.billing;
    // the run's boot grace came from the class's provider, so it would not fit another one
    let moved = class.provider.name() != run.provider;
    if repriced || moved {
        return Err(ApiError::new(
            ErrorCode::RunEnded,
            format!(
                "class {} was repriced or moved to another provider since the run started; \
                 start a new run",
                run.class
            ),
        ));
    }
    // a queued Flex-start class whose queue window grew after the run opened needs a longer
    // boot grace than the run saved, or new machines could expire before capacity arrives
    if let ProviderClass::Gcp(gcp) = &class.provider
        && let Some(queue) = gcp.provisioning.queue()
        && queue.as_secs() > 0
    {
        let needed =
            Duration::from_secs(u64::from(queue.as_secs())).saturating_add(run.heartbeat.ttl());
        if run.heartbeat.boot_grace() < needed {
            return Err(ApiError::new(
                ErrorCode::RunEnded,
                format!(
                    "class {} now waits {}s in the Flex-start queue, which needs at least {}s \
                     of boot grace (this run saved {}s); start a new run",
                    run.class,
                    queue.as_secs(),
                    needed.as_secs(),
                    run.heartbeat.boot_grace().as_secs()
                ),
            ));
        }
    }

    Ok(class)
}

fn lease_access<'a>(
    loaded: &'a Loaded,
    caller: &Caller,
    generation: Generation,
) -> Result<(Machine<'a>, ReleasedBy), ApiError> {
    let machine = loaded
        .machine(generation)
        .ok_or_else(|| not_found(caller, ErrorCode::LeaseNotFound, "no such lease"))?;

    let by = match caller {
        Caller::Client(app) if *app == loaded.run.app => ReleasedBy::Client,
        Caller::Client(_) => {
            return Err(ApiError::new(ErrorCode::LeaseNotFound, "no such lease"));
        }
        Caller::Lease(hash) if hash.matches(&machine.admitted.token_hash) => ReleasedBy::Machine,
        Caller::Lease(_) => return Err(unauthorized()),
    };

    Ok((machine, by))
}

fn api_failure(error: ApiError) -> ObjectError {
    ObjectError::Corrupt(error.message)
}

fn check_run_request(
    config: &MachinesConfig,
    request: &CreateRunRequest,
    now: UnixMillis,
) -> Result<(), ApiError> {
    if request.max_machines == 0 || request.max_machines > config.max_machines_per_run {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            format!(
                "max_machines must be from 1 through {}",
                config.max_machines_per_run
            ),
        ));
    }
    if request.deadline_at.0 <= now {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "deadline_at has passed",
        ));
    }
    if request.deadline_at.0 > now.saturating_add(config.max_run_lifetime) {
        return Err(ApiError::new(
            ErrorCode::DeadlineTooFar,
            format!(
                "deadline_at may be at most {} hours away",
                config.max_run_lifetime.as_secs() / 3600
            ),
        ));
    }

    Ok(())
}

/// The run's spend cap: the client's, when it asked for one within the config's, else the
/// config's
fn run_spend_cap(
    config: &MachinesConfig,
    requested: Option<NonZeroU64>,
) -> Result<MicroUsd, ApiError> {
    let Some(cents) = requested else {
        return Ok(config.run_spend_cap);
    };

    MicroUsd::from_cents(cents.get())
        .filter(|cap| *cap <= config.run_spend_cap)
        .ok_or_else(|| {
            ApiError::new(
                ErrorCode::InvalidRequest,
                format!(
                    "spend_cap_cents may be at most {}",
                    config.run_spend_cap.whole_cents()
                ),
            )
        })
}

/// The permit lives as long as the lease can, plus a margin for deletion; after that the gate
/// marks it suspect and only proof of absence returns it
fn permit_ttl(run: &RunRecord, class: &MachineClass, now: UnixMillis) -> u64 {
    let hard_deadline = run.deadline_at.min(now.saturating_add(class.max_lifetime));
    let lifetime = Duration::from_millis(hard_deadline.as_millis().saturating_sub(now.as_millis()));
    let ttl = lifetime.saturating_add(PERMIT_MARGIN).min(MAX_PERMIT_TTL);

    u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX)
}

/// One admitted machine's resources being created, each saved as requested before its
/// provider call
struct Provisioning<'a, 'o, H: Host, S, A> {
    object: &'a RunObject<'o, H, S, A>,
    provider: &'a H::Provider,
    record: &'a MachineRecord,
    lease: &'a LeaseFile<'a>,
    boot: &'a TrustedBoot,
    // whether any billed resource of the machine was created, after which a failure may have
    // something billed behind it
    created: Cell<bool>,
}

/// A failed machine create
struct CreateFailure {
    error: ObjectError,
    /// Whether the provider refused the machine's first billed resource for lack of stock,
    /// so nothing billed was created
    out_of_stock: bool,
}

fn is_out_of_stock(error: &ObjectError) -> bool {
    // phoenixNAP, Latitude.sh and EC2 answer no stock before they create anything, and the
    // adapters report it only once every location, site, or instance type and zone of the
    // class refused
    matches!(error, ObjectError::Provider(error) if error.code == ProviderErrorCode::NoCapacity)
}

impl<H, S, A> Provisioning<'_, '_, H, S, A>
where
    H: Host,
    S: Storage,
    A: Alarm,
    A::Error: StdError + 'static,
{
    async fn create(&self, spec: &MachineSpec) -> ObjectResult<ResourceId> {
        let object = self.object;
        let (id, _) = owner::create(
            &object.owned(),
            self.provider,
            object.host.runtime(),
            self.record.generation,
            spec,
            object.now(),
        )
        .await?;
        // a Latitude.sh user data record costs nothing, so a server refused for stock after
        // it still leaves the machine unbilled
        if spec.kind().is_billed() {
            self.created.set(true);
        }

        Ok(id)
    }

    fn user_data(&self, report: MachineReport) -> ObjectResult<BootScript> {
        render_user_data(self.lease, self.boot, report)
            .map_err(|error| ObjectError::Config(error.to_string()))
    }

    /// Creates the droplet
    async fn droplet(&self, class: &DigitalOceanClass) -> ObjectResult<()> {
        let spec = MachineSpec::DigitalOcean(DoSpec::Droplet(DropletSpec {
            name: ResourceName::parse(self.record.hostname.as_str())?,
            region: class.region.clone(),
            size: class.size.clone(),
            image: class.image.clone(),
            boot: self.user_data(MachineReport::None)?,
            ssh_key_ids: class.ssh_key_ids.clone(),
        }));
        self.create(&spec).await?;

        Ok(())
    }

    /// Creates the server in the first of the class's locations that has stock
    async fn server(&self, class: &PhoenixNapClass) -> ObjectResult<()> {
        let user_data = self.user_data(MachineReport::None)?;
        let first = class
            .locations
            .as_slice()
            .first()
            .ok_or_else(|| ObjectError::Config("a class has no locations".to_owned()))?;
        let spec = MachineSpec::PhoenixNap(PnapPlacement {
            server: ServerSpec {
                hostname: phoenixnap::Hostname::parse(self.record.hostname.as_str())?,
                location: first.clone(),
                server_type: class.server_type.clone(),
                os: class.os.clone(),
                boot: phoenixnap::BootScript::parse(user_data.as_str())?,
                ssh_key_ids: class.ssh_key_ids.clone(),
            },
            locations: class.locations.clone(),
        });
        self.create(&spec).await?;

        Ok(())
    }

    /// Creates the user data record that names the machine's owner, then the server that
    /// boots from it in the first of the class's sites that has stock
    async fn latitude(&self, class: &LatitudeClass) -> ObjectResult<()> {
        let user_data = self.user_data(MachineReport::None)?;
        let record = MachineSpec::Latitude(LatitudeSpec::UserData(UserDataSpec {
            boot: latitude::BootScript::shell(user_data.as_str())?,
        }));
        let record = self.create(&record).await?;

        let first = class
            .sites
            .as_slice()
            .first()
            .ok_or_else(|| ObjectError::Config("a class has no sites".to_owned()))?;
        let spec = MachineSpec::Latitude(LatitudeSpec::Server(LatPlacement {
            server: latitude::ServerSpec {
                plan: class.plan.clone(),
                site: first.clone(),
                operating_system: class.operating_system.clone(),
                user_data: record,
                ssh_key_ids: class.ssh_key_ids.clone(),
            },
            sites: class.sites.clone(),
        }));
        self.create(&spec).await?;

        Ok(())
    }

    /// Launches the Spot instance in whichever of the class's pools EC2 picks, recording the
    /// pool and then, best effort, its price
    ///
    /// The region and overhead are saved before the launch, and the pool as soon as the
    /// launch answers, before the holding is read again, so a lease that ended during the
    /// launch still knows where its instance ran. A failed price read is only logged.
    async fn aws(&self, class: &AwsClass) -> ObjectResult<()> {
        let user_data = self.user_data(MachineReport::Aws)?;
        let spec = RegionalSpec {
            region: class.region.clone(),
            instance: AwsInstanceSpec {
                name: InstanceName::parse(self.record.hostname.as_str())?,
                pools: class.pools.clone(),
                launch_template: class.launch_template.clone(),
                root_volume: class.root_volume,
                user_data: UserData::parse(user_data.as_str())?,
                idempotency_key: IdempotencyKey::parse(self.lease.lease_id)?,
                max_price: Some(class.spot_max_price.clone()),
            },
        };
        let object = self.object;
        let provider = self.provider;
        let generation = self.record.generation;
        let spot = AwsSpot::new(
            class.region.clone(),
            aws_overhead_per_hour(class.root_volume),
        );
        object.update_admitted(generation, |admitted| {
            admitted.aws_spot = Some(Box::new(spot));
            true
        })?;

        let spec = &spec;
        owner::create_with(
            &object.owned(),
            object.host.runtime(),
            generation,
            MachineKind::AwsInstance,
            object.now(),
            |tags| async move {
                let launched = provider.launch_aws(&tags, spec).await?;
                object.record_placement(generation, &launched.pool);
                launched.id()
            },
        )
        .await?;
        self.created.set(true);

        Ok(())
    }

    /// Creates the Compute Engine VM, trying its ordered zones in turn on stockout
    async fn gcp(&self, class: &GcpClass) -> ObjectResult<()> {
        let user_data = self.user_data(MachineReport::Gcp)?;
        let spec = MachineSpec::Gcp(Box::new(GcpInstanceSpec {
            zones: class.zones.clone(),
            machine_type: class.machine_type.clone(),
            provisioning: class.provisioning,
            source_image: class.source_image.clone(),
            boot_disk: class.boot_disk,
            local_ssd_count: class.local_ssd_count,
            accelerators: class.accelerator.clone().into_iter().collect(),
            network: class.network.clone(),
            vm_service_account: class.vm_service_account.clone(),
            startup_script: GcpStartupScript::parse(user_data.as_str())?,
        }));
        self.create(&spec).await?;

        Ok(())
    }
}

/// Refuses a GCP create whose remaining lease ceiling is shorter than Compute Engine's
/// minimum `maxRunDuration` (plus any Flex-start queue window) before taking a permit
fn check_gcp_duration(
    run: &RunRecord,
    class: &MachineClass,
    now: UnixMillis,
) -> Result<(), ApiError> {
    let ProviderClass::Gcp(gcp) = &class.provider else {
        return Ok(());
    };
    let hard_deadline = run.deadline_at.min(now.saturating_add(class.max_lifetime));
    // matches `Ceiling::at_or_before` and `cloudlease_provider::gcp::run_duration`
    let left_secs =
        (hard_deadline.as_millis() / 1_000).saturating_sub(now.as_millis().div_ceil(1_000));
    let queue_secs = gcp
        .provisioning
        .queue()
        .map_or(0, |queue| u64::from(queue.as_secs()));
    let (minimum, _) = gcp.provisioning.run_duration_bounds();
    if left_secs.saturating_sub(queue_secs) < minimum.as_secs() {
        let needed = queue_secs.saturating_add(minimum.as_secs());
        return Err(ApiError::new(
            ErrorCode::RunEnded,
            format!(
                "a GCP {} VM needs at least {needed} seconds before its lease deadline, \
                 but only {left_secs} seconds remain",
                gcp.provisioning.api_name()
            ),
        ));
    }

    Ok(())
}

fn hourly_cap_alert(run: &RunRecord) -> Alert {
    Alert {
        title: "cloudlease: hourly spend cap reached".to_owned(),
        message: format!(
            "Run {} ({}, class {}) was refused a machine: machines not yet confirmed gone \
             already cost the hourly cap (HOURLY_SPEND_CAP_CENTS).",
            run.run_id, run.name, run.class
        ),
        priority: Priority::High,
        cooldown: Some(AlertCooldown {
            key: format!("hourly-cap:{}:{}", run.app, run.class),
            duration: ALERT_COOLDOWN,
        }),
    }
}

/// A Spot machine whose cost is still to be settled, read before any provider call
struct SpotDue {
    generation: Generation,
    hostname: String,
    from: UnixMillis,
    gone_at: Option<UnixMillis>,
    instance: Option<ResourceId>,
    spot: AwsSpot,
}

fn released_at(holding: &Holding<MachineKind>) -> Option<UnixMillis> {
    match holding.state() {
        HoldingState::Released { at, .. } => Some(*at),
        _ => None,
    }
}

/// The instance ID a holding still shows: recorded at create, or found by tags and not yet
/// confirmed gone
fn visible_instance(holding: &Holding<MachineKind>) -> Option<ResourceId> {
    match holding.state() {
        HoldingState::Leased { .. } => holding.created(MachineKind::AwsInstance).cloned(),
        HoldingState::Releasing { deletes, .. } => deletes.iter().find_map(|target| match target {
            DeleteTarget::Known {
                kind: MachineKind::AwsInstance,
                id,
            } => Some(id.clone()),
            _ => None,
        }),
        HoldingState::Released { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use cloudlease_core::time::UnixMillis;
    use serde_json::json;

    use super::run_class;
    use crate::{
        config::{
            MachinesConfig,
            tests::{hourly_cap, sample},
        },
        ids::{AppName, ClassName, RequestId, RunId, RunName},
        run::RunRecord,
        wire::ErrorCode,
    };

    #[test]
    fn a_run_refuses_new_machines_when_flex_start_queue_grows_past_its_saved_boot_grace() {
        let mut raw = sample();
        raw["gcp_launch"] = json!({
            "project": "my-gcp-project",
            "network": "global/networks/cloudlease-machines",
            "vm_service_account": "cloudlease-vm@my-gcp-project.iam.gserviceaccount.com",
            "image": "projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64",
        });
        raw["classes"]["gcp-flex"] = json!({
            "provider": "gcp",
            "machine_type": "g2-standard-4",
            "zones": ["us-central1-a"],
            "provisioning": "flex_start",
            "boot_disk_gib": 100,
            "price_per_hour_usd": "0.75",
            "max_hours": 4,
        });
        raw["apps"]["homebased"]["classes"]
            .as_array_mut()
            .unwrap()
            .push(json!("gcp-flex"));
        let before = MachinesConfig::parse(&raw.to_string(), hourly_cap()).unwrap();
        let app = AppName::parse("homebased").unwrap();
        let class_name = ClassName::parse("gcp-flex").unwrap();
        let opened_class = before.class_for(&app, &class_name).unwrap();
        let now = UnixMillis::new(1_700_000_000_000).unwrap();
        let request = RequestId::parse("01950000-0000-7000-8000-000000000001").unwrap();
        let run = RunRecord {
            run_id: RunId::derive(&app, request),
            app: app.clone(),
            name: RunName::parse("flex-run").unwrap(),
            request_id: request,
            class: class_name.clone(),
            provider: opened_class.provider.name(),
            price_per_hour: opened_class.price_per_hour,
            gate_units: opened_class.gate_units,
            billing: opened_class.billing,
            heartbeat: opened_class.heartbeat,
            max_machines: 4,
            spend_cap: before.run_spend_cap,
            created_at: now,
            deadline_at: now.saturating_add(opened_class.max_lifetime),
            requested_spend_cap_cents: None,
            ended: None,
            create_failure_alerted: false,
            cpu_checks: Default::default(),
        };

        // still accepted while the queue window stays immediate
        assert!(run_class(&before, &run).is_ok());

        // adding a 600s queue window at the same price outgrows the saved 480s boot grace
        raw["classes"]["gcp-flex"]["flex_queue_secs"] = json!(600);
        let after = MachinesConfig::parse(&raw.to_string(), hourly_cap()).unwrap();
        let err = run_class(&after, &run).unwrap_err();
        assert_eq!(err.code, ErrorCode::RunEnded);
        assert!(err.message.contains("Flex-start queue"), "{}", err.message);
    }
}
