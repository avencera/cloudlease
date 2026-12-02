//! Vast.ai workers on `cloudlease-core` holdings
//!
//! The pool object is the holdings' owner, named by its pool ID, and each launch is a new
//! generation. A launch:
//!
//! 1. checks the pool's spend cap, counting the new worker at its profile's highest price
//! 2. allocates a generation, whose spend counts from now, and a lease that ends at the
//!    profile's timeout or the queue's deadline, whichever is first
//! 3. takes a permit from the hourly spend gate weighted by that price
//! 4. records the requested slot and rents, so a lost answer is found by the instance label
//!
//! Every pass renews the lease of each worker that should keep running. Once the lease ends,
//! by drain, claim fence, deadline or a missed renewal, the instance is deleted and confirmed
//! gone; only then is the permit returned, the worker credential revoked and the slot marked
//! absent.

use cloudlease_core::{
    alarm::{Backoff, Wake},
    capacity::{AbsenceProof as GateAbsence, AcquireRequest, Permit, PermitUnits, ReleaseRequest},
    holding::{Holding, HoldingState},
    ids::{Generation, LeaseId, OwnerId, ResourceId},
    lease::Lease,
    time::UnixMillis,
};
use cloudlease_provider::vast::{ImageLogin, OfferCandidates, VastKind, VastSpec};
use cloudlease_queue::{
    AbsenceProof, BootstrapClaims, BootstrapToken, ManagedProvider, ManagedWorkerLifecycle,
    ProviderResourceId, VastLaunch, WorkerProfile,
};
use cloudlease_worker::{
    capacity::{Acquired, CapacityClient},
    error::CloudleaseError,
    owner, runtime,
    store::HoldingStore,
    vast::{WorkersVast, from_env},
};
use futures_util::{StreamExt as _, stream};
use worker::{Env, Result, SqlStorage, console_error};

use super::{
    ManagedWorkerPoolDurableObject, ReconcileError, ReconcileResult, count_interruption,
    decide::{
        CreateFailure, VastHealth, create_failure, interrupted, managed_failure, registry_host,
        registry_secret_names, vast_health, vast_lease_policy,
    },
    fresh_worker, pool_alert, sha256,
    state::{
        GenerationRow, PoolRow, PoolWorkerRow, load_generation, load_generations, load_workers,
        save_generation, save_pool, save_worker, stored_draining,
    },
};
use crate::{
    DEFAULT_RUN_SPEND_CAP_CENTS, GATE, GATE_OBJECT, QUEUE_RUN_SPEND_CAP_CENTS, VAST,
    alert::Priority,
    alerts::{notify, secret},
    spend::{self, SpendCheck},
    unix_seconds,
    wire::ManagedWorkerActivity,
};

/// How many of the cheapest offers one create tries
const OFFER_CANDIDATES: u8 = 5;
/// How long a slot waits after a create that rented nothing before it tries again
const RETRY_LAUNCH_SECONDS: i64 = 60;
/// The least bootstrap lifetime a new instance needs to pull its image and start
const MIN_BOOTSTRAP_REMAINING_SECONDS: i64 = 5 * 60;
/// How many holdings one housekeeping pass advances at once, so a stopping pool's deletes do
/// not wait behind each other's provider calls
const HOUSEKEEPING_CONCURRENCY: usize = 8;
/// How often a pool repeats the alert that the hourly spend gate refused it
const HOURLY_CAP_ALERT_SECONDS: i64 = 60 * 60;
const PERMIT_MARGIN: std::time::Duration = super::PERMIT_MARGIN;

/// The Vast.ai adapter, this object's holdings and the hourly spend gate
pub(super) struct VastContext {
    vast: WorkersVast,
    store: HoldingStore,
    gate: CapacityClient,
}

/// Reports whether every Vast.ai generation is released and its permit returned
pub(super) fn generations_settled(sql: &SqlStorage) -> Result<bool> {
    Ok(load_generations(sql)?
        .iter()
        .all(|generation| generation.ended_at.is_some() && generation.permit.is_none()))
}

/// Renews the lease of every worker that should keep running
///
/// A lease that has already ended stays ended: the slot's own step then sees it is no longer
/// live and tears the worker down.
pub(super) fn renew_leases(context: &VastContext, sql: &SqlStorage, pool: &PoolRow) -> Result<()> {
    let now = runtime::now();
    let policy = vast_lease_policy(&pool.initialization.profile);
    for (_, row) in load_workers(sql)? {
        let running = matches!(
            row.worker.lifecycle,
            ManagedWorkerLifecycle::Launching {
                provider_resource_id: Some(_)
            } | ManagedWorkerLifecycle::Active { .. }
        );
        let Some(generation) = row.generation.filter(|_| running) else {
            continue;
        };
        let Some(holding) = context.store.get::<VastKind>(generation)? else {
            continue;
        };
        let Some(lease_id) = holding.lease().map(|lease| lease.id().clone()) else {
            continue;
        };
        if let Ok(renewed) = holding.renew(&lease_id, now, &policy) {
            context.store.put(&renewed, now)?;
        }
    }
    Ok(())
}

