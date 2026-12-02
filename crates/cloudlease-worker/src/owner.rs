//! The owner side of a lease: processing due holdings and answering the sweep
//!
//! An owner Durable Object keeps its holdings in a [`HoldingStore`], saves every change with
//! [`save`], creates resources with [`create`], runs [`run_alarm`] from its `alarm` handler
//! and serves [`answer_sweep`] at [`SWEEP_PATH`]. The rules themselves are in
//! [`cloudlease_provider::owner`]; this module runs them over the object's SQLite storage
//! and alarm.

use cloudlease_core::{
    alarm::{Backoff, Wake},
    holding::Holding,
    ids::{Generation, ResourceId},
    sweep::{OwnerQuery, answer},
    tags::ResourceKind,
    time::UnixMillis,
};
pub use cloudlease_provider::owner::Processed;
use cloudlease_provider::{
    owner::{self, OwnerError, OwnerStore},
    provider::CloudProvider,
};
use serde::de::DeserializeOwned;
use worker::{Request, Response, Storage};

use crate::{
    alarm::{pull_earlier, rearm, rearm_after_failure},
    error::{CloudleaseError, CloudleaseResult},
    http::{HttpError, json_response, read_json},
    runtime::WorkersRuntime,
    store::HoldingStore,
};

/// The path the sweep posts an [`OwnerQuery`] to
pub const SWEEP_PATH: &str = "/cloudlease/sweep";

/// An owner object's holdings and alarm
struct ObjectStore<'a> {
    storage: &'a Storage,
    store: &'a HoldingStore,
}

impl<K> OwnerStore<K> for ObjectStore<'_>
where
    K: ResourceKind + DeserializeOwned,
{
    type Error = CloudleaseError;

    fn get(&self, generation: Generation) -> CloudleaseResult<Option<Holding<K>>> {
        self.store.get(generation)
    }

    fn list(&self) -> CloudleaseResult<Vec<Holding<K>>> {
        self.store.list()
    }

    fn put(&self, holding: &Holding<K>, now: UnixMillis) -> CloudleaseResult<()> {
        self.store.put(holding, now)
    }

    async fn rearm(&self, wakes: Vec<Wake>, now: UnixMillis) -> CloudleaseResult<()> {
        rearm(self.storage, wakes, now).await
    }

    async fn pull_earlier(&self, wakes: Vec<Wake>, now: UnixMillis) -> CloudleaseResult<()> {
        pull_earlier(self.storage, wakes, now).await
    }

    async fn rearm_after_failure(&self, now: UnixMillis) -> CloudleaseResult<()> {
        rearm_after_failure(self.storage, now).await
    }
}

impl From<OwnerError<Self>> for CloudleaseError {
    fn from(error: OwnerError<Self>) -> Self {
        match error {
            OwnerError::Store(error) => error,
            OwnerError::Holding(error) => Self::Holding(error),
            OwnerError::Provider(error) => Self::Provider(error),
            OwnerError::UnknownGeneration(generation) => Self::UnknownGeneration(generation),
        }
    }
}

/// Saves a holding and moves the alarm earlier if one of the holdings is due before it
///
/// See [`cloudlease_provider::owner::save`].
pub async fn save<K>(
    storage: &Storage,
    store: &HoldingStore,
    holding: &Holding<K>,
    now: UnixMillis,
) -> CloudleaseResult<()>
where
    K: ResourceKind + DeserializeOwned,
{
    owner::save(&ObjectStore { storage, store }, holding, now).await
}

/// Creates one resource for a leased generation, saving the intent before the provider call
///
/// See [`cloudlease_provider::owner::create`].
pub async fn create<K, P>(
    storage: &Storage,
    store: &HoldingStore,
    provider: &P,
    generation: Generation,
    spec: &P::Spec,
    now: UnixMillis,
) -> CloudleaseResult<(ResourceId, Holding<K>)>
where
    K: ResourceKind + DeserializeOwned,
    P: CloudProvider<Kind = K>,
{
    let objects = ObjectStore { storage, store };

    Ok(owner::create(&objects, provider, &WorkersRuntime, generation, spec, now).await?)
}

/// Expires overdue leases, runs a cleanup pass over each due holding, and re-arms the alarm
///
/// See [`cloudlease_provider::owner::process_due`].
pub async fn process_due<K, P>(
    storage: &Storage,
    store: &HoldingStore,
    provider: &P,
    now: UnixMillis,
    backoff: &Backoff,
) -> CloudleaseResult<Processed<K>>
where
    K: ResourceKind + DeserializeOwned,
    P: CloudProvider<Kind = K>,
{
    let objects = ObjectStore { storage, store };

    Ok(owner::process_due(&objects, provider, &WorkersRuntime, now, backoff).await?)
}

/// Runs [`process_due`] and leaves a retry alarm behind if it fails
pub async fn run_alarm<K, P>(
    storage: &Storage,
    store: &HoldingStore,
    provider: &P,
    now: UnixMillis,
    backoff: &Backoff,
) -> CloudleaseResult<Processed<K>>
where
    K: ResourceKind + DeserializeOwned,
    P: CloudProvider<Kind = K>,
{
    let objects = ObjectStore { storage, store };

    Ok(owner::run_alarm(&objects, provider, &WorkersRuntime, now, backoff).await?)
}

/// Answers the sweep's question about this owner's resources
///
/// An owner with no holdings claims nothing, so the sweep deletes its resources: this is
/// what removes resources whose owner object never existed.
pub async fn answer_sweep<K>(
    store: &HoldingStore,
    request: &mut Request,
    now: UnixMillis,
) -> worker::Result<Response>
where
    K: ResourceKind + DeserializeOwned,
{
    let query = match read_json::<OwnerQuery<K>>(request).await {
        Ok(query) => query,
        Err(error) => return error.into_response(),
    };
    let holdings = match store.list::<K>() {
        Ok(holdings) => holdings,
        Err(error) => return HttpError::from(error).into_response(),
    };

    json_response(200, &answer(&holdings, &query, now))
}
