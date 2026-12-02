//! Durable owner for one managed worker pool
//!
//! Each pool reconciles its explicit worker slots against the queue's own record of their
//! activity, one slot per pass, every 15 seconds while it is steady and every 3 while a slot
//! converges. A slot launches a worker that bootstraps once with a signed one-time token,
//! drains when its claims close, and ends only with exact absence evidence, after which its
//! worker credential is revoked.
//!
//! - **Vast.ai** workers run inside this Worker on `cloudlease-core` holdings. The pool object
//!   is the owner, named by the pool ID, and each launch is a new holding generation whose
//!   instance carries the pool's tags in its label. A launch first checks the pool's spend
//!   cap, then takes a permit from the hourly spend gate, and records the requested slot
//!   before it rents, so a lost answer is found by its label. The lease is renewed every pass
//!   while the worker should run; once it ends the instance is deleted and confirmed gone,
//!   and only then is the permit returned, the credential revoked and the slot marked absent.
//!   The object also answers the tag sweep, which deletes any instance no live holding
//!   claims.
//! - **Modal** workers run through the external command-only adapter's four operations:
//!   ensure, inspect, terminate and prove absence.
//!
//! The `durable_object` attribute macro generates JavaScript-facing items without
//! documentation, so this module relaxes the documentation lint for them alone

#![allow(missing_docs)]

mod decide;
mod modal;
mod state;
mod vast;

use std::{collections::BTreeMap, time::Duration};

use cloudlease_provider::vast::VastKind;
use cloudlease_queue::{
    BootstrapClaims, BootstrapId, BootstrapSigningKey, BootstrapToken, LaunchId, ManagedPoolStatus,
    ManagedProvider, ManagedWorker, ManagedWorkerFailure, ManagedWorkerLifecycle,
    QueueOverviewStatus, Sha256Digest, WorkerId,
};
use cloudlease_worker::{
    error::CloudleaseError,
    owner::{SWEEP_PATH, answer_sweep},
    runtime,
    store::HoldingStore,
};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest as _, Sha256};
use worker::{
    DurableObject, Env, Headers, Method, Request, RequestInit, Response, Result, SqlStorage, State,
    console_error, console_log, durable::ScheduledTime, durable_object, js_sys,
    wasm_bindgen::JsValue,
};

pub use decide::IdleTimeoutDecision;
pub use state::ManagedPoolInitializationRequest;

use self::{
    decide::{
        idle_timeout_decision, managed_failure, provider_resource_id, replacement_demand,
        select_worker,
    },
    state::{
        PoolAlerts, PoolRow, PoolWorkerRow, create_schema, load_pool, load_workers, save_pool,
        save_worker, worker_slot,
    },
};
use crate::{
    alert::{Alert, Priority},
    alerts::notify,
    authority::{AUTHORITY_HEADER, BOOTSTRAP_SIGNING_KEY_BINDING, GatewayAuthority},
    gateway::{QUEUE_NAMESPACE_BINDING, route_error},
    unix_seconds,
    wire::{
        ManagedClaimsCloseReasonWire, ManagedPoolReconcileRequest, ManagedPoolReconcileResponse,
        ManagedWorkerActivity, ManagedWorkerActivityStatus, ManagedWorkerRegistrationRequest,
        ManagedWorkerRevocationRequest,
    },
};

/// The namespace binding of the pool objects
pub const POOL_NAMESPACE_BINDING: &str = crate::MANAGED_POOLS;
/// How long a Vast.ai permit outlives its lease's hard deadline before the gate calls it
/// suspect
pub const PERMIT_MARGIN: Duration = Duration::from_secs(30 * 60);

const INTERNAL_ORIGIN: &str = "https://cloudlease.internal";
const RECONCILE_SECONDS: i64 = 15;
const URGENT_RECONCILE_SECONDS: i64 = 3;
const BOOTSTRAP_LIFETIME_SECONDS: i64 = 10 * 60;

type ReconcileResult<T> = std::result::Result<T, ReconcileError>;

