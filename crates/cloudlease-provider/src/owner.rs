//! The owner side of a lease, independent of where the owner keeps its state
//!
//! An owner keeps its holdings and its alarm in an [`OwnerStore`]. It saves every change
//! with [`save`], creates resources with [`create`] and runs [`run_alarm`] when its alarm
//! fires. The Worker glue implements the store over a Durable Object's SQLite storage and
//! alarm; the simulation in `cloudlease-sim` implements it in memory, so both run this code.

use std::{
    future::{Future, poll_fn},
    pin::pin,
    task::Poll,
    time::Duration,
};

use cloudlease_core::{
    alarm::{Backoff, Wake},
    holding::{CreateDeadline, Holding, HoldingError},
    ids::{Generation, ResourceId},
    tags::{OwnerTags, ResourceKind},
    time::UnixMillis,
};
use thiserror::Error;

use crate::{
    error::{ProviderError, ProviderErrorCode},
    http::Runtime,
    provider::{CloudProvider, CreateSpec},
    reaper::reap,
};

/// Where one owner keeps its holdings and its alarm
///
/// Reads and writes of holdings are synchronous, as in a Durable Object, so no other request
/// runs between a read and the write built on it. Only provider calls let other requests in.
pub trait OwnerStore<K: ResourceKind> {
    /// A storage failure
    type Error;

    /// Reads one holding
    fn get(&self, generation: Generation) -> Result<Option<Holding<K>>, Self::Error>;

    /// Reads every holding, oldest generation first
    fn list(&self) -> Result<Vec<Holding<K>>, Self::Error>;

    /// Writes a holding, replacing the one with the same generation
    fn put(&self, holding: &Holding<K>, now: UnixMillis) -> Result<(), Self::Error>;

    /// Sets the alarm for the earliest wake, or deletes it when nothing is pending
    fn rearm(
        &self,
        wakes: Vec<Wake>,
        now: UnixMillis,
    ) -> impl Future<Output = Result<(), Self::Error>>;

    /// Moves the alarm earlier when a wake is due before it, and otherwise leaves it
    ///
    /// For a change that can only add deadlines, such as saving one holding: the owner may
    /// have wakes of its own beyond its holdings, which a full [`OwnerStore::rearm`] from
    /// holdings alone would push back.
    fn pull_earlier(
        &self,
        wakes: Vec<Wake>,
        now: UnixMillis,
    ) -> impl Future<Output = Result<(), Self::Error>>;

    /// Sets the alarm a few seconds out after a failed alarm pass
    ///
    /// A failing alarm handler must leave an alarm behind, or nothing enforces an expired
    /// lease until the next request reaches the owner.
    fn rearm_after_failure(&self, now: UnixMillis)
    -> impl Future<Output = Result<(), Self::Error>>;
}

