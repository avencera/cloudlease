//! Durable row types and the synchronous storage boundary for queue transitions
//!
//! Every method is synchronous on purpose. A Durable Object coalesces the
//! storage writes of one uninterrupted synchronous run into a single atomic
//! transaction, so keeping the boundary free of futures makes it impossible to
//! await between the reads and writes of one transition.

pub mod sqlite;

#[cfg(test)]
pub mod test_support;

use std::num::NonZeroU64;

use cloudlease_queue::{
    ArtifactAccessSpec, BootstrapClaims, CapabilityDigest, LeaseDurationSeconds, LeaseId,
    ManagedPoolId, ManagedReusePolicy, MaximumActiveLeases, MutationId, PayloadSizeLimit,
    ProgressUnitLabel, QueueClaimMode, QueueProtocol, QueueRequest, QueueState, RequestDigest,
    RequiredCapability, ResultPolicy, RetryPolicy, WorkFailureCategory, WorkPayloadDigest,
    WorkQueueId, WorkUnitEvent, WorkUnitId, WorkUnitState, WorkerCredentialHash, WorkerId,
    WorkerLogStream, WorkerTelemetrySample,
};
use thiserror::Error;

/// Mutable controls that govern new queue work
#[derive(Debug, Clone, Copy)]
pub struct QueueControlRow {
    /// Upper bound for simultaneous active leases
    pub max_active_leases: MaximumActiveLeases,
    /// Whether new claims may create leases
    pub claim_mode: QueueClaimMode,
}

/// Immutable queue settings used without the workload payload
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct QueuePolicy {
    /// Maximum payload accepted at handshake
    pub max_payload_bytes: PayloadSizeLimit,
    /// Lifetime of a new or renewed lease
    pub lease_duration_seconds: LeaseDurationSeconds,
    /// Rules for returning a failed unit to pending
    pub retry_policy: RetryPolicy,
    /// Unit for aggregate progress estimates
    pub progress_unit: Option<ProgressUnitLabel>,
    /// Retention limit for completed results
    pub result_policy: ResultPolicy,
    /// Absolute deadline in Unix seconds
    pub deadline_unix_seconds: i64,
    /// Creation limit for queues that predate mutable controls
    pub max_active_leases: MaximumActiveLeases,
    /// Capability required for admission
    pub required_capability: Option<RequiredCapability>,
    /// Protocol and artifact-access contract
    #[serde(default = "QueueProtocol::legacy_v2")]
    pub protocol: QueueProtocol,
}

impl From<&QueueRequest> for QueuePolicy {
    fn from(request: &QueueRequest) -> Self {
        Self {
            max_payload_bytes: request.max_payload_bytes,
            lease_duration_seconds: request.lease_duration_seconds,
            retry_policy: request.retry_policy,
            progress_unit: request.progress_unit.clone(),
            result_policy: request.result_policy,
            deadline_unix_seconds: request.deadline_unix_seconds,
            max_active_leases: request.max_active_leases,
            required_capability: request.required_capability.clone(),
            protocol: request.protocol.clone(),
        }
    }
}

/// Durable queue header without the immutable workload payload
#[derive(Debug, Clone)]
pub struct QueueRow {
    /// Canonical queue identity that also names the Durable Object
    pub queue_id: WorkQueueId,
    /// Digest of the immutable creation request, used for idempotent creation
    pub request_digest: RequestDigest,
    /// Immutable queue policy
    pub policy: QueuePolicy,
    /// Current operator-controlled queue settings
    pub controls: QueueControlRow,
    /// Current aggregate lifecycle
    pub state: QueueState,
    /// Exclusive source of workers authorized for this queue
    pub worker_source: QueueWorkerSource,
    /// Creation time as Unix seconds
    pub created_at: i64,
    /// Latest change time as Unix seconds
    pub updated_at: i64,
}

/// Exclusive worker authority source for one queue
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueWorkerSource {
    /// Caller-operated workers share one queue-scoped credential verifier
    External(WorkerCredentialHash),
    /// Managed pool workers use worker-specific bootstrap admissions
    Managed {
        /// Exact pool that owns worker lifecycle
        pool_id: ManagedPoolId,
        /// Queue-enforced resource reuse policy
        reuse: ManagedReusePolicy,
    },
}