/// Ends every live lease of a draining pool, so housekeeping deletes all its instances in
/// the same passes instead of one slot at a time
///
/// Each instance keeps billing until its delete is confirmed, and the spend check's teardown
/// allowance only covers a teardown that runs in parallel.
pub(super) fn end_all_leases(context: &VastContext) -> Result<()> {
    let now = runtime::now();
    for holding in context.store.list::<VastKind>()? {
        end_lease(context, holding, now)?;
    }
    Ok(())
}

impl ManagedWorkerPoolDurableObject {
    /// Builds the Vast.ai context, or stops the pool when the Worker has no Vast.ai key
    pub(super) async fn vast_context(
        &self,
        sql: &SqlStorage,
        pool: &mut PoolRow,
    ) -> Result<Option<VastContext>> {
        let vast = match from_env(&self.env, VAST) {
            Ok(Some(vast)) => vast,
            Ok(None) | Err(_) => {
                if !pool.draining {
                    let failure = managed_failure(
                        "provider_not_configured",
                        "Vast.ai is not configured on this Worker",
                        false,
                    );
                    self.stop_pool(sql, pool, &failure, None).await?;
                }
                return Ok(None);
            }
        };

        Ok(Some(VastContext {
            vast,
            store: HoldingStore::open(self.state.storage().sql())?,
            gate: CapacityClient::connect(&self.env, GATE, GATE_OBJECT)?,
        }))
    }

    /// Expires overdue leases, deletes the instances of ended ones, and returns the permits
    /// of generations proven gone
    pub(super) async fn vast_housekeeping(
        &self,
        context: &VastContext,
        sql: &SqlStorage,
    ) -> Result<()> {
        let now = runtime::now();
        let holdings = context.store.list::<VastKind>()?;
        // each holding owns its own generation row and permit, so they advance independently
        let results: Vec<_> = stream::iter(holdings)
            .map(|holding| advance_holding(context, sql, holding, now))
            .buffer_unordered(HOUSEKEEPING_CONCURRENCY)
            .collect()
            .await;
        for result in results {
            result?;
        }
        Ok(())
    }

    /// Stops the pool once its spend, with every live worker's teardown, reaches its cap
    pub(super) async fn check_vast_spend(
        &self,
        sql: &SqlStorage,
        pool: &mut PoolRow,
    ) -> Result<()> {
        let billed: Vec<_> = load_generations(sql)?
            .iter()
            .map(GenerationRow::billed)
            .collect();
        let cap = self.spend_cap_cents(pool);
        if let SpendCheck::Reached { accrued_cents } =
            spend::check(&billed, None, cap, runtime::now())
        {
            self.stop_for_spend_cap(sql, pool, accrued_cents, cap)
                .await?;
        }
        Ok(())
    }

    async fn stop_for_spend_cap(
        &self,
        sql: &SqlStorage,
        pool: &mut PoolRow,
        accrued_cents: u64,
        cap_cents: u64,
    ) -> Result<()> {
        let failure = managed_failure(
            "spend_cap_reached",
            "managed pool reached its spend cap, so its workers stopped",
            false,
        );
        let alert = (!pool.alerts.spend_cap).then(|| {
            pool_alert(
                pool,
                "reached its spend cap",
                format!(
                    "Pool {} spent {accrued_cents} of its {cap_cents} cent cap, counting each \
                     Vast.ai worker at its profile's highest price. Its workers are stopping.",
                    pool.initialization.pool.pool_id
                ),
                Priority::High,
            )
        });
        pool.alerts.spend_cap = true;
        self.stop_pool(sql, pool, &failure, alert).await
    }

    fn spend_cap_cents(&self, pool: &PoolRow) -> u64 {
        pool.initialization
            .pool
            .spend_cap_cents
            .map(std::num::NonZeroU64::get)
            .or_else(|| default_spend_cap(&self.env))
            .unwrap_or(DEFAULT_RUN_SPEND_CAP_CENTS)
    }