enum ReconcileError {
    Infrastructure(worker::Error),
    Provider(ManagedWorkerFailure),
}

impl From<worker::Error> for ReconcileError {
    fn from(error: worker::Error) -> Self {
        Self::Infrastructure(error)
    }
}

impl From<CloudleaseError> for ReconcileError {
    fn from(error: CloudleaseError) -> Self {
        Self::Infrastructure(error.into())
    }
}

/// Which provider a pool's workers run on
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderAdapter {
    Modal,
    VastAi,
}

impl ProviderAdapter {
    const fn for_pool(pool: &PoolRow) -> Self {
        match &pool.initialization.profile.provider {
            ManagedProvider::Modal(_) => Self::Modal,
            ManagedProvider::VastAi(_) => Self::VastAi,
        }
    }
}

#[durable_object(alarm)]
/// Reconciles explicit managed worker capacity independently from queue leases
pub struct ManagedWorkerPoolDurableObject {
    state: State,
    env: Env,
}

impl DurableObject for ManagedWorkerPoolDurableObject {
    fn new(state: State, env: Env) -> Self {
        Self { state, env }
    }

    async fn fetch(&self, request: Request) -> Result<Response> {
        let mut request = request;
        // the sweep reaches pool objects directly, never through the gateway
        if request.method() == Method::Post && request.path() == SWEEP_PATH {
            let store = HoldingStore::open(self.state.storage().sql())?;
            return answer_sweep::<VastKind>(&store, &mut request, runtime::now()).await;
        }
        let authority = gateway_authority(&request);
        match (request.path().as_str(), authority) {
            ("/init", GatewayAuthority::Admin) => self.initialize(&mut request).await,
            ("/status", GatewayAuthority::Admin | GatewayAuthority::Operator) => self.status(),
            ("/cancel", GatewayAuthority::Operator) => self.cancel().await,
            ("/init" | "/status" | "/cancel", _) => {
                route_error(401, "unauthorized", "managed pool authority is not valid")
            }
            _ => route_error(404, "not_found", "unknown managed pool route"),
        }
    }

    async fn alarm(&self) -> Result<Response> {
        if let Err(error) = self.reconcile().await {
            console_error!("cloudlease queue: managed pool reconcile failed: {error}");
        }
        if let Some(delay) = self.reconcile_delay()? {
            self.schedule(unix_seconds().saturating_add(delay)).await?;
        }
        Response::empty()
    }
}

impl ManagedWorkerPoolDurableObject {
    async fn initialize(&self, request: &mut Request) -> Result<Response> {
        let Some(initialization) = read_json::<ManagedPoolInitializationRequest>(request).await
        else {
            return route_error(400, "invalid_request", "managed pool body is not valid");
        };
        if initialization
            .pool
            .validate_for(&initialization.profile)
            .is_err()
            || !valid_bootstrap_url(&initialization.bootstrap_url)
        {
            return route_error(400, "invalid_request", "managed pool body is not valid");
        }
        let sql = self.state.storage().sql();
        create_schema(&sql)?;
        if let Some(existing) = load_pool(&sql)? {
            if existing.initialization != initialization {
                return route_error(409, "pool_conflict", "managed pool identity changed");
            }
            self.schedule(unix_seconds()).await?;
            return self.status();
        }

        let now = unix_seconds();
        save_pool(
            &sql,
            &mut PoolRow {
                initialization: initialization.clone(),
                draining: false,
                created_at_unix_seconds: now,
                updated_at_unix_seconds: now,
                next_slot: 0,
                retired_worker_count: 0,
                interrupted_worker_count: 0,
                retired_absence_digest: None,
                alerts: PoolAlerts::default(),
            },
        )?;
        for slot in 0..initialization.pool.capacity.get() {
            let worker_id = WorkerId::new(format!("managed-{slot}"))
                .map_err(|error| worker::Error::RustError(error.to_string()))?;
            save_worker(
                &sql,
                slot,
                &PoolWorkerRow::requested(
                    ManagedWorker {
                        worker_id,
                        launch_id: LaunchId::new(),
                        lifecycle: ManagedWorkerLifecycle::Requested,
                        last_failure: None,
                    },
                    0,
                ),
            )?;
        }
        self.schedule(now).await?;
        self.status().map(|response| response.with_status(201))
    }

