//! Durable queue transitions for one Durable Object
//!
//! Every transition is a synchronous function over a [`QueueStore`]. Nothing
//! here reads a clock, performs I/O, or awaits, so the Worker glue supplies the
//! current time and the whole transition commits as one Durable Object storage
//! transaction.

pub mod artifact;
pub mod capability;
pub mod claim;
pub mod init;
pub mod lease;
pub mod operator;
pub mod reap;

#[cfg(test)]
mod tests;

use std::num::NonZeroU16;

use cloudlease_queue::{
    ArtifactAccessSpecs, ArtifactAccessState, CapabilityError, LeaseId, MutationId,
    PublishWorkerObservationRequest, QueueClaimMode, QueueRequest, QueueState, RandomError,
    RequestDigest, WorkAction, WorkAssignment, WorkErrorCode, WorkFailureCategory,
    WorkPayloadDigest, WorkQueueId, WorkResult, WorkUnitId, WorkUnitState, WorkerId, WorkerLogLine,
    WorkerLogPage, WorkerLogsRequest,
};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use thiserror::Error;

use crate::authority::{QueueAuthority, requires_operator};
use crate::store::{
    LeaseRow, MutationOperation, MutationRow, NewUnitEvent, QueuePolicy, QueueRow, QueueStore,
    StoreError, UnitRow, WorkerLogRow, WorkerRow, WorkerTelemetryRow,
};

pub use artifact::{ArtifactAccessAuthorization, ArtifactAccessAuthorizationPlan};

/// Shortest window for which renewal replay records are kept
///
/// A caller retries an uncertain delivery within seconds, so one hour covers
/// every realistic retry while bounding the row count of a long-running queue,
/// while a queue whose leases run longer than that scales the window up; see
/// [`reap`]. Only renewals are pruned; every other replay record is kept for the
/// life of the queue.
pub const MUTATION_RETENTION_SECONDS: i64 = 60 * 60;

/// Largest count that survives the JavaScript number boundary intact
///
/// Durable Object SQLite binds integers through JavaScript numbers, so a count
/// above this cannot round-trip. The store rejects one as corrupt durable
/// state, which is a retryable 503; rejecting it here instead tells the caller
/// that the request itself is wrong.
pub const MAX_SAFE_COUNT: u64 = (1 << 53) - 1;

/// Multiplier that turns the lease duration into a worker freshness window
const FRESHNESS_LEASE_MULTIPLIER: i64 = 2;

/// Retained log lines per worker before the oldest are evicted
const RETAINED_WORKER_LOG_ROWS: u64 = 1_000;

/// How long a terminal queue keeps worker telemetry and logs for post-mortems
///
/// Observability is at its most valuable right after a queue ends, so the rows
/// outlive the terminal transition by a day rather than being dropped with it.
pub const RETAINED_OBSERVABILITY_SECONDS: i64 = 24 * 60 * 60;

/// Durable queue transitions bound to one store and one observation time
pub struct QueueService<'a, S: QueueStore + ?Sized> {
    store: &'a mut S,
    now: i64,
}

impl<'a, S: QueueStore + ?Sized> QueueService<'a, S> {
    /// Binds a store to the current time in whole Unix seconds
    pub fn new(store: &'a mut S, now: i64) -> Self {
        Self { store, now }
    }

    /// Executes one authorized protocol action against durable state
    pub fn execute(
        &mut self,
        action: WorkAction,
        authority: QueueAuthority,
    ) -> Result<WorkResult, ServiceError> {
        let managed_worker_id = authority.managed_worker_id().cloned();
        let finishes_lease = matches!(action, WorkAction::Complete(_) | WorkAction::Fail(_));
        let worker_hash = match (requires_operator(&action), &authority) {
            (true, QueueAuthority::Operator) => None,
            (false, QueueAuthority::Worker(credential_hash)) => Some(*credential_hash),
            (
                false,
                QueueAuthority::ManagedWorker {
                    credential_hash, ..
                },
            ) => Some(*credential_hash),
            _ => return Err(ServiceError::Unauthorized),
        };

        if let Some(expected) = &managed_worker_id
            && action_worker_id(&action) != Some(expected)
        {
            return Err(ServiceError::Unauthorized);
        }

        if let Some(credential_hash) = worker_hash {
            self.prepare_worker_action(&action, credential_hash)?;
        }
        let worker_id = action_worker_id(&action).cloned();
        let result = self.execute_action(action)?;
        if let (Some(credential_hash), Some(worker_id)) = (worker_hash, worker_id) {
            self.refresh_worker_admission(&worker_id, credential_hash)?;
        }
        if finishes_lease && let Some(worker_id) = managed_worker_id {
            self.mark_managed_lease_finished(&worker_id)?;
        }
        Ok(result)
    }