impl QueueRow {
    /// Returns the verifier for an external-worker queue
    #[must_use]
    pub fn external_credential_hash(&self) -> Option<WorkerCredentialHash> {
        match self.worker_source {
            QueueWorkerSource::External(hash) => Some(hash),
            QueueWorkerSource::Managed { .. } => None,
        }
    }
}

/// One independently claimable durable work unit
#[derive(Debug, Clone)]
pub struct UnitRow {
    /// Stable unit identity
    pub unit_id: WorkUnitId,
    /// Zero-based manifest position
    pub ordinal: u64,
    /// Exact canonical payload JSON bound by [`Self::payload_digest`]
    pub payload: String,
    /// Digest of the canonical payload bytes
    pub payload_digest: WorkPayloadDigest,
    /// Ordered artifact declarations available to this unit
    pub artifact_access_specs: Vec<ArtifactAccessSpec>,
    /// Declared progress total, when the queue defines progress semantics
    pub progress_total: Option<NonZeroU64>,
    /// Current durable lifecycle
    pub state: WorkUnitState,
    /// Number of leases issued for this unit
    pub attempt_count: u64,
    /// Lease that currently owns the unit
    pub active_lease_id: Option<LeaseId>,
    /// Accepted result identity, when completed
    pub result_digest: Option<WorkPayloadDigest>,
    /// Exact retained result JSON, when queue policy retains bodies
    pub result: Option<String>,
    /// Latest failure category
    pub failure_category: Option<WorkFailureCategory>,
    /// Latest sanitized failure reason
    pub failure_reason: Option<String>,
    /// Creation time as Unix seconds
    pub created_at: i64,
    /// Latest change time as Unix seconds
    pub updated_at: i64,
}

/// Ownership and progress fields needed to fence a renewal
#[derive(Debug, Clone)]
pub struct UnitLease {
    /// Current durable lifecycle
    pub state: WorkUnitState,
    /// Declared progress total
    pub progress_total: Option<NonZeroU64>,
    /// Lease currently holding this unit
    pub active_lease_id: Option<LeaseId>,
}

/// Totals for all units in one lifecycle state
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitStats {
    /// State shared by this group
    pub state: WorkUnitState,
    /// Number of units in the group
    pub count: u64,
    /// Total attempts across the group
    pub attempt_count: u64,
    /// Attempts beyond the first for each unit
    pub reschedule_count: u64,
}

/// Active lease data joined into one unit-summary row
#[derive(Debug, Clone)]
pub struct UnitSummaryLeaseRow {
    /// Active lease identity
    pub lease_id: LeaseId,
    /// Worker holding the lease
    pub worker_id: WorkerId,
    /// Latest completed progress units
    pub progress_completed: u64,
    /// Latest observed progress rate
    pub rate_per_second: Option<f64>,
}

/// Lean unit projection used by the paginated operator view
#[derive(Debug, Clone)]
pub struct UnitSummaryRow {
    /// Stable unit identity
    pub unit_id: WorkUnitId,
    /// Zero-based manifest position
    pub ordinal: u64,
    /// Current durable lifecycle
    pub state: WorkUnitState,
    /// Number of issued leases
    pub attempt_count: u64,
    /// Declared progress total
    pub progress_total: Option<NonZeroU64>,
    /// Accepted result identity
    pub result_digest: Option<WorkPayloadDigest>,
    /// Latest failure category
    pub failure_category: Option<WorkFailureCategory>,
    /// Latest sanitized failure reason
    pub failure_reason: Option<String>,
    /// Latest durable change time
    pub updated_at: i64,
    /// Active lease data, only for a leased unit
    pub active_lease: Option<UnitSummaryLeaseRow>,
}

/// Lean completed-result metadata used to enforce page budgets before loading bodies
#[derive(Debug, Clone)]
pub struct CompletedUnitResultHeader {
    /// Stable unit identity
    pub unit_id: WorkUnitId,
    /// Manifest position
    pub ordinal: u64,
    /// Accepted exact-byte result identity
    pub result_digest: WorkPayloadDigest,
    /// Stored result byte length, or none when policy retained only the digest
    pub result_length: Option<u64>,
}

/// Exact completed result loaded after the service selects a bounded page
#[derive(Debug, Clone)]
pub struct CompletedUnitResultRow {
    /// Stable unit identity
    pub unit_id: WorkUnitId,
    /// Manifest position
    pub ordinal: u64,
    /// Accepted exact-byte result identity
    pub result_digest: WorkPayloadDigest,
    /// Exact retained JSON, or none when policy retained only the digest
    pub result: Option<String>,
}