    fn status(&self) -> Result<Response> {
        let sql = self.state.storage().sql();
        create_schema(&sql)?;
        let Some(pool) = load_pool(&sql)? else {
            return route_error(404, "pool_not_found", "managed pool does not exist");
        };
        let workers = load_workers(&sql)?;
        // an earlier Vast.ai generation of a slot may still be deleting after the slot moved on
        let exact_absence_proved = workers
            .iter()
            .all(|(_, row)| matches!(row.worker.lifecycle, ManagedWorkerLifecycle::Absent { .. }))
            && vast::generations_settled(&sql)?;
        Response::from_json(&ManagedPoolStatus {
            pool: pool.initialization.pool,
            profile: pool.initialization.profile,
            draining: pool.draining,
            workers: workers.into_iter().map(|(_, row)| row.worker).collect(),
            retired_worker_count: pool.retired_worker_count,
            interrupted_worker_count: pool.interrupted_worker_count,
            retired_absence_digest: pool.retired_absence_digest,
            exact_absence_proved,
        })
    }

    async fn cancel(&self) -> Result<Response> {
        let sql = self.state.storage().sql();
        create_schema(&sql)?;
        let Some(mut pool) = load_pool(&sql)? else {
            return route_error(404, "pool_not_found", "managed pool does not exist");
        };
        pool.draining = true;
        pool.updated_at_unix_seconds = unix_seconds();
        save_pool(&sql, &mut pool)?;
        mark_all_draining(&sql)?;
        self.schedule(unix_seconds()).await?;
        self.status()
    }

    async fn reconcile(&self) -> Result<()> {
        let sql = self.state.storage().sql();
        create_schema(&sql)?;
        let Some(mut pool) = load_pool(&sql)? else {
            return Ok(());
        };
        let adapter = ProviderAdapter::for_pool(&pool);
        let vast = match adapter {
            ProviderAdapter::VastAi => self.vast_context(&sql, &mut pool).await?,
            ProviderAdapter::Modal => None,
        };
        if let Some(vast) = &vast {
            if pool.draining {
                vast::end_all_leases(vast)?;
            }
            self.vast_housekeeping(vast, &sql).await?;
            if !pool.draining {
                self.check_vast_spend(&sql, &mut pool).await?;
            }
        }

        let mut activities = BTreeMap::new();
        if !pool.draining {
            let status = self.managed_pool_queue_status(&pool).await?;
            for worker in status.workers {
                activities.insert(worker.worker_id.clone(), worker);
            }
            if status.queue.summary.state.is_terminal() {
                pool.draining = true;
                pool.updated_at_unix_seconds = unix_seconds();
                save_pool(&sql, &mut pool)?;
                mark_all_draining(&sql)?;
            } else {
                apply_worker_activities(&sql, &mut pool, &status.queue, &activities)?;
                if pool.draining {
                    mark_all_draining(&sql)?;
                } else {
                    let replacement_demand = replacement_demand(&status.queue);
                    if replacement_demand > 0 {
                        refill_absent_slots(&sql, &mut pool, replacement_demand)?;
                    }
                }
            }
        }
        if let Some(vast) = &vast
            && !pool.draining
        {
            vast::renew_leases(vast, &sql, &pool)?;
        }

        let workers = load_workers(&sql)?;
        let Some((slot, mut row)) = select_worker(&workers, pool.next_slot) else {
            return Ok(());
        };
        pool.next_slot = if workers.is_empty() {
            0
        } else {
            (slot + 1) % u16::try_from(workers.len()).unwrap_or(u16::MAX)
        };
        pool.updated_at_unix_seconds = unix_seconds();
        save_pool(&sql, &mut pool)?;
        let activity = activities
            .get(&row.worker.worker_id)
            .map(|status| &status.activity);
        let step = match adapter {
            ProviderAdapter::Modal => {
                self.reconcile_modal_worker(&mut pool, &mut row, activity)
                    .await
            }
            ProviderAdapter::VastAi => {
                self.reconcile_vast_worker(vast.as_ref(), &sql, &mut pool, slot, &mut row, activity)
                    .await
            }
        };
        match step {
            Ok(()) => {
                save_pool(&sql, &mut pool)?;
                save_worker(&sql, slot, &row)?;
                // a cancel that landed mid-pass marked the slots before this pass wrote its
                // stale row back, so mark them again
                if pool.draining {
                    mark_all_draining(&sql)?;
                }
                Ok(())
            }
            Err(ReconcileError::Infrastructure(error)) => Err(error),
            Err(ReconcileError::Provider(failure)) => {
                let provider_resource_id = provider_resource_id(&row.worker.lifecycle);
                row.worker.last_failure = Some(failure.clone());
                row.worker.lifecycle = if !failure.retryable
                    && let Some(provider_resource_id) = provider_resource_id
                {
                    ManagedWorkerLifecycle::Draining {
                        provider_resource_id,
                    }
                } else {
                    ManagedWorkerLifecycle::Failed {
                        failure: failure.clone(),
                        provider_resource_id,
                    }
                };
                if !failure.retryable {
                    pool.draining = true;
                    pool.updated_at_unix_seconds = unix_seconds();
                }
                save_pool(&sql, &mut pool)?;
                save_worker(&sql, slot, &row)?;
                if pool.draining {
                    mark_all_draining(&sql)?;
                }
                Ok(())
            }
        }
    }