    fn execute_action(&mut self, action: WorkAction) -> Result<WorkResult, ServiceError> {
        match action {
            WorkAction::Register(request) => {
                self.register(&request.worker_id, &request.mutation_id)
            }
            WorkAction::Heartbeat(request) => {
                self.heartbeat(&request.worker_id, &request.mutation_id)
            }
            WorkAction::Claim(request) => self.claim(&request.worker_id, &request.mutation_id),
            WorkAction::Renew(request) => self.renew(&request),
            WorkAction::Complete(request) => self.complete(&request),
            WorkAction::Fail(request) => self.fail(&request),
            WorkAction::QueueSummary(_) => Ok(WorkResult::QueueSummary(self.queue_summary()?)),
            WorkAction::WorkerSummaries(_) => {
                Ok(WorkResult::WorkerSummaries(self.worker_summaries()?))
            }
            WorkAction::QueueControls(_) => Ok(WorkResult::QueueControls(self.queue_controls()?)),
            WorkAction::QueueClaimControl(_) => {
                Ok(WorkResult::QueueClaimControl(self.queue_claim_control()?))
            }
            WorkAction::UnitSummaries(request) => {
                Ok(WorkResult::UnitSummaries(self.unit_summaries(&request)?))
            }
            WorkAction::UnitResults(request) => {
                Ok(WorkResult::UnitResults(self.unit_results(&request)?))
            }
            WorkAction::UnitInspection(request) => {
                Ok(WorkResult::UnitInspection(self.inspect_unit(&request)?))
            }
            WorkAction::PublishWorkerObservation(request) => {
                self.publish_worker_observation(&request)
            }
            WorkAction::WorkerLogs(request) => {
                Ok(WorkResult::WorkerLogs(self.worker_logs(&request)?))
            }
            WorkAction::Cancel(request) => self.cancel(&request),
            WorkAction::Requeue(request) => self.requeue(&request),
            WorkAction::SetMaxActiveLeases(request) => self.set_max_active_leases(&request),
            WorkAction::SetQueueClaimMode(request) => self.set_queue_claim_mode(&request),
            WorkAction::ResolveArtifactAccess(request) => {
                match self.authorize_artifact_access(&request)? {
                    ArtifactAccessAuthorization::Terminal(outcome) => {
                        Ok(WorkResult::ArtifactAccessResolved(
                            cloudlease_queue::ArtifactAccessResolution::Terminal(outcome),
                        ))
                    }
                    ArtifactAccessAuthorization::Authorized(_) => {
                        Err(ServiceError::InvalidRequest(
                            "artifact access issuer dispatch requires the queue object",
                        ))
                    }
                }
            }
        }
    }

    /// Returns the queue row or reports that this object holds no queue
    fn require_queue(&self) -> Result<QueueRow, ServiceError> {
        self.store.queue()?.ok_or(ServiceError::QueueNotFound)
    }

    /// Returns one unit named by a caller
    fn require_unit(&self, unit_id: &WorkUnitId) -> Result<UnitRow, ServiceError> {
        self.store.unit(unit_id)?.ok_or(ServiceError::UnknownUnit)
    }

    /// Returns one unit referenced by durable state rather than by a caller
    fn require_owned_unit(&self, unit_id: &WorkUnitId) -> Result<UnitRow, ServiceError> {
        self.store
            .unit(unit_id)?
            .ok_or(ServiceError::Corrupt("lease references a missing unit"))
    }

    fn require_unit_lease(
        &self,
        lease: &LeaseRow,
    ) -> Result<crate::store::UnitLease, ServiceError> {
        self.store
            .unit_lease(&lease.unit_id)?
            .ok_or(ServiceError::Corrupt("lease references a missing unit"))
    }