    pub(super) async fn reconcile_vast_worker(
        &self,
        context: Option<&VastContext>,
        sql: &SqlStorage,
        pool: &mut PoolRow,
        slot: u16,
        row: &mut PoolWorkerRow,
        activity: Option<&ManagedWorkerActivity>,
    ) -> ReconcileResult<()> {
        let now = unix_seconds();
        match row.worker.lifecycle.clone() {
            ManagedWorkerLifecycle::Requested if pool.draining => {
                self.settle_vast_absence(context, sql, row, None).await?;
            }
            ManagedWorkerLifecycle::Requested => {
                row.worker.lifecycle = ManagedWorkerLifecycle::Launching {
                    provider_resource_id: None,
                };
            }
            ManagedWorkerLifecycle::Launching {
                provider_resource_id: None,
            } if pool.draining => self.settle_vast_absence(context, sql, row, None).await?,
            ManagedWorkerLifecycle::Launching {
                provider_resource_id: None,
            } => {
                if row
                    .launch_not_before_unix_seconds
                    .is_none_or(|not_before| not_before <= now)
                {
                    self.launch_vast_worker(require(context)?, sql, pool, slot, row)
                        .await?;
                }
            }
            ManagedWorkerLifecycle::Launching {
                provider_resource_id: Some(provider_resource_id),
            } => {
                let context = require(context)?;
                let health = self
                    .vast_worker_health(context, row, &provider_resource_id)
                    .await?;
                if health != WorkerHealth::Alive {
                    if health == WorkerHealth::Interrupted {
                        count_interruption(pool, row, interrupted());
                    }
                    row.worker.lifecycle = ManagedWorkerLifecycle::Terminating {
                        provider_resource_id,
                    };
                } else if pool.draining
                    || row
                        .bootstrap_claims
                        .as_ref()
                        .is_some_and(|claims| !claims.is_live_at(now))
                    || matches!(activity, Some(ManagedWorkerActivity::ClaimsClosed { .. }))
                {
                    row.worker.lifecycle = ManagedWorkerLifecycle::Terminating {
                        provider_resource_id,
                    };
                } else if !matches!(
                    activity,
                    None | Some(ManagedWorkerActivity::PendingBootstrap)
                ) {
                    row.worker.lifecycle = ManagedWorkerLifecycle::Active {
                        provider_resource_id,
                        authenticated_at_unix_seconds: now,
                    };
                }
            }
            ManagedWorkerLifecycle::Active {
                provider_resource_id,
                ..
            } => {
                let context = require(context)?;
                let health = self
                    .vast_worker_health(context, row, &provider_resource_id)
                    .await?;
                if health == WorkerHealth::Interrupted {
                    count_interruption(pool, row, interrupted());
                }
                if pool.draining
                    || health != WorkerHealth::Alive
                    || matches!(activity, Some(ManagedWorkerActivity::ClaimsClosed { .. }))
                {
                    row.worker.lifecycle = ManagedWorkerLifecycle::Draining {
                        provider_resource_id,
                    };
                }
            }
            ManagedWorkerLifecycle::Draining {
                provider_resource_id,
            } => {
                row.worker.lifecycle = ManagedWorkerLifecycle::Terminating {
                    provider_resource_id,
                };
            }
            ManagedWorkerLifecycle::Terminating {
                provider_resource_id,
            } => {
                self.settle_vast_absence(context, sql, row, Some(provider_resource_id))
                    .await?;
            }
            ManagedWorkerLifecycle::Failed {
                failure,
                provider_resource_id,
            } if failure.retryable => {
                row.worker.lifecycle = ManagedWorkerLifecycle::Launching {
                    provider_resource_id,
                };
            }
            ManagedWorkerLifecycle::Failed {
                provider_resource_id: Some(provider_resource_id),
                ..
            } if pool.draining => {
                row.worker.lifecycle = ManagedWorkerLifecycle::Terminating {
                    provider_resource_id,
                };
            }
            ManagedWorkerLifecycle::Failed {
                provider_resource_id: None,
                ..
            } if pool.draining => self.settle_vast_absence(context, sql, row, None).await?,
            ManagedWorkerLifecycle::Failed { .. } | ManagedWorkerLifecycle::Absent { .. } => {}
        }
        Ok(())
    }

    /// Whether the slot's lease is live and its instance still runs
    async fn vast_worker_health(
        &self,
        context: &VastContext,
        row: &PoolWorkerRow,
        provider_resource_id: &ProviderResourceId,
    ) -> ReconcileResult<WorkerHealth> {
        let live = match row.generation {
            Some(generation) => context
                .store
                .get::<VastKind>(generation)?
                .is_some_and(|holding| holding.is_live(runtime::now())),
            None => false,
        };
        if !live {
            return Ok(WorkerHealth::Ended);
        }
        let id = instance_id(provider_resource_id)?;
        let instance = context.vast.client().show_instance(id).await.map_err(|_| {
            ReconcileError::Provider(managed_failure(
                "provider_unavailable",
                "Vast.ai did not answer an instance inspection",
                true,
            ))
        })?;
        Ok(
            match instance.map(|instance| vast_health(&instance.status)) {
                None | Some(VastHealth::Lost) => WorkerHealth::Interrupted,
                Some(VastHealth::Ended) => WorkerHealth::Ended,
                Some(VastHealth::Alive) => WorkerHealth::Alive,
            },
        )
    }