    /// Returns this slot's signed bootstrap claims and token, registering them with the queue
    ///
    /// The claims are persisted before any remote call, so every retry signs the same
    /// identity.
    async fn prepare_bootstrap(
        &self,
        pool: &PoolRow,
        row: &mut PoolWorkerRow,
    ) -> ReconcileResult<(BootstrapClaims, BootstrapToken)> {
        let claims = match &row.bootstrap_claims {
            Some(claims) => claims.clone(),
            None => BootstrapClaims {
                queue_id: pool.initialization.pool.queue_id.clone(),
                pool_id: pool.initialization.pool.pool_id.clone(),
                worker_id: row.worker.worker_id.clone(),
                launch_id: row.worker.launch_id.clone(),
                profile_digest: pool.initialization.pool.profile_digest.clone(),
                expires_at_unix_seconds: unix_seconds().saturating_add(BOOTSTRAP_LIFETIME_SECONDS),
                bootstrap_id: BootstrapId::new()
                    .map_err(|error| worker::Error::RustError(error.to_string()))?,
            },
        };
        row.bootstrap_claims = Some(claims.clone());
        let sql = self.state.storage().sql();
        let slot = worker_slot(&sql, &row.worker.worker_id)?
            .ok_or_else(|| worker::Error::RustError("managed worker disappeared".to_owned()))?;
        save_worker(&sql, slot, row)?;
        self.register_bootstrap(&claims).await?;
        let token = self
            .bootstrap_signing_key()?
            .sign(&claims)
            .map_err(|error| worker::Error::RustError(error.to_string()))?;
        Ok((claims, token))
    }

    async fn register_bootstrap(&self, claims: &BootstrapClaims) -> Result<()> {
        self.queue_call(
            claims.queue_id.as_str(),
            "/managed-worker/register",
            &ManagedWorkerRegistrationRequest {
                claims: claims.clone(),
            },
            "queue rejected managed worker registration",
        )
        .await
        .map(|_| ())
    }

    async fn managed_pool_queue_status(
        &self,
        pool: &PoolRow,
    ) -> Result<ManagedPoolReconcileResponse> {
        let mut response = self
            .queue_call(
                pool.initialization.pool.queue_id.as_str(),
                "/managed-pool/reconcile",
                &ManagedPoolReconcileRequest {
                    pool_id: pool.initialization.pool.pool_id.clone(),
                    // every managed worker runs a command, so an idle one stops claiming
                    close_idle_claims: true,
                },
                "queue rejected managed pool reconciliation",
            )
            .await?;
        response.json().await
    }