    fn require_lease(&self, lease_id: LeaseId) -> Result<LeaseRow, ServiceError> {
        self.store
            .lease(lease_id)?
            .ok_or(ServiceError::LeaseMismatch)
    }

    /// Records the latest authenticated contact for one worker
    fn touch_worker(
        &mut self,
        worker_id: &WorkerId,
        mutation_id: &MutationId,
    ) -> Result<(), ServiceError> {
        let worker = match self.store.worker(worker_id)? {
            Some(mut worker) => {
                worker.last_seen_at = self.now;
                worker.last_mutation_id = mutation_id.clone();
                worker
            }
            None => WorkerRow {
                worker_id: worker_id.clone(),
                registered_at: self.now,
                last_seen_at: self.now,
                last_mutation_id: mutation_id.clone(),
            },
        };
        self.store.put_worker(&worker)?;
        Ok(())
    }

    fn register(
        &mut self,
        worker_id: &WorkerId,
        mutation_id: &MutationId,
    ) -> Result<WorkResult, ServiceError> {
        self.require_queue()?;
        self.touch_worker(worker_id, mutation_id)?;
        Ok(WorkResult::Registered(cloudlease_queue::MutationReceipt {
            mutation_id: mutation_id.clone(),
        }))
    }

    fn heartbeat(
        &mut self,
        worker_id: &WorkerId,
        mutation_id: &MutationId,
    ) -> Result<WorkResult, ServiceError> {
        self.require_queue()?;
        self.touch_worker(worker_id, mutation_id)?;
        Ok(WorkResult::Heartbeat(cloudlease_queue::MutationReceipt {
            mutation_id: mutation_id.clone(),
        }))
    }

    /// Records a worker's latest telemetry and appends its bounded log lines
    ///
    /// A push doubles as liveness like a heartbeat, so the freshness model is
    /// unchanged. Telemetry keeps only the latest sample; logs are a bounded
    /// per-worker ring evicted after [`RETAINED_WORKER_LOG_ROWS`] lines.
    ///
    /// The worker must already be registered. Materializing a worker row from a
    /// push would let an observation alone create a worker that never claimed
    /// work, which surfaces as a phantom entry in every worker summary.
    fn publish_worker_observation(
        &mut self,
        request: &PublishWorkerObservationRequest,
    ) -> Result<WorkResult, ServiceError> {
        self.require_queue()?;
        request
            .validate()
            .map_err(|_| ServiceError::InvalidRequest("worker observation is invalid"))?;
        if self.store.worker(&request.worker_id)?.is_none() {
            return Err(ServiceError::WorkerNotRegistered);
        }
        self.touch_worker(&request.worker_id, &request.mutation_id)?;

        if let Some(sample) = &request.telemetry {
            let mut sample = sample.clone();
            // a worker clock ahead of the service must not stamp a future observation
            sample.observed_at_unix_seconds = sample.observed_at_unix_seconds.min(self.now);
            self.store.put_worker_telemetry(&WorkerTelemetryRow {
                worker_id: request.worker_id.clone(),
                sample,
            })?;
        }

        if !request.logs.is_empty() {
            let rows: Vec<WorkerLogRow> = request
                .logs
                .iter()
                .map(|chunk| WorkerLogRow {
                    worker_id: request.worker_id.clone(),
                    sequence: chunk.sequence,
                    stream: chunk.stream,
                    observed_at: chunk.observed_at_unix_seconds.min(self.now),
                    text: chunk.text.clone(),
                })
                .collect();
            self.store.append_worker_logs(&rows)?;
            self.store
                .prune_worker_logs(&request.worker_id, RETAINED_WORKER_LOG_ROWS)?;
        }

        Ok(WorkResult::WorkerObservationPublished(
            cloudlease_queue::MutationReceipt {
                mutation_id: request.mutation_id.clone(),
            },
        ))
    }