    /// Ends the slot's lease, deletes its instance, and once it is confirmed gone returns the
    /// permit, revokes the worker credential and marks the slot absent
    ///
    /// Until then the slot keeps its state and the next pass tries again.
    async fn settle_vast_absence(
        &self,
        context: Option<&VastContext>,
        sql: &SqlStorage,
        row: &mut PoolWorkerRow,
        provider_resource_id: Option<ProviderResourceId>,
    ) -> ReconcileResult<()> {
        let now = runtime::now();
        let evidence = match row.generation {
            Some(generation) => {
                let context = require(context)?;
                let Some(holding) = context.store.get::<VastKind>(generation)? else {
                    return Err(worker::Error::RustError(
                        "a Vast.ai generation has no holding".to_owned(),
                    )
                    .into());
                };
                let holding = end_lease(context, holding, now)?;
                let (holding, settled) = advance_holding(context, sql, holding, now).await?;
                if !settled {
                    return Ok(());
                }
                serde_json::to_vec(&(&holding, provider_resource_id.as_ref()))
                    .map_err(|error| worker::Error::RustError(error.to_string()))?
            }
            // the slot holds no generation; any it let go of settles before the pool reports
            // exact absence
            None => serde_json::to_vec(&("no live generation", row.worker.launch_id.as_str()))
                .map_err(|error| worker::Error::RustError(error.to_string()))?,
        };
        self.revoke_managed_worker(row).await?;
        row.worker.lifecycle = ManagedWorkerLifecycle::Absent {
            proof: AbsenceProof {
                launch_id: row.worker.launch_id.clone(),
                provider_resource_id,
                observed_at_unix_seconds: unix_seconds(),
                evidence_digest: sha256(&evidence),
            },
        };
        Ok(())
    }

    async fn launch_vast_worker(
        &self,
        context: &VastContext,
        sql: &SqlStorage,
        pool: &mut PoolRow,
        slot: u16,
        row: &mut PoolWorkerRow,
    ) -> ReconcileResult<()> {
        let now = runtime::now();
        if self.adopt_or_detach(context, sql, slot, row, now)? {
            return Ok(());
        }
        let profile = pool.initialization.profile.clone();
        let ManagedProvider::VastAi(vast_profile) = &profile.provider else {
            return Err(worker::Error::RustError("the pool profile is not Vast.ai".into()).into());
        };
        let cents_per_hour = vast_profile.max_hourly_price_cents.get();
        let units = u16::try_from(cents_per_hour)
            .ok()
            .and_then(|units| PermitUnits::new(units).ok())
            .ok_or_else(|| {
                ReconcileError::Provider(managed_failure(
                    "vast_price_out_of_range",
                    "the profile's hourly price exceeds what the spend gate can weigh",
                    false,
                ))
            })?;

        let billed: Vec<_> = load_generations(sql)?
            .iter()
            .map(GenerationRow::billed)
            .collect();
        let cap = self.spend_cap_cents(pool);
        if let SpendCheck::Reached { accrued_cents } =
            spend::check(&billed, Some(cents_per_hour), cap, now)
        {
            self.stop_for_spend_cap(sql, pool, accrued_cents, cap)
                .await?;
            return Ok(());
        }

        self.refresh_stale_identity(sql, slot, row).await?;
        let (claims, token) = self.prepare_bootstrap(pool, row).await?;
        let spec = self.vast_spec(pool, &profile, &claims, &token)?;

        let generation = next_generation(context, sql)?;
        save_generation(
            sql,
            &GenerationRow {
                generation,
                cents_per_hour,
                started_at: now,
                ended_at: None,
                permit: None,
            },
        )?;
        let owner = owner_id(pool)?;
        let holding = match start_holding(pool, &profile, row, owner.clone(), generation, now) {
            Ok(holding) => holding,
            Err(failure) => {
                end_generation(sql, generation, now)?;
                return Err(ReconcileError::Provider(failure));
            }
        };
        owner::save(&self.state.storage(), &context.store, &holding, now).await?;
        row.generation = Some(generation);
        save_worker(sql, slot, row)?;

        let lease_end = holding
            .lease()
            .map_or(now, |lease| lease.hard_deadline())
            .as_millis();
        let ttl = std::time::Duration::from_millis(lease_end.saturating_sub(now.as_millis()))
            .saturating_add(PERMIT_MARGIN);
        let request = AcquireRequest {
            owner_id: owner,
            generation,
            ttl_ms: u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX),
            units,
        };
        let acquired = context.gate.acquire(&request).await;
        match acquired {
            Ok(Acquired::Granted(permit)) => {
                record_permit(sql, generation, permit)?;
            }
            Ok(Acquired::Exhausted) => {
                abandon_unrented(context, sql, row, slot, generation, now).await?;
                self.alert_hourly_cap(sql, pool, cents_per_hour).await?;
                return Err(ReconcileError::Provider(managed_failure(
                    "hourly_spend_cap_reached",
                    "the hourly spend cap is reached, so the worker waits for capacity",
                    true,
                )));
            }
            Err(error) => {
                // the gate grants once per owner and generation, so asking again recovers a
                // permit whose answer was lost, and abandoning the generation returns it now
                // instead of leaving it held until its TTL
                // a stub that threw is broken, so ask through a new one
                let gate = CapacityClient::connect(&self.env, GATE, GATE_OBJECT)?;
                if let Ok(Acquired::Granted(permit)) = gate.acquire(&request).await {
                    record_permit(sql, generation, permit)?;
                }
                abandon_unrented(context, sql, row, slot, generation, now).await?;
                return Err(error.into());
            }
        }
        if stored_draining(sql)? {
            // the pool was cancelled while this pass waited; the draining pass settles the slot
            abandon_unrented(context, sql, row, slot, generation, now).await?;
            pool.draining = true;
            return Ok(());
        }

