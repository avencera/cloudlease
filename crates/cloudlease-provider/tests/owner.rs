//! The owner's create path and cleanup against a provider whose calls before the create
//! request take simulated time

use std::{
    cell::{Cell, RefCell},
    convert::Infallible,
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
    time::Duration,
};

use cloudlease_core::{
    alarm::{Backoff, Wake},
    holding::{CREATE_BUDGET, Holding, HoldingState, ReleaseReason, TAG_SEARCH_SETTLE},
    ids::{Generation, LeaseId, OwnerId, ResourceId},
    lease::{Lease, LeasePolicy},
    sweep::Inventory,
    tags::OwnerTags,
    time::UnixMillis,
};
use cloudlease_provider::{
    error::{ProviderErrorCode, ProviderResult},
    http::{LocalFuture, Runtime},
    owner::{OwnerError, OwnerStore, create},
    phoenixnap::{
        BootScript, Hostname, Location, OsImage, PnapKind, PnapSpec, ServerSpec, ServerType,
        SshKeyIds,
    },
    provider::{CloudProvider, Presence},
    reaper::reap,
    trust::Trusted,
};

const START: u64 = 1_795_521_600_000;
const SERVER: &str = "5fa100000000000000000001";

/// A clock that only moves while every future waits on it
#[derive(Default)]
struct Clock {
    now: Cell<u64>,
}

impl Runtime for Clock {
    fn now_millis(&self) -> u64 {
        self.now.get()
    }

    fn sleep(&self, duration: Duration) -> LocalFuture<'_, ()> {
        let wake = self.now.get() + u64::try_from(duration.as_millis()).unwrap();
        Box::pin(Sleep { clock: self, wake })
    }

    fn random_u64(&self) -> u64 {
        0
    }
}

struct Sleep<'a> {
    clock: &'a Clock,
    wake: u64,
}

impl Future for Sleep<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        if self.clock.now.get() >= self.wake {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

/// Polls a future, moving the clock a second on whenever it waits
fn run<F: Future>(clock: &Clock, future: F) -> F::Output {
    let mut context = Context::from_waker(Waker::noop());
    let mut future = std::pin::pin!(future);
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
        clock.now.set(clock.now.get() + 1_000);
    }
}

/// A phoenixNAP-like provider that spends `lookups` on token and tag calls before it sends
/// the create request, and finds nothing by tag
struct SlowProvider<'a> {
    clock: &'a Clock,
    lookups: Duration,
    /// When each create request was sent
    sent: RefCell<Vec<u64>>,
}

impl CloudProvider for SlowProvider<'_> {
    type Trust = Trusted;
    type Kind = PnapKind;
    type Spec = PnapSpec;

    async fn create(&self, _: &OwnerTags, _: &PnapSpec) -> ProviderResult<ResourceId> {
        self.clock.sleep(self.lookups).await;
        self.sent.borrow_mut().push(self.clock.now.get());

        Ok(ResourceId::parse(SERVER).unwrap())
    }

    async fn delete(&self, _: PnapKind, _: &ResourceId) -> ProviderResult<()> {
        Ok(())
    }

    async fn presence(&self, _: PnapKind, _: &ResourceId) -> ProviderResult<Presence> {
        Ok(Presence::Absent)
    }

    async fn find(
        &self,
        _: &OwnerId,
        _: Generation,
        _: PnapKind,
    ) -> ProviderResult<Vec<ResourceId>> {
        Ok(Vec::new())
    }

    async fn inventory(&self) -> ProviderResult<Inventory<PnapKind>> {
        Ok(Inventory {
            managed: Vec::new(),
            unrecognized: Vec::new(),
            unlisted: Vec::new(),
        })
    }
}

#[derive(Default)]
struct MemStore {
    holdings: RefCell<Vec<Holding<PnapKind>>>,
}

impl OwnerStore<PnapKind> for MemStore {
    type Error = Infallible;

    fn get(&self, generation: Generation) -> Result<Option<Holding<PnapKind>>, Infallible> {
        Ok(self
            .holdings
            .borrow()
            .iter()
            .find(|holding| holding.generation() == generation)
            .cloned())
    }

    fn list(&self) -> Result<Vec<Holding<PnapKind>>, Infallible> {
        Ok(self.holdings.borrow().clone())
    }

    fn put(&self, holding: &Holding<PnapKind>, _: UnixMillis) -> Result<(), Infallible> {
        let mut holdings = self.holdings.borrow_mut();
        holdings.retain(|stored| stored.generation() != holding.generation());
        holdings.push(holding.clone());

        Ok(())
    }

    async fn rearm(&self, _: Vec<Wake>, _: UnixMillis) -> Result<(), Infallible> {
        Ok(())
    }

    async fn pull_earlier(&self, _: Vec<Wake>, _: UnixMillis) -> Result<(), Infallible> {
        Ok(())
    }

    async fn rearm_after_failure(&self, _: UnixMillis) -> Result<(), Infallible> {
        Ok(())
    }
}

fn at(millis: u64) -> UnixMillis {
    UnixMillis::new(millis).unwrap()
}