    /// Returns one bounded ascending page of a worker's retained log lines
    fn worker_logs(&self, request: &WorkerLogsRequest) -> Result<WorkerLogPage, ServiceError> {
        self.require_queue()?;
        request
            .validate()
            .map_err(|_| ServiceError::InvalidRequest("worker log request is invalid"))?;
        let rows =
            self.store
                .worker_logs(&request.worker_id, request.after_sequence, request.limit)?;
        let next_after_sequence = (rows.len() == usize::from(request.limit))
            .then(|| rows.last().map(|row| row.sequence))
            .flatten();
        let lines = rows
            .into_iter()
            .map(|row| WorkerLogLine {
                sequence: row.sequence,
                stream: row.stream,
                observed_at_unix_seconds: row.observed_at,
                text: row.text,
            })
            .collect();
        Ok(WorkerLogPage {
            queue_id: request.queue_id.clone(),
            worker_id: request.worker_id.clone(),
            lines,
            next_after_sequence,
        })
    }

    /// Returns a stored outcome when an idempotency identity is replayed
    ///
    /// Reusing an identity for another operation or for different content is a
    /// caller error rather than a replay.
    fn replay(
        &self,
        mutation_id: &MutationId,
        operation: MutationOperation,
        request_digest: &RequestDigest,
    ) -> Result<Option<String>, ServiceError> {
        let Some(row) = self.store.mutation(mutation_id)? else {
            return Ok(None);
        };
        if row.operation != operation || row.request_digest != *request_digest {
            return Err(ServiceError::MutationConflict);
        }
        Ok(Some(row.outcome))
    }

    fn record_mutation(
        &mut self,
        mutation_id: &MutationId,
        operation: MutationOperation,
        request_digest: RequestDigest,
        outcome: impl Into<String>,
    ) -> Result<(), ServiceError> {
        self.store.put_mutation(&MutationRow {
            mutation_id: mutation_id.clone(),
            operation,
            request_digest,
            outcome: outcome.into(),
            created_at: self.now,
        })?;
        Ok(())
    }

    fn append_event(&mut self, event: NewUnitEvent<'_>) -> Result<(), ServiceError> {
        self.store.append_unit_event(event)?;
        Ok(())
    }

    /// Advances the aggregate lifecycle once no unit can change again
    fn refresh_queue_state(&mut self, queue: &mut QueueRow) -> Result<(), ServiceError> {
        let units = self.store.unit_stats()?;
        if units
            .iter()
            .any(|unit| matches!(unit.state, WorkUnitState::Pending | WorkUnitState::Leased))
        {
            return Ok(());
        }
        let next = match queue.state {
            QueueState::Cancelling => QueueState::Cancelled,
            QueueState::DeadlineExceeded => QueueState::DeadlineExceeded,
            _ if units.iter().any(|unit| unit.state == WorkUnitState::Failed) => QueueState::Failed,
            _ if units
                .iter()
                .all(|unit| unit.state == WorkUnitState::Completed) =>
            {
                QueueState::Completed
            }
            _ if units
                .iter()
                .all(|unit| unit.state == WorkUnitState::Cancelled) =>
            {
                QueueState::Cancelled
            }
            _ => QueueState::Failed,
        };
        if next == queue.state {
            return Ok(());
        }
        queue.state = next;
        queue.updated_at = self.now;
        self.store.put_queue(queue)?;
        Ok(())
    }

    /// Ends one lease and its unit because the queue stopped accepting work
    ///
    /// A lease that already finished keeps its recorded outcome. Overwriting a
    /// completed lease here would lose the accepted result identity that a
    /// repeated completion replays from.
    fn cancel_active_lease(
        &mut self,
        lease: &mut LeaseRow,
        reason: &str,
    ) -> Result<(), ServiceError> {
        if lease.status != crate::store::LeaseStatus::Active {
            return Ok(());
        }
        let unit = self.require_unit_lease(lease)?;
        if unit.active_lease_id == Some(lease.lease_id) {
            self.store
                .cancel_unit(&lease.unit_id, lease.lease_id, self.now)?;
        }
        lease.status = crate::store::LeaseStatus::Cancelled;
        lease.failure_reason = Some(reason.to_owned());
        lease.finished_at = Some(self.now);
        self.store.put_lease(lease)?;
        self.append_event(NewUnitEvent {
            unit_id: &lease.unit_id,
            lease_id: Some(lease.lease_id),
            kind: crate::store::UnitEventKind::Cancelled,
            observed_at: self.now,
            detail: Some(reason.to_owned()),
        })
    }