impl From<&UnitRow> for UnitLease {
    fn from(unit: &UnitRow) -> Self {
        Self {
            state: unit.state,
            progress_total: unit.progress_total,
            active_lease_id: unit.active_lease_id,
        }
    }
}

/// Lifecycle of one issued lease
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseStatus {
    /// The lease owns its unit and has not expired
    Active,
    /// The lease accepted a final result
    Completed,
    /// The lease reported a failure that ended its unit
    Failed,
    /// The lease reported a failure that returned its unit to pending
    RetryableFailed,
    /// The lease expired before the worker reported an outcome
    Expired,
    /// Queue cancellation ended the lease
    Cancelled,
}

impl LeaseStatus {
    /// Returns the stable stored label
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::RetryableFailed => "retryable_failed",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }

    /// Parses a stored label
    pub fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "active" => Ok(Self::Active),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "retryable_failed" => Ok(Self::RetryableFailed),
            "expired" => Ok(Self::Expired),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(StoreError::Corrupt("unknown lease status")),
        }
    }
}

/// Active or historical lease identity for one work-unit attempt
#[derive(Debug, Clone)]
pub struct LeaseRow {
    /// Unguessable lease authority
    pub lease_id: LeaseId,
    /// Leased unit
    pub unit_id: WorkUnitId,
    /// Worker that holds the lease
    pub worker_id: WorkerId,
    /// Claim mutation that issued the lease
    pub claim_mutation_id: MutationId,
    /// Issue time as Unix seconds
    pub issued_at: i64,
    /// Latest worker observation as Unix seconds
    pub last_observed_at: i64,
    /// Expiry time as Unix seconds
    pub expires_at: i64,
    /// One-based attempt number
    pub attempt: u64,
    /// Latest completed progress units
    pub progress_completed: u64,
    /// Latest observed progress rate
    pub rate_per_second: Option<f64>,
    /// Latest accepted mutation against this lease
    pub last_mutation_id: Option<MutationId>,
    /// Current lease lifecycle
    pub status: LeaseStatus,
    /// Accepted result identity, when completed
    pub result_digest: Option<WorkPayloadDigest>,
    /// Failure category, when the lease ended in failure
    pub failure_category: Option<WorkFailureCategory>,
    /// Sanitized failure reason, when the lease ended in failure
    pub failure_reason: Option<String>,
    /// End time as Unix seconds
    pub finished_at: Option<i64>,
}

/// A protocol operation that carries a replayable idempotency identity
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationOperation {
    /// Lease renewal
    Renew,
    /// Lease completion
    Complete,
    /// Lease failure
    Fail,
    /// Operator cancellation
    Cancel,
    /// Operator requeue
    Requeue,
    /// Operator active-lease limit update
    SetMaxActiveLeases,
    /// Operator claim-mode update
    SetQueueClaimMode,
    /// Lease-scoped artifact access resolution
    ResolveArtifactAccess,
}

impl MutationOperation {
    /// Returns the stable stored label
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Renew => "renew",
            Self::Complete => "complete",
            Self::Fail => "fail",
            Self::Cancel => "cancel",
            Self::Requeue => "requeue",
            Self::SetMaxActiveLeases => "set_max_active_leases",
            Self::SetQueueClaimMode => "set_queue_claim_mode",
            Self::ResolveArtifactAccess => "resolve_artifact_access",
        }
    }

    /// Parses a stored label
    pub fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "renew" => Ok(Self::Renew),
            "complete" => Ok(Self::Complete),
            "fail" => Ok(Self::Fail),
            "cancel" => Ok(Self::Cancel),
            "requeue" => Ok(Self::Requeue),
            "set_max_active_leases" => Ok(Self::SetMaxActiveLeases),
            "set_queue_claim_mode" => Ok(Self::SetQueueClaimMode),
            "resolve_artifact_access" => Ok(Self::ResolveArtifactAccess),
            _ => Err(StoreError::Corrupt("unknown mutation operation")),
        }
    }
}

/// Durable replay record for one caller-supplied mutation identity
#[derive(Debug, Clone)]
pub struct MutationRow {
    /// Caller-supplied idempotency identity
    pub mutation_id: MutationId,
    /// Operation that first used the identity
    pub operation: MutationOperation,
    /// Digest of the exact request content bound to the identity
    pub request_digest: RequestDigest,
    /// Encoded outcome replayed to a repeated delivery
    pub outcome: String,
    /// Record time as Unix seconds
    pub created_at: i64,
}