    async fn revoke_managed_worker(&self, row: &PoolWorkerRow) -> Result<()> {
        let Some(claims) = row.bootstrap_claims.as_ref() else {
            return Ok(());
        };
        self.queue_call(
            claims.queue_id.as_str(),
            "/managed-worker/revoke",
            &ManagedWorkerRevocationRequest {
                worker_id: row.worker.worker_id.clone(),
                launch_id: row.worker.launch_id.clone(),
            },
            "queue rejected managed worker revocation",
        )
        .await
        .map(|_| ())
    }

    async fn queue_call<T: Serialize>(
        &self,
        queue_id: &str,
        path: &str,
        body: &T,
        rejected: &str,
    ) -> Result<Response> {
        let body = serde_json::to_string(body)
            .map_err(|error| worker::Error::RustError(error.to_string()))?;
        let headers = Headers::new();
        headers.set(AUTHORITY_HEADER, GatewayAuthority::Admin.as_str())?;
        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_body(Some(JsValue::from_str(&body)));
        let request = Request::new_with_init(&format!("{INTERNAL_ORIGIN}{path}"), &init)?;
        let stub = self
            .env
            .durable_object(QUEUE_NAMESPACE_BINDING)?
            .get_by_name(queue_id)?;
        let response = stub.fetch_with_request(request).await?;
        if response.status_code() >= 300 {
            return Err(worker::Error::RustError(rejected.to_owned()));
        }
        Ok(response)
    }

    fn bootstrap_signing_key(&self) -> Result<BootstrapSigningKey> {
        let value = BOOTSTRAP_SIGNING_KEY_BINDING
            .read(&self.env)
            .ok_or_else(|| worker::Error::RustError("bootstrap signing key is not set".into()))?;
        BootstrapSigningKey::new(value).map_err(|error| worker::Error::RustError(error.to_string()))
    }

    /// Records a failure on every slot, such as a cap that stops the whole pool
    fn record_pool_failure(sql: &SqlStorage, failure: &ManagedWorkerFailure) -> Result<()> {
        for (slot, mut row) in load_workers(sql)? {
            row.worker.last_failure = Some(failure.clone());
            save_worker(sql, slot, &row)?;
        }
        Ok(())
    }

    /// Stops the pool for good and records why on every slot
    async fn stop_pool(
        &self,
        sql: &SqlStorage,
        pool: &mut PoolRow,
        failure: &ManagedWorkerFailure,
        alert: Option<Alert>,
    ) -> Result<()> {
        pool.draining = true;
        pool.updated_at_unix_seconds = unix_seconds();
        save_pool(sql, pool)?;
        Self::record_pool_failure(sql, failure)?;
        mark_all_draining(sql)?;
        if let Some(alert) = alert {
            notify(&self.env, &alert).await;
        }
        Ok(())
    }

    fn reconcile_delay(&self) -> Result<Option<i64>> {
        let sql = self.state.storage().sql();
        create_schema(&sql)?;
        let Some(pool) = load_pool(&sql)? else {
            return Ok(None);
        };
        let workers = load_workers(&sql)?;
        let all_absent = workers
            .iter()
            .all(|(_, row)| matches!(row.worker.lifecycle, ManagedWorkerLifecycle::Absent { .. }));
        let settled = vast::generations_settled(&sql)?;
        if pool.draining && all_absent && settled {
            return Ok(None);
        }
        let urgent = workers.iter().any(|(_, row)| {
            !matches!(
                row.worker.lifecycle,
                ManagedWorkerLifecycle::Active { .. } | ManagedWorkerLifecycle::Absent { .. }
            )
        });
        Ok(Some(if urgent {
            URGENT_RECONCILE_SECONDS
        } else {
            RECONCILE_SECONDS
        }))
    }