    /// Computes the expiry of a lease issued or renewed now
    fn lease_expiry(&self, request: &QueuePolicy) -> Result<i64, ServiceError> {
        let expiry = self
            .now
            .checked_add(i64::from(request.lease_duration_seconds.get()))
            .ok_or(ServiceError::Corrupt("lease expiry overflowed"))?;
        Ok(expiry.min(request.deadline_unix_seconds))
    }

    fn assignment(
        &self,
        queue_id: &WorkQueueId,
        request: &QueueRequest,
        unit: &UnitRow,
        lease: &LeaseRow,
    ) -> Result<WorkAssignment, ServiceError> {
        request
            .validate()
            .map_err(|_| ServiceError::Corrupt("stored queue request payload is invalid"))?;
        let attempt = u16::try_from(lease.attempt)
            .ok()
            .and_then(NonZeroU16::new)
            .ok_or(ServiceError::Corrupt("lease attempt is out of range"))?;
        let assignment = WorkAssignment {
            queue_id: queue_id.clone(),
            unit_id: unit.unit_id.clone(),
            workload_payload: request.workload_payload.clone(),
            workload_payload_digest: request.workload_payload_digest.clone(),
            payload: serde_json::from_str(&unit.payload)
                .map_err(|_| ServiceError::Corrupt("stored unit payload is not JSON"))?,
            payload_digest: unit.payload_digest.clone(),
            progress_total: unit.progress_total,
            ordinal: unit.ordinal,
            lease_id: lease.lease_id,
            attempt,
            issued_at_unix_seconds: lease.issued_at,
            expires_at_unix_seconds: lease.expires_at,
            artifact_access: assignment_artifact_access(request, unit)?,
        };
        assignment
            .validate()
            .map_err(|_| ServiceError::Corrupt("stored assignment payload is invalid"))?;
        Ok(assignment)
    }

    /// Returns the window within which a worker observation counts as fresh
    fn freshness_window(request: &QueuePolicy) -> i64 {
        i64::from(request.lease_duration_seconds.get()) * FRESHNESS_LEASE_MULTIPLIER
    }
}

/// Binds an operation name to its exact request content
///
/// The operation name is mixed in so that two operations carrying identical
/// payload fields cannot produce the same digest.
pub fn mutation_request_digest<T: Serialize>(
    operation: MutationOperation,
    value: &T,
) -> Result<RequestDigest, ServiceError> {
    let mut hasher = Sha256::new();
    hasher.update(operation.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(serde_json::to_vec(value)?);
    Ok(RequestDigest::from_sha256(hasher.finalize().into()))
}

/// Returns the stable stored label for a unit state
#[must_use]
pub const fn unit_state_label(state: WorkUnitState) -> &'static str {
    match state {
        WorkUnitState::Pending => "pending",
        WorkUnitState::Leased => "leased",
        WorkUnitState::Completed => "completed",
        WorkUnitState::Failed => "failed",
        WorkUnitState::Cancelled => "cancelled",
    }
}

/// Parses a stored unit state label
pub fn parse_unit_state(value: &str) -> Result<WorkUnitState, StoreError> {
    match value {
        "pending" => Ok(WorkUnitState::Pending),
        "leased" => Ok(WorkUnitState::Leased),
        "completed" => Ok(WorkUnitState::Completed),
        "failed" => Ok(WorkUnitState::Failed),
        "cancelled" => Ok(WorkUnitState::Cancelled),
        _ => Err(StoreError::Corrupt("unknown work unit state")),
    }
}

/// Returns the stable stored label for a queue state
#[must_use]
pub const fn queue_state_label(state: QueueState) -> &'static str {
    match state {
        QueueState::Active => "active",
        QueueState::Cancelling => "cancelling",
        QueueState::Completed => "completed",
        QueueState::Failed => "failed",
        QueueState::Cancelled => "cancelled",
        QueueState::DeadlineExceeded => "deadline_exceeded",
    }
}

