//! Idempotent queue initialization

use cloudlease_queue::{
    BootstrapClaims, LaunchId, ManagedPoolId, ManagedReusePolicy, QueueRequest, QueueState,
    WorkProtocolVersion, WorkUnitSpec, WorkUnitState, WorkerCredential, WorkerCredentialHash,
    WorkerId,
};

use super::{MAX_SAFE_COUNT, QueueService, ServiceError};
use crate::store::{
    ManagedClaimsCloseReason, ManagedWorkerAdmissionRow, ManagedWorkerAdmissionState,
    ManagedWorkerLeaseActivity, NewUnitEvent, QueueControlRow, QueueRow, QueueStore,
    QueueWorkerSource, UnitEventKind, UnitRow,
};
use crate::wire::{
    ManagedClaimsCloseReasonWire, ManagedPoolReconcileResponse, ManagedWorkerActivity,
    ManagedWorkerActivityStatus,
};

/// Longest accepted distance between the observation time and a queue deadline
///
/// A deadline further out than this is a unit mistake, typically milliseconds
/// submitted as seconds. Accepting it would silently disable deadline
/// enforcement for the life of the queue and hand the alarm a `Date` far
/// outside the range the runtime can schedule.
const MAX_DEADLINE_HORIZON_SECONDS: i64 = 100 * 365 * 24 * 60 * 60;

/// Maximum time an authenticated command worker may hold no active lease
pub const MANAGED_COMMAND_IDLE_TIMEOUT_SECONDS: i64 = 5 * 60;

/// One immutable queue definition and its exclusive worker authority source
#[derive(Debug)]
pub struct QueueInitialization {
    /// Immutable queue policy
    pub request: QueueRequest,
    /// Complete explicit ordered unit manifest
    pub units: Vec<WorkUnitSpec>,
    /// Exclusive external or managed worker source
    pub worker_source: QueueWorkerSource,
}

/// Result of an idempotent initialization request
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueReservation {
    /// This request created the queue and its units
    Created,
    /// The identical queue already exists
    Existing,
}