fn secs(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap()
}

fn spec() -> PnapSpec {
    PnapSpec::Server(ServerSpec {
        hostname: Hostname::parse("clm-a").unwrap(),
        location: Location::parse("PHX").unwrap(),
        server_type: ServerType::parse("s3.c3.medium").unwrap(),
        os: OsImage::parse("ubuntu/jammy").unwrap(),
        boot: BootScript::parse("#cloud-config\nruncmd:\n  - echo hello\n").unwrap(),
        ssh_key_ids: SshKeyIds::new(vec![ResourceId::parse("5fa54d1e91867c03a0a7b4a4").unwrap()])
            .unwrap(),
    })
}

/// Stores a leased holding whose heartbeat lapses a minute after `START`
fn leased(store: &MemStore) -> Generation {
    let generation = Generation::new(1).unwrap();
    let policy = LeasePolicy::new(Duration::from_secs(60), Duration::from_secs(3_600)).unwrap();
    let lease = Lease::start(LeaseId::parse("lease_1").unwrap(), &policy, at(START), None).unwrap();
    let holding = Holding::leased(OwnerId::parse("run_1").unwrap(), generation, lease);
    store.put(&holding, at(START)).unwrap();

    generation
}

#[test]
fn a_create_within_its_budget_records_the_server() {
    let clock = Clock::default();
    clock.now.set(START);
    let store = MemStore::default();
    let generation = leased(&store);
    let provider = SlowProvider {
        clock: &clock,
        lookups: Duration::from_secs(30),
        sent: RefCell::new(Vec::new()),
    };

    let (id, holding) = run(
        &clock,
        create(&store, &provider, &clock, generation, &spec(), at(START)),
    )
    .unwrap();

    assert_eq!(id.as_str(), SERVER);
    assert_eq!(*provider.sent.borrow(), vec![START + 30_000]);
    assert_eq!(
        holding.created(PnapKind::Server).map(ResourceId::as_str),
        Some(SERVER)
    );
}

#[test]
fn a_create_whose_lookups_end_at_its_deadline_sends_nothing() {
    let clock = Clock::default();
    clock.now.set(START);
    let store = MemStore::default();
    let generation = leased(&store);
    let provider = SlowProvider {
        clock: &clock,
        lookups: CREATE_BUDGET,
        sent: RefCell::new(Vec::new()),
    };

    // the lookups and the deadline end on the same tick, and the deadline wins
    let error = run(
        &clock,
        create(&store, &provider, &clock, generation, &spec(), at(START)),
    )
    .unwrap_err();

    let OwnerError::Provider(error) = error else {
        panic!("expected a provider timeout, got {error:?}");
    };
    assert_eq!(error.code, ProviderErrorCode::Timeout);
    assert!(provider.sent.borrow().is_empty());
}

#[test]
fn a_create_whose_lookups_outlast_its_budget_sends_nothing_and_cleanup_waits_for_its_deadline() {
    let clock = Clock::default();
    clock.now.set(START);
    let store = MemStore::default();
    let generation = leased(&store);
    let provider = SlowProvider {
        clock: &clock,
        lookups: CREATE_BUDGET + Duration::from_secs(30),
        sent: RefCell::new(Vec::new()),
    };

    // the lookups take longer than the budget, so the create gives up before its request
    let error = run(
        &clock,
        create(&store, &provider, &clock, generation, &spec(), at(START)),
    )
    .unwrap_err();
    let OwnerError::Provider(error) = error else {
        panic!("expected a provider timeout, got {error:?}");
    };
    assert_eq!(error.code, ProviderErrorCode::Timeout);
    assert!(!error.retryable);
    assert!(provider.sent.borrow().is_empty());
    let deadline = START + secs(CREATE_BUDGET);
    assert_eq!(clock.now.get(), deadline);

    // the heartbeat lapsed at one minute, before the create gave up, so cleanup starts then
    // and looks for the requested server by its tags
    let since = START + 60_000;
    let holding = store.get(generation).unwrap().unwrap();
    let releasing = holding.expire(at(since)).unwrap();
    let backoff = Backoff::default();

    // a create sent just before its deadline may still act and show up late, so an empty
    // search after the settle time from the lease's end, but before the one from the
    // deadline, proves nothing
    let settles = deadline.max(since) + secs(TAG_SEARCH_SETTLE);
    assert!(since + secs(TAG_SEARCH_SETTLE) < settles);
    let early = run(
        &clock,
        reap(
            &provider,
            &releasing,
            || at(since + secs(TAG_SEARCH_SETTLE)),
            &backoff,
        ),
    )
    .unwrap();
    assert!(early.errors.is_empty(), "{:?}", early.errors);
    assert!(matches!(
        early.holding.state(),
        HoldingState::Releasing { retry: Some(_), .. }
    ));

    let settled = run(
        &clock,
        reap(&provider, &early.holding, || at(settles), &backoff),
    )
    .unwrap();
    assert_eq!(
        settled.holding.state(),
        &HoldingState::Released {
            reason: ReleaseReason::HeartbeatMissed,
            at: at(settles),
        }
    );
}