/// Parses a stored queue state label
pub fn parse_queue_state(value: &str) -> Result<QueueState, StoreError> {
    match value {
        "active" => Ok(QueueState::Active),
        "cancelling" => Ok(QueueState::Cancelling),
        "completed" => Ok(QueueState::Completed),
        "failed" => Ok(QueueState::Failed),
        "cancelled" => Ok(QueueState::Cancelled),
        "deadline_exceeded" => Ok(QueueState::DeadlineExceeded),
        _ => Err(StoreError::Corrupt("unknown work queue state")),
    }
}

/// Returns the stable stored label for queue claim admission
#[must_use]
pub const fn claim_mode_label(mode: QueueClaimMode) -> &'static str {
    match mode {
        QueueClaimMode::Open => "open",
        QueueClaimMode::Paused => "paused",
    }
}

/// Parses a stored queue claim-mode label
pub fn parse_claim_mode(value: &str) -> Result<QueueClaimMode, StoreError> {
    match value {
        "open" => Ok(QueueClaimMode::Open),
        "paused" => Ok(QueueClaimMode::Paused),
        _ => Err(StoreError::Corrupt("unknown queue claim mode")),
    }
}

/// Returns the stable stored label for a failure category
#[must_use]
pub const fn failure_category_label(category: WorkFailureCategory) -> &'static str {
    match category {
        WorkFailureCategory::WorkerUnavailable => "worker_unavailable",
        WorkFailureCategory::HandlerFailed => "handler_failed",
        WorkFailureCategory::DeadlineExceeded => "deadline_exceeded",
        WorkFailureCategory::InvalidPayload => "invalid_payload",
        WorkFailureCategory::InvalidResult => "invalid_result",
        WorkFailureCategory::ApplicationRejected => "application_rejected",
    }
}

/// Parses a stored failure category label
pub fn parse_failure_category(value: &str) -> Result<WorkFailureCategory, StoreError> {
    match value {
        "worker_unavailable" => Ok(WorkFailureCategory::WorkerUnavailable),
        "handler_failed" => Ok(WorkFailureCategory::HandlerFailed),
        "deadline_exceeded" => Ok(WorkFailureCategory::DeadlineExceeded),
        "invalid_payload" => Ok(WorkFailureCategory::InvalidPayload),
        "invalid_result" => Ok(WorkFailureCategory::InvalidResult),
        "application_rejected" => Ok(WorkFailureCategory::ApplicationRejected),
        _ => Err(StoreError::Corrupt("unknown work failure category")),
    }
}