    async fn schedule(&self, at_unix_seconds: i64) -> Result<()> {
        self.state
            .storage()
            .set_alarm(absolute_time(at_unix_seconds.saturating_mul(1_000)))
            .await
    }
}

fn apply_worker_activities(
    sql: &SqlStorage,
    pool: &mut PoolRow,
    queue: &QueueOverviewStatus,
    activities: &BTreeMap<WorkerId, ManagedWorkerActivityStatus>,
) -> Result<()> {
    let eligible_demand = replacement_demand(queue) > 0;
    for (slot, mut row) in load_workers(sql)? {
        let Some(status) = activities.get(&row.worker.worker_id) else {
            continue;
        };
        if status.launch_id != row.worker.launch_id {
            continue;
        }
        match status.activity {
            ManagedWorkerActivity::Leased => row.idle_replacement_attempts = 0,
            ManagedWorkerActivity::ClaimsClosed {
                reason: ManagedClaimsCloseReasonWire::IdleTimeout,
                closed_at_unix_seconds,
                ..
            } => {
                if row.handled_claims_closed_at_unix_seconds == Some(closed_at_unix_seconds) {
                    continue;
                }
                row.handled_claims_closed_at_unix_seconds = Some(closed_at_unix_seconds);
                let decision =
                    idle_timeout_decision(eligible_demand, row.idle_replacement_attempts);
                row.idle_replacement_attempts = match decision {
                    IdleTimeoutDecision::ScaleDown => 0,
                    IdleTimeoutDecision::Replace { attempt } => attempt,
                    IdleTimeoutDecision::Exhausted { attempts } => attempts,
                };
                let exhausted = matches!(decision, IdleTimeoutDecision::Exhausted { .. });
                row.worker.last_failure = Some(managed_failure(
                    if exhausted {
                        "worker_idle_restart_exhausted"
                    } else {
                        "worker_idle_timeout"
                    },
                    if exhausted {
                        "managed worker replacement also stayed idle with eligible work"
                    } else {
                        "managed worker held no active lease for five minutes"
                    },
                    !exhausted,
                ));
                if let Some(provider_resource_id) = provider_resource_id(&row.worker.lifecycle) {
                    row.worker.lifecycle = ManagedWorkerLifecycle::Draining {
                        provider_resource_id,
                    };
                }
                if exhausted {
                    pool.draining = true;
                    pool.updated_at_unix_seconds = unix_seconds();
                    console_error!(
                        "Managed pool {} stopped after {} idle worker generations",
                        pool.initialization.pool.pool_id,
                        row.idle_replacement_attempts
                    );
                } else {
                    console_log!(
                        "Managed worker {} stopped after five idle minutes; replacement={}",
                        row.worker.worker_id,
                        eligible_demand
                    );
                }
            }
            ManagedWorkerActivity::ClaimsClosed {
                reason: ManagedClaimsCloseReasonWire::SingleLeaseFinished,
                closed_at_unix_seconds,
                ..
            } => {
                if row.handled_claims_closed_at_unix_seconds == Some(closed_at_unix_seconds) {
                    continue;
                }
                row.handled_claims_closed_at_unix_seconds = Some(closed_at_unix_seconds);
                if let Some(provider_resource_id) = provider_resource_id(&row.worker.lifecycle) {
                    row.worker.lifecycle = ManagedWorkerLifecycle::Draining {
                        provider_resource_id,
                    };
                }
            }
            ManagedWorkerActivity::PendingBootstrap | ManagedWorkerActivity::Idle { .. } => {}
        }
        save_worker(sql, slot, &row)?;
    }
    Ok(())
}

fn mark_all_draining(sql: &SqlStorage) -> Result<()> {
    for (slot, mut row) in load_workers(sql)? {
        row.worker.lifecycle = match row.worker.lifecycle {
            ManagedWorkerLifecycle::Active {
                provider_resource_id,
                ..
            }
            | ManagedWorkerLifecycle::Launching {
                provider_resource_id: Some(provider_resource_id),
            } => ManagedWorkerLifecycle::Draining {
                provider_resource_id,
            },
            lifecycle => lifecycle,
        };
        save_worker(sql, slot, &row)?;
    }
    Ok(())
}