impl<S: QueueStore + ?Sized> QueueService<'_, S> {
    /// Creates the queue this object owns, or confirms an identical one exists
    pub fn initialize(
        &mut self,
        initialization: &QueueInitialization,
    ) -> Result<QueueReservation, ServiceError> {
        let QueueInitialization {
            request,
            units,
            worker_source,
        } = initialization;
        // identity is settled before any validation so that a retry of an
        // accepted creation still replays once its deadline has elapsed. The
        // digest covers every field of the request, including the deadline, so a
        // request that matches an existing queue was already validated once
        let request_digest = request.request_digest()?;
        if let Some(existing) = self.store.queue()? {
            if existing.queue_id != request.queue_id
                || existing.request_digest != request_digest
                || existing.worker_source != *worker_source
            {
                return Err(ServiceError::QueueConflict);
            }
            return Ok(QueueReservation::Existing);
        }

        if request.protocol.version != WorkProtocolVersion::V3 {
            return Err(ServiceError::InvalidRequest(
                "new queues require work protocol version 3",
            ));
        }

        request
            .validate_units(units)
            .map_err(|_| ServiceError::InvalidRequest("queue manifest is not valid"))?;
        if request.deadline_unix_seconds <= self.now {
            return Err(ServiceError::InvalidRequest(
                "queue deadline already elapsed",
            ));
        }
        if request.deadline_unix_seconds.saturating_sub(self.now) > MAX_DEADLINE_HORIZON_SECONDS {
            return Err(ServiceError::InvalidRequest(
                "queue deadline is more than 100 years away",
            ));
        }
        if units.iter().any(|unit| {
            unit.progress_total
                .is_some_and(|total| total.get() > MAX_SAFE_COUNT)
        }) {
            return Err(ServiceError::InvalidRequest(
                "unit progress total exceeds the safe integer range",
            ));
        }

        self.store.put_queue(&QueueRow {
            queue_id: request.queue_id.clone(),
            request_digest,
            request: request.clone(),
            protocol: request.protocol.clone(),
            controls: QueueControlRow {
                max_active_leases: request.max_active_leases,
                claim_mode: cloudlease_queue::QueueClaimMode::Open,
            },
            state: QueueState::Active,
            worker_source: worker_source.clone(),
            created_at: self.now,
            updated_at: self.now,
        })?;
        for unit in units {
            self.store.put_unit(&UnitRow {
                unit_id: unit.unit_id.clone(),
                ordinal: unit.ordinal,
                payload: serde_json::to_string(&unit.payload)?,
                payload_digest: unit.payload_digest.clone(),
                artifact_access_specs: unit.artifact_access_specs.clone(),
                progress_total: unit.progress_total,
                state: WorkUnitState::Pending,
                attempt_count: 0,
                active_lease_id: None,
                result_digest: None,
                result: None,
                failure_category: None,
                failure_reason: None,
                created_at: self.now,
                updated_at: self.now,
            })?;
            self.append_event(NewUnitEvent {
                unit_id: &unit.unit_id,
                lease_id: None,
                kind: UnitEventKind::Created,
                observed_at: self.now,
                detail: None,
            })?;
        }
        Ok(QueueReservation::Created)
    }

    /// Verifies a presented credential against the stored queue verifier
    ///
    /// An object that holds no queue answers exactly like a wrong credential.
    /// Reporting the missing queue instead would let an unauthenticated caller
    /// probe which queue identities exist.
    pub fn verify_worker_credential(
        &self,
        credential: &cloudlease_queue::WorkerCredential,
    ) -> Result<bool, ServiceError> {
        Ok(self.worker_credential_hash(credential)?.is_some())
    }

    /// Returns the current verifier when a worker credential is valid
    ///
    /// The verifier is the credential generation bound into capability
    /// admissions; the plaintext credential does not leave this boundary
    pub fn worker_credential_hash(
        &self,
        credential: &cloudlease_queue::WorkerCredential,
    ) -> Result<Option<WorkerCredentialHash>, ServiceError> {
        let credential_hash = credential.hash();
        let Some(queue) = self.store.queue()? else {
            return Ok(None);
        };
        match queue.worker_source {
            QueueWorkerSource::External(expected) => {
                Ok(expected.verifies(credential).then_some(expected))
            }
            QueueWorkerSource::Managed { .. } => Ok(self
                .store
                .managed_worker_admission_by_credential(credential_hash)?
                .and_then(|admission| admission.state.credential_hash().map(|_| credential_hash))),
        }
    }

    /// Registers exact one-time bootstrap claims before provider launch
    pub fn register_managed_worker(
        &mut self,
        claims: &BootstrapClaims,
    ) -> Result<(), ServiceError> {
        let queue = self.require_queue()?;
        let QueueWorkerSource::Managed { pool_id, .. } = queue.worker_source else {
            return Err(ServiceError::InvalidRequest(
                "external queues cannot register managed workers",
            ));
        };
        if claims.queue_id != queue.queue_id || claims.pool_id != pool_id {
            return Err(ServiceError::InvalidRequest(
                "managed worker claims name another queue or pool",
            ));
        }
        if let Some(existing) = self.store.managed_worker_admission(&claims.worker_id)? {
            if existing.claims != *claims {
                return Err(ServiceError::QueueConflict);
            }
            return Ok(());
        }
        self.store
            .put_managed_worker_admission(&ManagedWorkerAdmissionRow {
                claims: claims.clone(),
                state: ManagedWorkerAdmissionState::PendingBootstrap,
            })
            .map_err(Into::into)
    }

    /// Consumes exact bootstrap claims and binds a worker-specific runtime credential
    pub fn consume_managed_bootstrap(
        &mut self,
        claims: &BootstrapClaims,
        credential: &WorkerCredential,
    ) -> Result<(), ServiceError> {
        if !claims.is_live_at(self.now) {
            return Err(ServiceError::Unauthorized);
        }
        let Some(mut admission) = self.store.managed_worker_admission(&claims.worker_id)? else {
            return Err(ServiceError::Unauthorized);
        };
        if admission.claims != *claims
            || !matches!(
                admission.state,
                ManagedWorkerAdmissionState::PendingBootstrap
            )
        {
            return Err(ServiceError::Unauthorized);
        }
        admission.state = ManagedWorkerAdmissionState::ClaimsOpen {
            credential_hash: credential.hash(),
            authenticated_at: self.now,
        };
        self.store.put_managed_worker_admission(&admission)?;
        Ok(())
    }

    /// Returns the managed identity bound to a valid runtime credential
    pub fn managed_worker_for_credential(
        &self,
        credential: &WorkerCredential,
    ) -> Result<Option<(WorkerCredentialHash, cloudlease_queue::WorkerId)>, ServiceError> {
        let credential_hash = credential.hash();
        Ok(self
            .store
            .managed_worker_admission_by_credential(credential_hash)?
            .filter(|admission| admission.state.authenticated_at().is_some())
            .map(|admission| (credential_hash, admission.claims.worker_id)))
    }

    /// Atomically observes pool demand and closes claims for idle command workers
    pub fn reconcile_managed_pool(
        &mut self,
        pool_id: &ManagedPoolId,
        close_idle_claims: bool,
    ) -> Result<ManagedPoolReconcileResponse, ServiceError> {
        let queue = self.require_queue()?;
        if !matches!(
            queue.worker_source,
            QueueWorkerSource::Managed {
                pool_id: ref expected,
                ..
            } if expected == pool_id
        ) {
            return Err(ServiceError::InvalidRequest(
                "managed pool does not own this queue",
            ));
        }

        let mut workers = Vec::new();
        for mut admission in self.store.managed_worker_admissions()? {
            if admission.claims.pool_id != *pool_id {
                continue;
            }
            let lease_activity = self
                .store
                .managed_worker_lease_activity(&admission.claims.worker_id)?;
            let had_lease = match lease_activity {
                ManagedWorkerLeaseActivity::Leased => true,
                ManagedWorkerLeaseActivity::Idle { latest_finished_at } => {
                    latest_finished_at.is_some()
                }
            };
            let activity = match admission.state.clone() {
                ManagedWorkerAdmissionState::PendingBootstrap => {
                    ManagedWorkerActivity::PendingBootstrap
                }
                ManagedWorkerAdmissionState::ClaimsOpen {
                    credential_hash,
                    authenticated_at,
                } => match lease_activity {
                    ManagedWorkerLeaseActivity::Leased => ManagedWorkerActivity::Leased,
                    ManagedWorkerLeaseActivity::Idle { latest_finished_at } => {
                        let since_unix_seconds = latest_finished_at.unwrap_or(authenticated_at);
                        if close_idle_claims
                            && self.now
                                >= since_unix_seconds
                                    .saturating_add(MANAGED_COMMAND_IDLE_TIMEOUT_SECONDS)
                        {
                            admission.state = ManagedWorkerAdmissionState::ClaimsClosed {
                                credential_hash,
                                authenticated_at,
                                closed_at: self.now,
                                reason: ManagedClaimsCloseReason::IdleTimeout,
                            };
                            self.store.put_managed_worker_admission(&admission)?;
                            ManagedWorkerActivity::ClaimsClosed {
                                reason: ManagedClaimsCloseReasonWire::IdleTimeout,
                                closed_at_unix_seconds: self.now,
                                had_lease,
                            }
                        } else {
                            ManagedWorkerActivity::Idle {
                                since_unix_seconds,
                                had_lease,
                            }
                        }
                    }
                },
                ManagedWorkerAdmissionState::ClaimsClosed {
                    closed_at, reason, ..
                } => ManagedWorkerActivity::ClaimsClosed {
                    reason: close_reason_wire(reason),
                    closed_at_unix_seconds: closed_at,
                    had_lease,
                },
            };
            workers.push(ManagedWorkerActivityStatus {
                worker_id: admission.claims.worker_id,
                launch_id: admission.claims.launch_id,
                activity,
            });
        }
        let queue = self.queue_overview_status()?;
        Ok(ManagedPoolReconcileResponse { queue, workers })
    }

    /// Records the first accepted lease outcome for a managed worker
    pub(super) fn mark_managed_lease_finished(
        &mut self,
        worker_id: &cloudlease_queue::WorkerId,
    ) -> Result<(), ServiceError> {
        let queue = self.require_queue()?;
        let QueueWorkerSource::Managed { reuse, .. } = queue.worker_source else {
            return Err(ServiceError::Unauthorized);
        };
        if reuse != ManagedReusePolicy::SingleLease {
            return Ok(());
        }
        let Some(mut admission) = self.store.managed_worker_admission(worker_id)? else {
            return Err(ServiceError::Unauthorized);
        };
        admission.state = match admission.state {
            ManagedWorkerAdmissionState::ClaimsOpen {
                credential_hash,
                authenticated_at,
            } => ManagedWorkerAdmissionState::ClaimsClosed {
                credential_hash,
                authenticated_at,
                closed_at: self.now,
                reason: ManagedClaimsCloseReason::SingleLeaseFinished,
            },
            ManagedWorkerAdmissionState::ClaimsClosed { .. } => return Ok(()),
            ManagedWorkerAdmissionState::PendingBootstrap => {
                return Err(ServiceError::Unauthorized);
            }
        };
        self.store.put_managed_worker_admission(&admission)?;
        Ok(())
    }

    /// Revokes one exact managed worker after provider absence is proved
    pub fn revoke_managed_worker(
        &mut self,
        worker_id: &WorkerId,
        launch_id: &LaunchId,
    ) -> Result<(), ServiceError> {
        let queue = self.require_queue()?;
        if !matches!(queue.worker_source, QueueWorkerSource::Managed { .. }) {
            return Err(ServiceError::InvalidRequest(
                "external queues cannot revoke managed workers",
            ));
        }
        let Some(admission) = self.store.managed_worker_admission(worker_id)? else {
            return Ok(());
        };
        if admission.claims.launch_id != *launch_id {
            return Err(ServiceError::QueueConflict);
        }
        self.store.delete_managed_worker_admission(worker_id)?;
        Ok(())
    }
}

const fn close_reason_wire(reason: ManagedClaimsCloseReason) -> ManagedClaimsCloseReasonWire {
    match reason {
        ManagedClaimsCloseReason::SingleLeaseFinished => {
            ManagedClaimsCloseReasonWire::SingleLeaseFinished
        }
        ManagedClaimsCloseReason::IdleTimeout => ManagedClaimsCloseReasonWire::IdleTimeout,
    }
}