/// A durable transition rejected a request
#[derive(Debug, Error)]
pub enum ServiceError {
    /// No credential proved authority for the request
    #[error("unauthorized")]
    Unauthorized,
    /// A proven credential lacks the required worker capability admission
    #[error("forbidden")]
    Forbidden,
    /// This object holds no initialized queue
    #[error("queue not found")]
    QueueNotFound,
    /// The queue no longer accepts the requested change
    #[error("queue is closed")]
    QueueClosed,
    /// The request envelope does not match the queue's durable protocol
    #[error("work protocol version does not match the queue")]
    ProtocolVersionMismatch {
        /// Durable queue protocol version
        expected: cloudlease_queue::WorkProtocolVersion,
        /// Request protocol version
        actual: cloudlease_queue::WorkProtocolVersion,
    },
    /// This queue identity already holds a different immutable definition
    #[error("queue identity already holds a different definition")]
    QueueConflict,
    /// The caller named a unit the queue does not contain
    #[error("unknown work unit")]
    UnknownUnit,
    /// The named worker never registered with this queue
    #[error("worker is not registered with this queue")]
    WorkerNotRegistered,
    /// The supplied lease identity does not match durable state
    #[error("lease identity does not match durable state")]
    LeaseMismatch,
    /// The lease ended before the mutation was accepted
    #[error("lease is no longer active")]
    LeaseExpired,
    /// Progress moved backwards or changed its declared total
    #[error("progress conflict")]
    ProgressConflict,
    /// An idempotency identity was reused with different content
    #[error("mutation identity was reused with different content")]
    MutationConflict,
    /// An accepted completion carries another result digest
    #[error("completion result conflict")]
    ResultConflict,
    /// The optional result body violates the queue policy
    #[error("result rejected: {0}")]
    ResultRejected(&'static str),
    /// The selected unit is not an eligible terminal failure
    #[error("work unit is not requeueable")]
    UnitNotRequeueable,
    /// The request violates a protocol bound
    #[error("invalid request: {0}")]
    InvalidRequest(&'static str),
    /// A worker capability document does not satisfy the queue contract
    #[error(transparent)]
    Capability(#[from] CapabilityError),
    /// Durable storage failed or holds an unreadable value
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The platform randomness source failed
    #[error("randomness unavailable: {0}")]
    Random(#[from] RandomError),
    /// A durable value could not be encoded
    #[error("serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
    /// Durable state violates an invariant this service maintains
    #[error("durable state is inconsistent: {0}")]
    Corrupt(&'static str),
}

impl ServiceError {
    /// Maps a failure onto its stable HTTP status, wire code, and retry advice
    #[must_use]
    pub fn response(&self) -> (u16, WorkErrorCode, bool) {
        match self {
            Self::Unauthorized => (401, WorkErrorCode::Unauthorized, false),
            Self::Forbidden => (403, WorkErrorCode::Forbidden, false),
            Self::QueueNotFound => (404, WorkErrorCode::QueueNotFound, false),
            Self::QueueClosed => (409, WorkErrorCode::QueueClosed, false),
            Self::ProtocolVersionMismatch { .. } => (400, WorkErrorCode::UnsupportedVersion, false),
            Self::UnknownUnit => (404, WorkErrorCode::UnknownUnit, false),
            Self::WorkerNotRegistered => (404, WorkErrorCode::WorkerNotRegistered, false),
            Self::InvalidRequest(_) => (400, WorkErrorCode::InvalidRequest, false),
            Self::LeaseMismatch => (409, WorkErrorCode::LeaseMismatch, false),
            Self::LeaseExpired => (409, WorkErrorCode::LeaseExpired, false),
            Self::ProgressConflict => (409, WorkErrorCode::ProgressConflict, false),
            Self::MutationConflict | Self::QueueConflict => {
                (409, WorkErrorCode::MutationConflict, false)
            }
            Self::ResultConflict => (409, WorkErrorCode::ResultConflict, false),
            Self::ResultRejected(_) => (400, WorkErrorCode::ResultRejected, false),
            Self::UnitNotRequeueable => (409, WorkErrorCode::UnitNotRequeueable, false),
            Self::Capability(error) => (409, error.error_code(), false),
            Self::Store(_) => (503, WorkErrorCode::StateUnavailable, true),
            Self::Random(_) | Self::Serialization(_) | Self::Corrupt(_) => {
                (500, WorkErrorCode::Internal, false)
            }
        }
    }

    /// Returns a message that is safe to return to the caller
    ///
    /// Internal failures describe durable storage, so they answer with the wire
    /// code alone. Every other variant carries a fixed sanitized description of
    /// what the caller got wrong.
    #[must_use]
    pub fn public_message(&self) -> String {
        match self {
            Self::Store(_) | Self::Random(_) | Self::Serialization(_) | Self::Corrupt(_) => {
                self.response().1.as_str().replace('_', " ")
            }
            caller_error => caller_error.to_string(),
        }
    }
}

/// Returns the worker identity carried by one worker action
fn action_worker_id(action: &WorkAction) -> Option<&WorkerId> {
    match action {
        WorkAction::Register(request) => Some(&request.worker_id),
        WorkAction::Claim(request) => Some(&request.worker_id),
        WorkAction::Renew(request) => Some(&request.lease.worker_id),
        WorkAction::Complete(request) => Some(&request.lease.worker_id),
        WorkAction::Fail(request) => Some(&request.lease.worker_id),
        WorkAction::Heartbeat(request) => Some(&request.worker_id),
        WorkAction::PublishWorkerObservation(request) => Some(&request.worker_id),
        WorkAction::ResolveArtifactAccess(request) => Some(&request.lease.worker_id),
        WorkAction::QueueSummary(_)
        | WorkAction::WorkerSummaries(_)
        | WorkAction::QueueControls(_)
        | WorkAction::QueueClaimControl(_)
        | WorkAction::UnitSummaries(_)
        | WorkAction::UnitResults(_)
        | WorkAction::UnitInspection(_)
        | WorkAction::WorkerLogs(_)
        | WorkAction::Cancel(_)
        | WorkAction::Requeue(_)
        | WorkAction::SetMaxActiveLeases(_)
        | WorkAction::SetQueueClaimMode(_) => None,
    }
}

/// Decodes a stored replay outcome
fn decode_outcome<T: std::str::FromStr>(
    outcome: &str,
    field: &'static str,
) -> Result<T, ServiceError> {
    outcome.parse().map_err(|_| ServiceError::Corrupt(field))
}

/// Returns the accepted digest for a replayed completion
fn decode_result_digest(outcome: &str) -> Result<WorkPayloadDigest, ServiceError> {
    decode_outcome(outcome, "stored completion outcome is not a digest")
}

fn assignment_artifact_access(
    request: &QueueRequest,
    unit: &UnitRow,
) -> Result<ArtifactAccessState, ServiceError> {
    if unit.artifact_access_specs.is_empty() {
        return Ok(ArtifactAccessState::disabled());
    }
    if !request.protocol.is_v3() {
        return Ok(ArtifactAccessState::disabled());
    }
    let Some(issuer_id) = request.protocol.artifact_access.issuer_id() else {
        return Ok(ArtifactAccessState::disabled());
    };
    ArtifactAccessState::issuer(
        issuer_id.clone(),
        ArtifactAccessSpecs::new(unit.artifact_access_specs.clone()).map_err(|_| {
            ServiceError::Corrupt("stored artifact access declarations are invalid")
        })?,
    )
    .map_err(|_| ServiceError::Corrupt("stored artifact access declarations are invalid"))
}

#[cfg(test)]
mod label_tests {
    use cloudlease_queue::{QueueClaimMode, QueueState, WorkFailureCategory, WorkUnitState};

    use super::{
        claim_mode_label, failure_category_label, parse_claim_mode, parse_failure_category,
        parse_queue_state, parse_unit_state, queue_state_label, unit_state_label,
    };

    /// These labels are the storage format, not an implementation detail
    ///
    /// Every durable row written since the first deployment carries these exact
    /// strings. Renaming one, or adding a variant without a parse arm, makes
    /// existing rows unreadable, which the store reports as corruption rather
    /// than as the incompatible change it is.
    #[test]
    fn every_stored_label_round_trips_over_all_variants() {
        for (state, label) in [
            (WorkUnitState::Pending, "pending"),
            (WorkUnitState::Leased, "leased"),
            (WorkUnitState::Completed, "completed"),
            (WorkUnitState::Failed, "failed"),
            (WorkUnitState::Cancelled, "cancelled"),
        ] {
            assert_eq!(unit_state_label(state), label);
            assert_eq!(parse_unit_state(label).unwrap(), state);
        }

        for (state, label) in [
            (QueueState::Active, "active"),
            (QueueState::Cancelling, "cancelling"),
            (QueueState::Completed, "completed"),
            (QueueState::Failed, "failed"),
            (QueueState::Cancelled, "cancelled"),
            (QueueState::DeadlineExceeded, "deadline_exceeded"),
        ] {
            assert_eq!(queue_state_label(state), label);
            assert_eq!(parse_queue_state(label).unwrap(), state);
        }

        for (mode, label) in [
            (QueueClaimMode::Open, "open"),
            (QueueClaimMode::Paused, "paused"),
        ] {
            assert_eq!(claim_mode_label(mode), label);
            assert_eq!(parse_claim_mode(label).unwrap(), mode);
        }

        for (category, label) in [
            (WorkFailureCategory::WorkerUnavailable, "worker_unavailable"),
            (WorkFailureCategory::HandlerFailed, "handler_failed"),
            (WorkFailureCategory::DeadlineExceeded, "deadline_exceeded"),
            (WorkFailureCategory::InvalidPayload, "invalid_payload"),
            (WorkFailureCategory::InvalidResult, "invalid_result"),
            (
                WorkFailureCategory::ApplicationRejected,
                "application_rejected",
            ),
        ] {
            assert_eq!(failure_category_label(category), label);
            assert_eq!(parse_failure_category(label).unwrap(), category);
        }

        assert!(parse_unit_state("archived").is_err());
        assert!(parse_queue_state("draining").is_err());
        assert!(parse_claim_mode("closed").is_err());
        assert!(parse_failure_category("worker_failed").is_err());
    }
}