/// Latest authenticated observation for one registered worker
#[derive(Debug, Clone)]
pub struct WorkerRow {
    /// Worker identity
    pub worker_id: WorkerId,
    /// First registration time as Unix seconds
    pub registered_at: i64,
    /// Latest authenticated contact as Unix seconds
    pub last_seen_at: i64,
    /// Latest mutation identity presented by the worker
    pub last_mutation_id: MutationId,
}

/// Latest hardware and provider telemetry for one worker
#[derive(Debug, Clone)]
pub struct WorkerTelemetryRow {
    /// Worker that reported the sample
    pub worker_id: WorkerId,
    /// Latest validated telemetry sample
    pub sample: WorkerTelemetrySample,
}

/// One retained worker log line
#[derive(Debug, Clone)]
pub struct WorkerLogRow {
    /// Worker that produced the line
    pub worker_id: WorkerId,
    /// Per-worker monotonic line sequence
    pub sequence: u64,
    /// Origin stream for the line
    pub stream: WorkerLogStream,
    /// Line time as Unix seconds
    pub observed_at: i64,
    /// Sanitized bounded log text
    pub text: String,
}

/// Per-worker lease outcome counts joined into a worker summary
#[derive(Debug, Clone)]
pub struct WorkerLeaseStats {
    /// Worker the counts describe
    pub worker_id: WorkerId,
    /// Leases this worker ended in terminal failure
    pub failed: u64,
    /// Leases this worker ended in retryable failure
    pub retryable_failed: u64,
    /// Leases the service reaped from this worker after expiry
    pub expired: u64,
}

/// Durable capability admission for one worker identity
#[derive(Debug, Clone)]
pub struct WorkerAdmissionRow {
    /// Worker identity admitted by the capability handshake
    pub worker_id: WorkerId,
    /// Exact capability document identity that the service accepted
    pub capability_digest: CapabilityDigest,
    /// Queue credential verifier in force when admission was granted
    pub credential_hash: WorkerCredentialHash,
    /// Time after which another handshake is required, as Unix seconds
    pub expires_at: i64,
}

/// Reason new claims are closed for one managed worker
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedClaimsCloseReason {
    /// The pool permits only one accepted lease outcome
    SingleLeaseFinished,
    /// The worker held no lease for the fixed idle window
    IdleTimeout,
}

impl ManagedClaimsCloseReason {
    /// Returns the stable stored label
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SingleLeaseFinished => "single_lease_finished",
            Self::IdleTimeout => "idle_timeout",
        }
    }

    /// Parses one stable stored label
    pub fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "single_lease_finished" => Ok(Self::SingleLeaseFinished),
            "idle_timeout" => Ok(Self::IdleTimeout),
            _ => Err(StoreError::Corrupt(
                "managed claim close reason is not valid",
            )),
        }
    }
}

/// Runtime authority state for one expected managed worker
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedWorkerAdmissionState {
    /// The provider launch has not exchanged its one-time bootstrap token
    PendingBootstrap,
    /// The worker is authenticated and may create new leases
    ClaimsOpen {
        /// Worker-specific runtime credential verifier
        credential_hash: WorkerCredentialHash,
        /// Time at which the one-time bootstrap was consumed
        authenticated_at: i64,
    },
    /// The credential remains valid for teardown, but new claims are closed
    ClaimsClosed {
        /// Worker-specific runtime credential verifier
        credential_hash: WorkerCredentialHash,
        /// Time at which the one-time bootstrap was consumed
        authenticated_at: i64,
        /// Time at which new claims were closed
        closed_at: i64,
        /// Durable reason new claims were closed
        reason: ManagedClaimsCloseReason,
    },
}

impl ManagedWorkerAdmissionState {
    /// Returns the credential verifier after bootstrap
    #[must_use]
    pub const fn credential_hash(&self) -> Option<WorkerCredentialHash> {
        match self {
            Self::PendingBootstrap => None,
            Self::ClaimsOpen {
                credential_hash, ..
            }
            | Self::ClaimsClosed {
                credential_hash, ..
            } => Some(*credential_hash),
        }
    }