        let created = owner::create(
            &self.state.storage(),
            &context.store,
            &context.vast,
            generation,
            &VastSpec::Instance(spec),
            now,
        )
        .await;
        match created {
            Ok((id, _)) => {
                row.launch_not_before_unix_seconds = None;
                row.worker.lifecycle = ManagedWorkerLifecycle::Launching {
                    provider_resource_id: Some(provider_resource(&id)?),
                };
                Ok(())
            }
            Err(CloudleaseError::Provider(error)) => {
                self.handle_create_failure(context, sql, pool, slot, row, generation, &error)
                    .await
            }
            Err(error) => {
                // the create may have reached Vast.ai, so its instance is found by label
                detach_generation(context, sql, row, slot, generation, Rented::Maybe)?;
                Err(error.into())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_create_failure(
        &self,
        context: &VastContext,
        sql: &SqlStorage,
        pool: &mut PoolRow,
        slot: u16,
        row: &mut PoolWorkerRow,
        generation: Generation,
        error: &cloudlease_provider::error::ProviderError,
    ) -> ReconcileResult<()> {
        let now = runtime::now();
        match create_failure(error) {
            CreateFailure::NothingRented => {
                abandon_unrented(context, sql, row, slot, generation, now).await?;
                Err(ReconcileError::Provider(managed_failure(
                    "vast_no_capacity",
                    "no Vast.ai offer matching the profile could be rented",
                    true,
                )))
            }
            CreateFailure::Uncertain => {
                console_error!("cloudlease queue: Vast.ai create outcome is uncertain: {error}");
                detach_generation(context, sql, row, slot, generation, Rented::Maybe)?;
                Err(ReconcileError::Provider(managed_failure(
                    "vast_create_uncertain",
                    "the Vast.ai create outcome is uncertain, so any instance is deleted by \
                     its label and the worker launches again",
                    true,
                )))
            }
            CreateFailure::Refused => {
                detach_generation(context, sql, row, slot, generation, Rented::Maybe)?;
                if !pool.alerts.create_failure {
                    pool.alerts.create_failure = true;
                    save_pool(sql, pool)?;
                    let alert = pool_alert(
                        pool,
                        "cannot create Vast.ai workers",
                        format!(
                            "Vast.ai refused a create ({:?}): {error}. The pool is stopping; \
                             check VAST_API_KEY and the worker profile.",
                            error.code
                        ),
                        Priority::High,
                    );
                    notify(&self.env, &alert).await;
                }
                Err(ReconcileError::Provider(managed_failure(
                    "vast_create_refused",
                    "Vast.ai refused to create the worker",
                    false,
                )))
            }
        }
    }

    /// Reuses an instance this slot's generation already created, or ends that generation
    ///
    /// Returns true when the slot adopted a created instance. A generation still requesting
    /// has no create in flight, since an alarm never overlaps another, so its answer was lost:
    /// its lease ends and its instance, if any, is deleted by label.
    fn adopt_or_detach(
        &self,
        context: &VastContext,
        sql: &SqlStorage,
        slot: u16,
        row: &mut PoolWorkerRow,
        now: UnixMillis,
    ) -> ReconcileResult<bool> {
        let Some(generation) = row.generation else {
            return Ok(false);
        };
        if let Some(holding) = context.store.get::<VastKind>(generation)?
            && holding.is_live(now)
            && let Some(id) = holding.created(VastKind::Instance)
        {
            row.worker.lifecycle = ManagedWorkerLifecycle::Launching {
                provider_resource_id: Some(provider_resource(id)?),
            };
            return Ok(true);
        }
        detach_generation(context, sql, row, slot, generation, Rented::Maybe)?;
        Ok(false)
    }

    /// Gives a slot a new identity when its bootstrap claims are too old for a fresh instance,
    /// or when an instance it no longer tracks may hold its one-time token
    ///
    /// The queue binds claims to a worker ID for good, so new claims need a new worker. The
    /// old identity is revoked first, so a token a lost create delivered is useless, and a
    /// stray instance can never spend the token meant for the next one.
    async fn refresh_stale_identity(
        &self,
        sql: &SqlStorage,
        slot: u16,
        row: &mut PoolWorkerRow,
    ) -> Result<()> {
        let stale = row.identity_exposed
            || row.bootstrap_claims.as_ref().is_some_and(|claims| {
                !claims.is_live_at(unix_seconds().saturating_add(MIN_BOOTSTRAP_REMAINING_SECONDS))
            });
        if !stale {
            return Ok(());
        }
        self.revoke_managed_worker(row).await?;
        let mut worker = fresh_worker(slot)?;
        worker.lifecycle = row.worker.lifecycle.clone();
        worker.last_failure = row.worker.last_failure.clone();
        row.worker = worker;
        row.bootstrap_claims = None;
        row.identity_exposed = false;
        save_worker(sql, slot, row)
    }

    fn vast_spec(
        &self,
        pool: &PoolRow,
        profile: &WorkerProfile,
        claims: &BootstrapClaims,
        token: &BootstrapToken,
    ) -> ReconcileResult<cloudlease_provider::vast::VastInstanceSpec> {
        let invalid = |code: &str, message: &str| {
            ReconcileError::Provider(managed_failure(code, message, false))
        };
        let registry_auth = match &profile.registry_auth_secret {
            None => None,
            Some(binding) => Some(
                registry_login(&self.env, binding.as_str(), profile).ok_or_else(|| {
                    invalid(
                        "registry_auth_unavailable",
                        "the profile's registry login secret is missing or invalid",
                    )
                })?,
            ),
        };
        let candidates = OfferCandidates::new(OFFER_CANDIDATES)
            .map_err(|error| worker::Error::RustError(error.to_string()))?;
        profile
            .vast_instance_spec(VastLaunch {
                claims,
                token,
                bootstrap_url: &pool.initialization.bootstrap_url,
                registry_auth,
                offer_candidates: candidates,
            })
            .map_err(|error| {
                console_error!("cloudlease queue: Vast.ai launch is invalid: {error}");
                invalid(
                    "vast_launch_invalid",
                    "the worker profile cannot launch on Vast.ai",
                )
            })
    }

    async fn alert_hourly_cap(
        &self,
        sql: &SqlStorage,
        pool: &mut PoolRow,
        cents_per_hour: u32,
    ) -> Result<()> {
        let now = unix_seconds();
        if pool
            .alerts
            .hourly_cap_at_unix_seconds
            .is_some_and(|at| now < at.saturating_add(HOURLY_CAP_ALERT_SECONDS))
        {
            return Ok(());
        }
        pool.alerts.hourly_cap_at_unix_seconds = Some(now);
        save_pool(sql, pool)?;
        let alert = pool_alert(
            pool,
            "is held back by the hourly spend cap",
            format!(
                "A {cents_per_hour} cent/hour Vast.ai worker would take the Worker's workers \
                 past HOURLY_SPEND_CAP_CENTS, so it waits until capacity is returned."
            ),
            Priority::High,
        );
        notify(&self.env, &alert).await;
        Ok(())
    }
}

/// What an inspection found
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerHealth {
    Alive,
    /// The lease ended or the instance stopped running its command
    Ended,
    /// Vast.ai lost the instance or its host
    Interrupted,
}

fn require(context: Option<&VastContext>) -> ReconcileResult<&VastContext> {
    context.ok_or_else(|| {
        ReconcileError::Provider(managed_failure(
            "provider_not_configured",
            "Vast.ai is not configured on this Worker",
            false,
        ))
    })
}

fn default_spend_cap(env: &Env) -> Option<u64> {
    env.var(QUEUE_RUN_SPEND_CAP_CENTS)
        .ok()
        .and_then(|value| value.to_string().trim().parse().ok())
        .filter(|cents| *cents > 0)
}

fn owner_id(pool: &PoolRow) -> ReconcileResult<OwnerId> {
    // the sweep addresses an owner by name, so the owner ID must be the pool object's name
    OwnerId::parse(pool.initialization.pool.pool_id.as_str())
        .map_err(|error| worker::Error::RustError(error.to_string()).into())
}

fn start_holding(
    pool: &PoolRow,
    profile: &WorkerProfile,
    row: &PoolWorkerRow,
    owner: OwnerId,
    generation: Generation,
    now: UnixMillis,
) -> std::result::Result<Holding<VastKind>, cloudlease_queue::ManagedWorkerFailure> {
    let deadline = u64::try_from(pool.initialization.queue_deadline_unix_seconds)
        .ok()
        .and_then(|seconds| UnixMillis::new(seconds.saturating_mul(1_000)));
    let lease_id = LeaseId::parse(row.worker.launch_id.as_str()).map_err(|_| {
        managed_failure(
            "vast_launch_invalid",
            "the launch ID cannot name a lease",
            false,
        )
    })?;
    let lease =
        Lease::start(lease_id, &vast_lease_policy(profile), now, deadline).map_err(|_| {
            managed_failure(
                "queue_deadline_passed",
                "the queue deadline passed before the worker launched",
                false,
            )
        })?;
    Ok(Holding::leased(owner, generation, lease))
}

fn next_generation(context: &VastContext, sql: &SqlStorage) -> ReconcileResult<Generation> {
    let held = context.store.last_generation()?;
    let recorded = load_generations(sql)?.last().map(|row| row.generation);
    match held.max(recorded) {
        None => Ok(Generation::FIRST),
        Some(last) => last
            .next()
            .ok_or_else(|| worker::Error::RustError("generations are exhausted".to_owned()).into()),
    }
}

fn require_generation(sql: &SqlStorage, generation: Generation) -> Result<GenerationRow> {
    load_generation(sql, generation)?
        .ok_or_else(|| worker::Error::RustError("a Vast.ai generation is missing".to_owned()))
}

fn end_generation(sql: &SqlStorage, generation: Generation, at: UnixMillis) -> Result<()> {
    let mut row = require_generation(sql, generation)?;
    if row.ended_at.is_none() {
        row.ended_at = Some(at);
        save_generation(sql, &row)?;
    }
    Ok(())
}

/// Ends a live lease on the owner's authority, saving the change
fn end_lease(
    context: &VastContext,
    holding: Holding<VastKind>,
    now: UnixMillis,
) -> Result<Holding<VastKind>> {
    if holding.lease().is_none() {
        return Ok(holding);
    }
    let revoked = holding.revoke(now);
    context.store.put(&revoked, now)?;
    Ok(revoked)
}

/// Whether a generation a slot lets go of may have rented an instance
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rented {
    /// No create was sent, or Vast.ai answered that it rented nothing
    Nothing,
    /// A create may have reached Vast.ai, delivering the slot's bootstrap token
    Maybe,
}

/// Ends a generation the slot no longer uses and lets housekeeping delete what it created
fn detach_generation(
    context: &VastContext,
    sql: &SqlStorage,
    row: &mut PoolWorkerRow,
    slot: u16,
    generation: Generation,
    rented: Rented,
) -> Result<()> {
    let now = runtime::now();
    if let Some(holding) = context.store.get::<VastKind>(generation)? {
        end_lease(context, holding, now)?;
    }
    row.generation = None;
    row.identity_exposed |= rented == Rented::Maybe;
    row.launch_not_before_unix_seconds = Some(unix_seconds().saturating_add(RETRY_LAUNCH_SECONDS));
    save_worker(sql, slot, row)
}

/// Ends a generation that rented nothing: its spend stops and its permit returns at once
///
/// Its holding still searches the instance label once the settle time passes before it is
/// released, which costs one listing and finds nothing.
async fn abandon_unrented(
    context: &VastContext,
    sql: &SqlStorage,
    row: &mut PoolWorkerRow,
    slot: u16,
    generation: Generation,
    now: UnixMillis,
) -> Result<()> {
    detach_generation(context, sql, row, slot, generation, Rented::Nothing)?;
    end_generation(sql, generation, now)?;
    return_permit(context, sql, generation).await?;
    Ok(())
}

fn record_permit(sql: &SqlStorage, generation: Generation, permit: Permit) -> Result<()> {
    let mut row = require_generation(sql, generation)?;
    row.permit = Some(permit);
    save_generation(sql, &row)
}

/// Returns a generation's permit, reporting whether none is left outstanding
async fn return_permit(
    context: &VastContext,
    sql: &SqlStorage,
    generation: Generation,
) -> Result<bool> {
    let mut row = require_generation(sql, generation)?;
    let Some(permit) = row.permit.clone() else {
        return Ok(true);
    };
    let request = ReleaseRequest {
        permit_id: permit.permit_id,
        owner_id: permit.owner_id,
        generation: permit.generation,
        owner_absent: GateAbsence,
    };
    if let Err(error) = context.gate.release(&request).await {
        console_error!("cloudlease queue: the gate did not take back a permit: {error}");
        return Ok(false);
    }
    row.permit = None;
    save_generation(sql, &row)?;
    Ok(true)
}

/// Expires, reaps and settles one holding, returning it and whether it is released with its
/// spend ended and its permit returned
async fn advance_holding(
    context: &VastContext,
    sql: &SqlStorage,
    holding: Holding<VastKind>,
    now: UnixMillis,
) -> Result<(Holding<VastKind>, bool)> {
    let mut holding = holding;
    if let Some(expired) = holding.expire(now) {
        context.store.put(&expired, now)?;
        holding = expired;
    }
    let due = match holding.wake() {
        Some(Wake::Now) => true,
        Some(Wake::At(at)) => at <= now,
        None => false,
    };
    if due && matches!(holding.state(), HoldingState::Releasing { .. }) {
        let clock = || runtime::now().max(now);
        match cloudlease_provider::reaper::reap(&context.vast, &holding, clock, &Backoff::default())
            .await
        {
            Ok(reaped) => {
                for error in &reaped.errors {
                    console_error!(
                        "cloudlease queue: Vast.ai cleanup of generation {} failed: {error}",
                        holding.generation()
                    );
                }
                context.store.put(&reaped.holding, clock())?;
                holding = reaped.holding;
            }
            Err(error) => console_error!("cloudlease queue: Vast.ai cleanup refused: {error}"),
        }
    }
    let HoldingState::Released { at, .. } = holding.state() else {
        return Ok((holding, false));
    };
    let generation = holding.generation();
    if load_generation(sql, generation)?.is_none() {
        return Ok((holding, true));
    }
    end_generation(sql, generation, *at)?;
    let returned = return_permit(context, sql, generation).await?;
    Ok((holding, returned))
}

/// Reads `CLOUDLEASE_SECRET_<NAME>` as `USER:PASSWORD` into a pull-only login for the
/// image's registry
///
/// Only a Vast.ai profile's `registry_auth_secret` is ever resolved, never its worker secrets,
/// which validation refuses for an untrusted provider.
fn registry_login(env: &Env, binding: &str, profile: &WorkerProfile) -> Option<ImageLogin> {
    let value = registry_secret_names(binding)?
        .iter()
        .find_map(|name| secret(env, name))?;
    let (username, password) = value.split_once(':')?;

    ImageLogin::parse(username, password, registry_host(&profile.image.repository)).ok()
}

fn instance_id(provider_resource_id: &ProviderResourceId) -> ReconcileResult<u64> {
    provider_resource_id.as_str().parse().map_err(|_| {
        ReconcileError::Provider(managed_failure(
            "provider_contract",
            "a Vast.ai instance ID is not a number",
            false,
        ))
    })
}

fn provider_resource(id: &ResourceId) -> ReconcileResult<ProviderResourceId> {
    ProviderResourceId::new(id.as_str())
        .map_err(|error| worker::Error::RustError(error.to_string()).into())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        num::{NonZeroU8, NonZeroU16, NonZeroU32},
    };

    use cloudlease_core::{ids::Generation, time::UnixMillis};
    use cloudlease_queue::{
        CapabilityDigest, ContainerImage, CpuMillis, LaunchId, ManagedPoolId, ManagedPoolRequest,
        ManagedProvider, ManagedReusePolicy, ManagedWorker, ManagedWorkerLifecycle, MemoryMib,
        NetworkPolicy, PoolCapacity, ProfileDigest, Sha256Digest, VastAiProviderProfile,
        WorkQueueId, WorkerId, WorkerProfile, WorkerProfileId, WorkerTimeoutSeconds,
    };

    use super::{owner_id, start_holding};
    use crate::pool_object::state::{
        ManagedPoolInitializationRequest, PoolAlerts, PoolRow, PoolWorkerRow,
    };

    const NOW_SECONDS: u64 = 1_800_000_000;

    fn vast_profile(timeout_seconds: u32) -> WorkerProfile {
        WorkerProfile {
            profile_id: WorkerProfileId::new("vast-4090").unwrap(),
            provider: ManagedProvider::vast_ai(VastAiProviderProfile {
                gpu_name: "RTX_4090".to_owned(),
                num_gpus: NonZeroU8::new(1).unwrap(),
                min_reliability_percent: 98,
                max_hourly_price_cents: NonZeroU32::new(75).unwrap(),
                disk_gb: NonZeroU16::new(64).unwrap(),
                min_cuda: None,
                geolocations: BTreeSet::new(),
                verified_only: true,
            }),
            image: ContainerImage::new(
                "registry.example/worker",
                "1".repeat(64).parse::<Sha256Digest>().unwrap(),
            )
            .unwrap(),
            command: vec!["/usr/local/bin/worker".to_owned()],
            cpu_millis: CpuMillis::new(2_000).unwrap(),
            memory_mib: MemoryMib::new(4096).unwrap(),
            timeout_seconds: WorkerTimeoutSeconds::new(timeout_seconds).unwrap(),
            network: NetworkPolicy::Egress,
            registry_auth_secret: None,
            allowed_secrets: BTreeSet::new(),
            capacity_limit: PoolCapacity::new(4).unwrap(),
            capability_digest: CapabilityDigest::from_sha256([7; 32]),
        }
    }

    fn pool(profile: WorkerProfile, queue_deadline_unix_seconds: i64) -> PoolRow {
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
                queue_deadline_unix_seconds,
            },
            draining: false,
            created_at_unix_seconds: 1,
            updated_at_unix_seconds: 1,
            next_slot: 0,
            retired_worker_count: 0,
            interrupted_worker_count: 0,
            retired_absence_digest: None,
            alerts: PoolAlerts::default(),
        }
    }

    fn slot() -> PoolWorkerRow {
        PoolWorkerRow::requested(
            ManagedWorker {
                worker_id: WorkerId::new("managed-0-worker").unwrap(),
                launch_id: LaunchId::new(),
                lifecycle: ManagedWorkerLifecycle::Requested,
                last_failure: None,
            },
            0,
        )
    }

    fn hard_deadline_seconds(pool: &PoolRow) -> Result<u64, String> {
        let now = UnixMillis::new(NOW_SECONDS * 1_000).unwrap();
        let owner = owner_id(pool).map_err(|_| "owner".to_owned())?;
        start_holding(
            pool,
            &pool.initialization.profile,
            &slot(),
            owner,
            Generation::FIRST,
            now,
        )
        .map(|holding| holding.lease().unwrap().hard_deadline().as_millis() / 1_000)
        .map_err(|failure| failure.code)
    }

    #[test]
    fn a_vast_lease_ends_at_the_profile_timeout_or_the_queue_deadline_whichever_is_first() {
        let far = i64::try_from(NOW_SECONDS + 86_400).unwrap();
        let near = i64::try_from(NOW_SECONDS + 600).unwrap();

        assert_eq!(
            hard_deadline_seconds(&pool(vast_profile(3_600), far)),
            Ok(NOW_SECONDS + 3_600)
        );
        assert_eq!(
            hard_deadline_seconds(&pool(vast_profile(3_600), near)),
            Ok(NOW_SECONDS + 600)
        );
    }

    #[test]
    fn a_passed_queue_deadline_refuses_the_launch() {
        let past = i64::try_from(NOW_SECONDS - 1).unwrap();
        assert_eq!(
            hard_deadline_seconds(&pool(vast_profile(3_600), past)),
            Err("queue_deadline_passed".to_owned())
        );
    }
}
