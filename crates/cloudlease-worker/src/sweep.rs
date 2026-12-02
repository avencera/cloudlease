//! The scheduled tag sweep
//!
//! Run it from the app's `scheduled` handler; the app's cron trigger sets the cadence (the
//! batch app plans every 5 minutes). The steps are those of
//! [`cloudlease_provider::sweep::run_sweep`]; this module reaches the owners through their
//! Durable Object namespace and the permits through the app's capacity gate object. An owner
//! that fails or does not answer within [`SweepConfig::owner_timeout`] keeps its resources
//! below their ceiling until the next sweep.

use std::time::Duration;

use cloudlease_core::{
    capacity::{Permit, ReleaseRequest},
    ids::OwnerId,
    sweep::{OwnerAnswer, OwnerQuery},
    tags::ResourceKind,
    time::UnixMillis,
};
pub use cloudlease_provider::sweep::{OwnerFailure, SweepDelete, SweepReport};
use cloudlease_provider::{
    http::Runtime,
    provider::CloudProvider,
    sweep::{self, ConfirmPolicy, PermitGate, SweepOwners},
};
use worker::{Env, Method, ObjectNamespace};

use crate::{
    capacity::CapacityClient,
    error::{CloudleaseError, CloudleaseResult},
    http::call_json,
    owner::SWEEP_PATH,
    runtime::within,
};

/// Where the sweep finds an app's objects
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SweepConfig<'a> {
    /// The namespace binding of the owner objects, addressed by owner ID
    pub owner_binding: &'a str,
    /// The capacity gate binding and object name, when the app has one
    pub capacity: Option<(&'a str, &'a str)>,
    /// How long to wait for deleted resources to disappear
    pub confirm: ConfirmPolicy,
    /// How long to wait for one owner's answer before counting it as failed this sweep
    pub owner_timeout: Duration,
}

/// Runs one sweep
pub async fn run_sweep<P, R>(
    env: &Env,
    provider: &P,
    runtime: &R,
    config: SweepConfig<'_>,
    now: UnixMillis,
) -> CloudleaseResult<SweepReport<P::Kind>>
where
    P: CloudProvider,
    R: Runtime,
{
    let owners = OwnerObjects {
        namespace: env.durable_object(config.owner_binding)?,
        timeout: config.owner_timeout,
    };
    let gate = config
        .capacity
        .map(|(binding, name)| GateObject { env, binding, name });

    Ok(sweep::run_sweep(
        provider,
        runtime,
        &owners,
        gate.as_ref(),
        config.confirm,
        now,
    )
    .await?)
}

struct OwnerObjects {
    namespace: ObjectNamespace,
    timeout: Duration,
}

impl<K: ResourceKind> SweepOwners<K> for OwnerObjects {
    type Error = CloudleaseError;

    async fn ask(&self, owner: &OwnerId, query: &OwnerQuery<K>) -> CloudleaseResult<OwnerAnswer> {
        let stub = self.namespace.get_by_name(owner.as_str())?;
        let url = format!("https://owner{SWEEP_PATH}");
        let call = call_json(&stub, owner.as_str(), Method::Post, &url, Some(query));

        within(self.timeout, call).await.unwrap_or_else(|| {
            Err(CloudleaseError::Timeout {
                object: owner.as_str().to_owned(),
                limit: self.timeout,
            })
        })
    }
}

/// The capacity gate, connected on each call so a failed connection is reported like any
/// other gate failure
struct GateObject<'a> {
    env: &'a Env,
    binding: &'a str,
    name: &'a str,
}

impl PermitGate for GateObject<'_> {
    type Error = CloudleaseError;

    async fn permits(&self) -> CloudleaseResult<Vec<Permit>> {
        let gate = CapacityClient::connect(self.env, self.binding, self.name)?;

        Ok(gate.snapshot().await?.permits)
    }

    async fn release(&self, request: &ReleaseRequest) -> CloudleaseResult<()> {
        CapacityClient::connect(self.env, self.binding, self.name)?
            .release(request)
            .await
    }
}