    /// Returns the authentication time after bootstrap
    #[must_use]
    pub const fn authenticated_at(&self) -> Option<i64> {
        match self {
            Self::PendingBootstrap => None,
            Self::ClaimsOpen {
                authenticated_at, ..
            }
            | Self::ClaimsClosed {
                authenticated_at, ..
            } => Some(*authenticated_at),
        }
    }

    /// Returns whether this worker may create a new lease
    #[must_use]
    pub const fn claims_are_open(&self) -> bool {
        matches!(self, Self::ClaimsOpen { .. })
    }
}

/// One expected or consumed managed worker bootstrap admission
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedWorkerAdmissionRow {
    /// Exact signed claims registered before provider launch
    pub claims: BootstrapClaims,
    /// Current runtime authority state
    pub state: ManagedWorkerAdmissionState,
}

/// Durable lease activity for one managed worker
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedWorkerLeaseActivity {
    /// At least one lease is active
    Leased,
    /// No lease is active
    Idle {
        /// Latest lease end, or `None` before the first lease
        latest_finished_at: Option<i64>,
    },
}

/// Stable append-only unit event kind
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitEventKind {
    /// The unit entered the queue
    Created,
    /// A lease was issued for the unit
    Assigned,
    /// A lease accepted a final result
    Completed,
    /// A worker failure returned the unit to pending
    FailedRetryable,
    /// A worker failure ended the unit
    FailedTerminal,
    /// Queue cancellation ended the unit
    Cancelled,
    /// The queue deadline ended the unit before any lease was issued
    DeadlineFailed,
    /// A lease expired and the unit returned to pending
    LeaseExpiredRequeued,
    /// A lease expired and the unit reached a terminal failure
    LeaseExpiredTerminal,
    /// An operator returned a terminal failure to pending
    OperatorRequeued,
}

impl UnitEventKind {
    /// Returns the stable wire label
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Assigned => "assigned",
            Self::Completed => "completed",
            Self::FailedRetryable => "failed_retryable",
            Self::FailedTerminal => "failed_terminal",
            Self::Cancelled => "cancelled",
            Self::DeadlineFailed => "deadline_failed",
            Self::LeaseExpiredRequeued => "lease_expired_requeued",
            Self::LeaseExpiredTerminal => "lease_expired_terminal",
            Self::OperatorRequeued => "operator_requeued",
        }
    }
}

/// One append-only unit event awaiting a durable queue-wide sequence
#[derive(Debug, Clone)]
pub struct NewUnitEvent<'a> {
    /// Unit the event describes
    pub unit_id: &'a WorkUnitId,
    /// Lease related to the event, when any
    pub lease_id: Option<LeaseId>,
    /// Stable event kind
    pub kind: UnitEventKind,
    /// Observation time as Unix seconds
    pub observed_at: i64,
    /// Bounded human-readable detail
    pub detail: Option<String>,
}

/// Durable state owned by one queue Durable Object
///
/// Implementations must apply every write immediately and must never suspend.
pub trait QueueStore {
    /// Returns the queue row, or `None` before initialization
    fn queue(&self) -> Result<Option<QueueRow>, StoreError>;

    /// Stores the initial queue and its immutable definition
    fn create_queue(
        &mut self,
        request: &QueueRequest,
        digest: RequestDigest,
        source: &QueueWorkerSource,
        now: i64,
    ) -> Result<(), StoreError>;

    /// Loads the full request only for an assignment or a definition read
    fn queue_request(&self, queue: &QueueRow) -> Result<QueueRequest, StoreError>;

    /// Updates lifecycle and controls without rewriting the definition
    fn put_queue(&mut self, queue: &QueueRow) -> Result<(), StoreError>;

    /// Returns one unit by identity
    fn unit(&self, unit_id: &WorkUnitId) -> Result<Option<UnitRow>, StoreError>;

    /// Returns every unit in manifest order
    fn units(&self) -> Result<Vec<UnitRow>, StoreError>;

    /// Reads ownership without payloads, results or artifact declarations
    fn unit_lease(&self, id: &WorkUnitId) -> Result<Option<UnitLease>, StoreError>;

    /// Cancels a unit only if it still names the given lease
    fn cancel_unit(&mut self, id: &WorkUnitId, lease: LeaseId, now: i64) -> Result<(), StoreError>;

    /// Returns remaining progress for pending and leased units, saturating at u64::MAX
    fn remaining_progress(&self) -> Result<u64, StoreError>;