fn refill_absent_slots(sql: &SqlStorage, pool: &mut PoolRow, pending_units: u64) -> Result<()> {
    let mut remaining = pending_units;
    for (slot, row) in load_workers(sql)? {
        if remaining == 0 || !matches!(row.worker.lifecycle, ManagedWorkerLifecycle::Absent { .. })
        {
            continue;
        }
        retire_worker(pool, &row.worker)?;
        save_worker(
            sql,
            slot,
            &PoolWorkerRow::requested(fresh_worker(slot)?, row.idle_replacement_attempts),
        )?;
        remaining -= 1;
    }
    save_pool(sql, pool)
}

/// Counts a provider interruption once per worker, recording it as the slot's last failure
fn count_interruption(pool: &mut PoolRow, row: &mut PoolWorkerRow, failure: ManagedWorkerFailure) {
    let counted = row
        .worker
        .last_failure
        .as_ref()
        .is_some_and(|last| last.code == failure.code);
    if !counted {
        pool.interrupted_worker_count = pool.interrupted_worker_count.saturating_add(1);
    }
    row.worker.last_failure = Some(failure);
}

/// Returns a new worker identity for a slot, which has never registered with the queue
fn fresh_worker(slot: u16) -> Result<ManagedWorker> {
    let launch_id = LaunchId::new();
    let worker_id = WorkerId::new(format!("managed-{slot}-{launch_id}"))
        .map_err(|error| worker::Error::RustError(error.to_string()))?;
    Ok(ManagedWorker {
        worker_id,
        launch_id,
        lifecycle: ManagedWorkerLifecycle::Requested,
        last_failure: None,
    })
}

fn retire_worker(pool: &mut PoolRow, worker: &ManagedWorker) -> Result<()> {
    let ManagedWorkerLifecycle::Absent { proof } = &worker.lifecycle else {
        return Err(worker::Error::RustError(
            "managed worker retirement needs absence proof".to_owned(),
        ));
    };
    let commitment = serde_json::to_vec(&(
        pool.retired_absence_digest.as_ref(),
        &worker.worker_id,
        &worker.launch_id,
        proof,
    ))
    .map_err(|error| worker::Error::RustError(error.to_string()))?;
    pool.retired_absence_digest = Some(sha256(&commitment));
    pool.retired_worker_count = pool
        .retired_worker_count
        .checked_add(1)
        .ok_or_else(|| worker::Error::RustError("retired worker count overflowed".to_owned()))?;
    Ok(())
}

fn sha256(bytes: &[u8]) -> Sha256Digest {
    Sha256Digest::from_bytes(Sha256::digest(bytes).into())
}

fn valid_bootstrap_url(value: &str) -> bool {
    value.starts_with("https://") && value.ends_with("/v1/work/bootstrap") && value.len() <= 2048
}

async fn read_json<T: DeserializeOwned>(request: &mut Request) -> Option<T> {
    serde_json::from_str(&request.text().await.ok()?).ok()
}

fn gateway_authority(request: &Request) -> GatewayAuthority {
    request
        .headers()
        .get(AUTHORITY_HEADER)
        .ok()
        .flatten()
        .map_or(GatewayAuthority::Anonymous, |value| {
            GatewayAuthority::parse(&value)
        })
}

fn absolute_time(millis: i64) -> ScheduledTime {
    #[allow(clippy::cast_precision_loss)]
    // alarm times stay far below 2^53 milliseconds, which f64 holds exactly
    let millis = millis as f64;
    ScheduledTime::new(js_sys::Date::new(&JsValue::from_f64(millis)))
}