/// A failed owner operation
#[derive(Debug, Error)]
pub enum OwnerError<E> {
    /// The store failed
    #[error("{0}")]
    Store(E),
    /// A holding transition was rejected
    #[error("holding: {0}")]
    Holding(#[from] HoldingError),
    /// The provider failed
    #[error("provider: {0}")]
    Provider(#[from] ProviderError),
    /// The owner holds no record of this generation
    #[error("no holding for generation {0}")]
    UnknownGeneration(Generation),
}

/// The result of an owner operation
pub type OwnerResult<T, E> = Result<T, OwnerError<E>>;

/// What one alarm pass did
#[derive(Debug)]
pub struct Processed<K> {
    /// Holdings that reached `Released` during this pass, whose permits the app can release
    pub released: Vec<Holding<K>>,
    /// Provider failures, each already turned into a retry
    pub errors: Vec<ProviderError>,
}

/// Saves a holding and moves the alarm earlier if one of the holdings is due before it
///
/// The alarm is never moved later here: the owner may have deadlines of its own beyond its
/// holdings, and only its alarm handler, which knows them all, re-arms from scratch.
pub async fn save<K, S>(store: &S, holding: &Holding<K>, now: UnixMillis) -> Result<(), S::Error>
where
    K: ResourceKind,
    S: OwnerStore<K>,
{
    store.put(holding, now)?;
    let wakes = store.list()?.iter().filter_map(Holding::wake).collect();

    store.pull_earlier(wakes, now).await
}

/// Creates one resource for a leased generation, saving the intent before the provider call
///
/// The `Requested` slot is saved first, so a sweep that runs while the create is in flight,
/// or after the owner dies before recording the ID, finds the resource claimed by a live
/// lease. If the ID is never recorded, the lease's expiry turns the slot into a delete by
/// tags. The resource's ceiling tag is the lease's hard deadline.
///
/// The holding is read again after the provider call, and the clock too, since an alarm
/// may have ended the lease meanwhile or it may have expired without one yet; the ID is
/// then not recorded, the holding error is returned, and cleanup finds the resource by its
/// tags. A provider error leaves the slot requested for the same reason.
///
/// The provider call, with any lookups it makes before the create request, is abandoned at
/// the slot's [`CreateDeadline`] and answers a timeout, so it sends nothing at or after the
/// time cleanup's tag search settles from.
///
/// The deadline counts from the runtime's clock when the request is saved, never earlier
/// than `floor`, so work the caller did after reading its own clock, such as a gate call,
/// does not use up the create's budget.
pub async fn create<K, S, P, R>(
    store: &S,
    provider: &P,
    runtime: &R,
    generation: Generation,
    spec: &P::Spec,
    floor: UnixMillis,
) -> OwnerResult<(ResourceId, Holding<K>), S::Error>
where
    K: ResourceKind,
    S: OwnerStore<K>,
    P: CloudProvider<Kind = K>,
    R: Runtime,
{
    create_with(
        store,
        runtime,
        generation,
        spec.kind(),
        floor,
        |tags| async move { provider.create(&tags, spec).await },
    )
    .await
}

/// Creates one resource of `kind` with a create call of the caller's own, keeping every
/// step of [`create`] around it, its [`CreateDeadline`] included
///
/// The call gets the lease's owner tags, and may do more than create, such as record what
/// the provider answered beyond the ID, before the holding is read again. It returns the
/// ID, which is recorded only if the lease is still live, exactly as [`create`] does. The
/// call is abandoned at the deadline, so any work it does after the provider answers
/// should not await.
pub async fn create_with<K, S, R, F, Fut>(
    store: &S,
    runtime: &R,
    generation: Generation,
    kind: K,
    floor: UnixMillis,
    create: F,
) -> OwnerResult<(ResourceId, Holding<K>), S::Error>
where
    K: ResourceKind,
    S: OwnerStore<K>,
    R: Runtime,
    F: FnOnce(OwnerTags) -> Fut,
    Fut: Future<Output = Result<ResourceId, ProviderError>>,
{
    let now = clock(runtime, floor);
    let holding = load(store, generation)?;
    let tags = holding.owner_tags()?;
    let (requested, deadline) = holding.request_create(kind, now)?;
    save(store, &requested, now)
        .await
        .map_err(OwnerError::Store)?;

    let id = within(runtime, deadline, now, create(tags)).await?;

    // a create can take seconds, so `now` from before it is too early to check the lease
    let after = clock(runtime, now);
    let created = load(store, generation)?.record_created(kind, id.clone(), after)?;
    save(store, &created, after)
        .await
        .map_err(OwnerError::Store)?;

    Ok((id, created))
}

/// Expires overdue leases, runs a cleanup pass over each due holding, and re-arms the alarm
///
/// Every expiry is persisted before the first provider call, so a failing provider cannot
/// keep an expired lease alive.
pub async fn process_due<K, S, P, R>(
    store: &S,
    provider: &P,
    runtime: &R,
    now: UnixMillis,
    backoff: &Backoff,
) -> OwnerResult<Processed<K>, S::Error>
where
    K: ResourceKind,
    S: OwnerStore<K>,
    P: CloudProvider<Kind = K>,
    R: Runtime,
{
    let mut released = Vec::new();
    let mut errors = Vec::new();

    let mut holdings = store.list().map_err(OwnerError::Store)?;
    for holding in &mut holdings {
        if let Some(expired) = holding.expire(now) {
            store.put(&expired, now).map_err(OwnerError::Store)?;
            // a lease with no resources goes straight to released
            if expired.is_released() {
                released.push(expired.clone());
            }
            *holding = expired;
        }
    }

    for holding in &mut holdings {
        if !is_due(holding.wake(), now) || holding.lease().is_some() {
            continue;
        }

        let reaped = reap(provider, holding, || clock(runtime, now), backoff).await?;
        store
            .put(&reaped.holding, clock(runtime, now))
            .map_err(OwnerError::Store)?;
        errors.extend(reaped.errors);
        if reaped.holding.is_released() {
            released.push(reaped.holding.clone());
        }
        *holding = reaped.holding;
    }

    // requests run while the provider calls above are awaited and may have saved new
    // holdings, so the alarm is re-armed from storage rather than from this pass's copy
    let wakes = store
        .list()
        .map_err(OwnerError::Store)?
        .iter()
        .filter_map(Holding::wake)
        .collect();
    store.rearm(wakes, now).await.map_err(OwnerError::Store)?;

    Ok(Processed { released, errors })
}

/// Runs [`process_due`] and leaves a retry alarm behind if it fails
pub async fn run_alarm<K, S, P, R>(
    store: &S,
    provider: &P,
    runtime: &R,
    now: UnixMillis,
    backoff: &Backoff,
) -> OwnerResult<Processed<K>, S::Error>
where
    K: ResourceKind,
    S: OwnerStore<K>,
    P: CloudProvider<Kind = K>,
    R: Runtime,
{
    let result = process_due(store, provider, runtime, now, backoff).await;
    if result.is_err() {
        store
            .rearm_after_failure(now)
            .await
            .map_err(OwnerError::Store)?;
    }

    result
}

/// Reads the runtime's clock, never earlier than `floor`
///
/// The floor is the time a request or alarm started with, so a clock that steps back never
/// lets a later check see an earlier time.
#[must_use]
pub fn clock<R: Runtime>(runtime: &R, floor: UnixMillis) -> UnixMillis {
    UnixMillis::new(runtime.now_millis())
        .unwrap_or(UnixMillis::EPOCH)
        .max(floor)
}

/// Runs a create's provider call until it answers or its deadline passes
///
/// The deadline is checked before every poll of the call, against the clock as well as the
/// timer, since a timer may fire late; a call that could go on to send a request at or after
/// the deadline is therefore never polled. Dropping the call stops its next request, and a
/// transport that aborts a dropped request, as the Worker's does, stops the one in flight.
/// A request sent before the deadline may still act, and cleanup's settle time covers it.
async fn within<R: Runtime>(
    runtime: &R,
    deadline: CreateDeadline,
    floor: UnixMillis,
    call: impl Future<Output = Result<ResourceId, ProviderError>>,
) -> Result<ResourceId, ProviderError> {
    let passed = || clock(runtime, floor) >= deadline.at();
    let left = deadline
        .at()
        .as_millis()
        .saturating_sub(clock(runtime, floor).as_millis());
    let mut timer = pin!(runtime.sleep(Duration::from_millis(left)));
    let mut call = pin!(call);

    poll_fn(|context| {
        if passed() || timer.as_mut().poll(context).is_ready() {
            return Poll::Ready(Err(ProviderError::new(
                ProviderErrorCode::Timeout,
                false,
                "the create ran past its deadline",
            )));
        }

        call.as_mut().poll(context)
    })
    .await
}

fn load<K, S>(store: &S, generation: Generation) -> OwnerResult<Holding<K>, S::Error>
where
    K: ResourceKind,
    S: OwnerStore<K>,
{
    store
        .get(generation)
        .map_err(OwnerError::Store)?
        .ok_or(OwnerError::UnknownGeneration(generation))
}

fn is_due(wake: Option<Wake>, now: UnixMillis) -> bool {
    match wake {
        Some(Wake::Now) => true,
        Some(Wake::At(at)) => at <= now,
        None => false,
    }
}