    /// Returns one aggregate per occupied state
    fn unit_stats(&self) -> Result<Vec<UnitStats>, StoreError>;

    /// Returns at most `limit + 1` filtered unit-summary rows in manifest order
    fn unit_summary_page(
        &self,
        states: Option<&[WorkUnitState]>,
        after_ordinal: Option<u64>,
        limit: u16,
    ) -> Result<Vec<UnitSummaryRow>, StoreError>;

    /// Returns at most `limit + 1` completed-result headers in manifest order
    fn completed_unit_result_headers(
        &self,
        after_ordinal: Option<u64>,
        limit: u16,
    ) -> Result<Vec<CompletedUnitResultHeader>, StoreError>;

    /// Returns exact completed results in the selected inclusive ordinal range
    fn completed_unit_results(
        &self,
        after_ordinal: Option<u64>,
        through_ordinal: u64,
    ) -> Result<Vec<CompletedUnitResultRow>, StoreError>;

    /// Returns every unit in one state, in manifest order
    fn units_in_state(&self, state: WorkUnitState) -> Result<Vec<UnitRow>, StoreError>;

    /// Returns the next claimable unit
    ///
    /// Claim order is highest prior attempt count first, then lowest manifest
    /// ordinal, so a unit that already lost a lease is retried before untried
    /// work.
    fn next_claimable_unit(&self) -> Result<Option<UnitRow>, StoreError>;

    /// Inserts or replaces one unit
    fn put_unit(&mut self, unit: &UnitRow) -> Result<(), StoreError>;

    /// Returns one lease by identity
    fn lease(&self, lease_id: LeaseId) -> Result<Option<LeaseRow>, StoreError>;

    /// Returns the lease issued by one worker's claim mutation
    fn lease_by_claim(
        &self,
        worker_id: &WorkerId,
        mutation_id: &MutationId,
    ) -> Result<Option<LeaseRow>, StoreError>;

    /// Returns every active lease
    fn active_leases(&self) -> Result<Vec<LeaseRow>, StoreError>;

    /// Returns how many leases are active
    ///
    /// The claim path only compares this against the queue ceiling, so it never
    /// materializes the rows.
    fn active_lease_count(&self) -> Result<u64, StoreError>;

    /// Returns every active lease that expired at or before `now`
    fn expired_active_leases(&self, now: i64) -> Result<Vec<LeaseRow>, StoreError>;

    /// Returns the earliest active lease expiry
    fn earliest_active_lease_expiry(&self) -> Result<Option<i64>, StoreError>;

    /// Inserts or replaces one lease
    fn put_lease(&mut self, lease: &LeaseRow) -> Result<(), StoreError>;

    /// Returns one replay record
    fn mutation(&self, mutation_id: &MutationId) -> Result<Option<MutationRow>, StoreError>;

    /// Inserts or replaces one replay record
    fn put_mutation(&mut self, mutation: &MutationRow) -> Result<(), StoreError>;

    /// Deletes renewal replay records created before `before`
    ///
    /// Renewal is the only operation whose row count grows with the life of a
    /// queue rather than with operator action, so it is the only one worth
    /// bounding. Cancellation and requeue rows are kept forever: a duplicate
    /// delivery of either after its record was dropped would re-execute against
    /// the whole manifest instead of replaying. Completion and failure replay
    /// from the lease row, so their records are kept only for the conflict check.
    fn prune_renew_mutations(&mut self, before: i64) -> Result<(), StoreError>;

    /// Returns one registered worker
    fn worker(&self, worker_id: &WorkerId) -> Result<Option<WorkerRow>, StoreError>;

    /// Returns every registered worker in identity order
    fn workers(&self) -> Result<Vec<WorkerRow>, StoreError>;

    /// Inserts or replaces one registered worker
    fn put_worker(&mut self, worker: &WorkerRow) -> Result<(), StoreError>;

    /// Inserts or replaces one worker's latest telemetry sample
    fn put_worker_telemetry(&mut self, row: &WorkerTelemetryRow) -> Result<(), StoreError>;

    /// Returns the latest telemetry sample for every worker that reported one
    fn worker_telemetry(&self) -> Result<Vec<WorkerTelemetryRow>, StoreError>;

    /// Appends worker log lines, ignoring any whose sequence already exists
    fn append_worker_logs(&mut self, lines: &[WorkerLogRow]) -> Result<(), StoreError>;