/// An alert for a pool, titled with its ID
fn pool_alert(pool: &PoolRow, title: &str, message: String, priority: Priority) -> Alert {
    Alert {
        title: format!(
            "cloudlease: pool {} {title}",
            pool.initialization.pool.pool_id
        ),
        message,
        priority,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use cloudlease_queue::{
        CapabilityDigest, ContainerImage, CpuMillis, ManagedPoolId, ManagedPoolRequest,
        ManagedProvider, ManagedReusePolicy, ManagedRuntime, MemoryMib, ModalWorkerProfile,
        NetworkPolicy, PoolCapacity, ProfileDigest, RegionName, Sha256Digest, WorkQueueId,
        WorkerProfile, WorkerProfileId, WorkerTimeoutSeconds,
    };

    use super::{
        ManagedPoolInitializationRequest, PoolAlerts, PoolRow, ProviderAdapter, valid_bootstrap_url,
    };

    fn modal_profile() -> WorkerProfile {
        WorkerProfile {
            profile_id: WorkerProfileId::new("modal-cpu").unwrap(),
            provider: ManagedProvider::Modal(ModalWorkerProfile {
                app_name: "cloudlease-workers".to_owned(),
                runtime: ManagedRuntime::Sandbox,
                region: RegionName::new("us-east").unwrap(),
            }),
            image: ContainerImage::new(
                "registry.example/worker",
                "1".repeat(64).parse::<Sha256Digest>().unwrap(),
            )
            .unwrap(),
            command: vec!["/usr/local/bin/worker".to_owned()],
            cpu_millis: CpuMillis::new(2_000).unwrap(),
            memory_mib: MemoryMib::new(4096).unwrap(),
            timeout_seconds: WorkerTimeoutSeconds::new(3600).unwrap(),
            network: NetworkPolicy::Egress,
            registry_auth_secret: None,
            allowed_secrets: BTreeSet::new(),
            capacity_limit: PoolCapacity::new(4).unwrap(),
            capability_digest: CapabilityDigest::from_sha256([7; 32]),
        }
    }

    fn pool_row(profile: WorkerProfile) -> PoolRow {
        PoolRow {
            initialization: ManagedPoolInitializationRequest {
                pool: ManagedPoolRequest {
                    pool_id: ManagedPoolId::new(),
                    queue_id: "01912345-6789-7abc-8def-0123456789ab"
                        .parse::<WorkQueueId>()
                        .unwrap(),
                    profile_id: profile.profile_id.clone(),
                    profile_digest: ProfileDigest::for_profile(&profile).unwrap(),
                    capacity: PoolCapacity::new(1).unwrap(),
                    reuse: ManagedReusePolicy::QueueLifetime,
                    spend_cap_cents: None,
                },
                profile,
                bootstrap_url: "https://example.test/v1/work/bootstrap".to_owned(),
                queue_deadline_unix_seconds: 1_900_000_000,
            },
            draining: false,
            created_at_unix_seconds: 1,
            updated_at_unix_seconds: 1,
            next_slot: 0,
            retired_worker_count: 0,
            interrupted_worker_count: 4,
            retired_absence_digest: None,
            alerts: PoolAlerts::default(),
        }
    }

    #[test]
    fn stored_pool_rows_without_optional_counters_decode() {
        let row = pool_row(modal_profile());
        let mut value = serde_json::to_value(&row).unwrap();
        let object = value
            .as_object_mut()
            .expect("pool row serializes as an object");
        object.remove("interrupted_worker_count");
        object.remove("alerts");
        let decoded: PoolRow = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.interrupted_worker_count, 0);
        assert_eq!(decoded.alerts, PoolAlerts::default());
    }

    #[test]
    fn modal_pools_run_on_the_external_adapter() {
        assert_eq!(
            ProviderAdapter::for_pool(&pool_row(modal_profile())),
            ProviderAdapter::Modal
        );
    }

    #[test]
    fn bootstrap_urls_must_be_the_public_https_endpoint() {
        assert!(valid_bootstrap_url(
            "https://queue.example/v1/work/bootstrap"
        ));
        assert!(!valid_bootstrap_url(
            "http://queue.example/v1/work/bootstrap"
        ));
        assert!(!valid_bootstrap_url("https://queue.example/v1/work"));
    }
}