    /// Keeps only the `keep_rows` highest sequences of one worker's log lines
    ///
    /// Retention counts rows rather than sequence distance because a restarted
    /// worker seeds its sequence far above the previous run, which would make a
    /// distance-based bound delete the whole earlier tail on the first push.
    fn prune_worker_logs(&mut self, worker_id: &WorkerId, keep_rows: u64)
    -> Result<(), StoreError>;

    /// Returns at most `limit` ascending log lines after `after_sequence`
    fn worker_logs(
        &self,
        worker_id: &WorkerId,
        after_sequence: u64,
        limit: u16,
    ) -> Result<Vec<WorkerLogRow>, StoreError>;

    /// Returns whether any worker telemetry sample or log line is retained
    fn has_worker_observability(&self) -> Result<bool, StoreError>;

    /// Deletes every retained worker telemetry sample and log line
    ///
    /// Observability is diagnostic rather than durable protocol state, so a
    /// terminal queue drops it once its post-mortem window elapses instead of
    /// carrying it for the life of the object.
    fn clear_worker_observability(&mut self) -> Result<(), StoreError>;

    /// Returns per-worker terminal, retryable, and expired lease counts
    fn worker_lease_stats(&self) -> Result<Vec<WorkerLeaseStats>, StoreError>;

    /// Returns one worker capability admission
    fn worker_admission(
        &self,
        worker_id: &WorkerId,
    ) -> Result<Option<WorkerAdmissionRow>, StoreError>;

    /// Inserts or replaces one worker capability admission
    fn put_worker_admission(&mut self, admission: &WorkerAdmissionRow) -> Result<(), StoreError>;

    /// Deletes one worker capability admission
    fn delete_worker_admission(&mut self, worker_id: &WorkerId) -> Result<(), StoreError>;

    /// Deletes admissions that expired at or before `now`
    fn prune_expired_worker_admissions(&mut self, now: i64) -> Result<(), StoreError>;

    /// Returns the earliest worker capability admission expiry
    fn earliest_worker_admission_expiry(&self) -> Result<Option<i64>, StoreError>;

    /// Returns one expected managed worker bootstrap by worker identity
    fn managed_worker_admission(
        &self,
        worker_id: &WorkerId,
    ) -> Result<Option<ManagedWorkerAdmissionRow>, StoreError>;

    /// Returns every managed worker admission
    fn managed_worker_admissions(&self) -> Result<Vec<ManagedWorkerAdmissionRow>, StoreError>;

    /// Returns a managed worker admission by runtime credential verifier
    fn managed_worker_admission_by_credential(
        &self,
        credential_hash: WorkerCredentialHash,
    ) -> Result<Option<ManagedWorkerAdmissionRow>, StoreError>;

    /// Inserts or replaces one managed worker bootstrap admission
    fn put_managed_worker_admission(
        &mut self,
        admission: &ManagedWorkerAdmissionRow,
    ) -> Result<(), StoreError>;

    /// Returns current and latest completed lease activity for one worker
    fn managed_worker_lease_activity(
        &self,
        worker_id: &WorkerId,
    ) -> Result<ManagedWorkerLeaseActivity, StoreError>;

    /// Deletes one exact managed worker bootstrap admission
    fn delete_managed_worker_admission(&mut self, worker_id: &WorkerId) -> Result<(), StoreError>;

    /// Appends one unit event and returns its queue-wide sequence
    fn append_unit_event(&mut self, event: NewUnitEvent<'_>) -> Result<u64, StoreError>;

    /// Returns one bounded ascending event page for a unit
    fn unit_events(
        &self,
        unit_id: &WorkUnitId,
        after_sequence: u64,
        limit: u16,
    ) -> Result<Vec<WorkUnitEvent>, StoreError>;
}

/// Durable storage rejected an operation or returned an unreadable value
#[derive(Debug, Error)]
pub enum StoreError {
    /// The storage backend failed
    #[error("durable storage failed: {0}")]
    Backend(String),
    /// A stored value does not match the durable schema
    #[error("durable storage holds an invalid value: {0}")]
    Corrupt(&'static str),
}

impl StoreError {
    /// Wraps a backend failure without capturing caller-supplied secrets
    pub fn backend(error: impl std::fmt::Display) -> Self {
        Self::Backend(error.to_string())
    }
}
