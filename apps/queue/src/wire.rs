//! Wire types for the routes that sit outside the versioned work protocol

use cloudlease_queue::{
    BootstrapClaims, BootstrapToken, LaunchId, ManagedPoolId, QueueOverviewStatus, QueueRequest,
    QueueState, QueueSummary, WorkQueueId, WorkUnitSpec, WorkerCredential, WorkerId,
};
use serde::{Deserialize, Serialize};

use crate::service::init::QueueInitialization;
use crate::store::QueueWorkerSource;

/// One authenticated queue initialization request
///
/// This type is deliberately not `Debug`: it carries the plaintext worker
/// credential, which must never reach a log.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueInitializationRequest {
    /// Immutable queue policy
    pub request: QueueRequest,
    /// Complete explicit ordered unit manifest
    pub units: Vec<WorkUnitSpec>,
    /// Queue-scoped worker credential; only its verifier is stored
    pub worker_token: String,
}

/// Internal registration of signed claims before provider launch
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedWorkerRegistrationRequest {
    /// Exact claims the pool controller will sign
    pub claims: BootstrapClaims,
}

/// Internal request to reconcile one managed pool with queue-owned activity
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedPoolReconcileRequest {
    /// Exact pool bound to this queue
    pub pool_id: ManagedPoolId,
    /// Whether lease-idle command workers must have claims closed
    pub close_idle_claims: bool,
}

/// Stable reason the queue closed new claims for a managed worker
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedClaimsCloseReasonWire {
    /// The pool permits only one accepted lease outcome
    SingleLeaseFinished,
    /// The worker held no lease for the fixed idle window
    IdleTimeout,
}

/// Queue-owned activity for one exact managed worker generation
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ManagedWorkerActivity {
    /// The one-time bootstrap token has not been consumed
    PendingBootstrap,
    /// At least one lease is active
    Leased,
    /// The authenticated worker has no active lease
    Idle {
        /// Start of the current idle interval
        since_unix_seconds: i64,
        /// Whether this worker generation has held a completed lease
        had_lease: bool,
    },
    /// New claims are durably closed before provider teardown
    ClaimsClosed {
        /// Stable close reason
        reason: ManagedClaimsCloseReasonWire,
        /// Time at which the claim fence was stored
        closed_at_unix_seconds: i64,
        /// Whether this worker generation has held a completed lease
        had_lease: bool,
    },
}

/// Activity result for one exact managed worker generation
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedWorkerActivityStatus {
    /// Exact worker identity
    pub worker_id: WorkerId,
    /// Exact provider launch identity
    pub launch_id: LaunchId,
    /// Queue-owned activity state
    pub activity: ManagedWorkerActivity,
}

/// Durable queue and worker facts used by one pool reconciliation
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedPoolReconcileResponse {
    /// Queue demand and claim controls from the same durable observation
    pub queue: QueueOverviewStatus,
    /// Activity for every admission owned by this pool
    pub workers: Vec<ManagedWorkerActivityStatus>,
}

/// Internal revocation after exact provider absence is proved
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedWorkerRevocationRequest {
    /// Exact worker identity
    pub worker_id: WorkerId,
    /// Exact provider launch identity
    pub launch_id: LaunchId,
}

/// Public one-time bootstrap exchange
///
/// This type is deliberately not `Debug` because it carries a signed secret.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapExchangeRequest {
    /// Queue used to route this request
    pub queue_id: WorkQueueId,
    /// Signed one-time bootstrap token
    pub bootstrap_token: String,
}

impl BootstrapExchangeRequest {
    /// Parses the redacted token value
    pub fn token(&self) -> Option<BootstrapToken> {
        BootstrapToken::parse(self.bootstrap_token.clone()).ok()
    }
}

/// Worker-specific runtime authority returned by one bootstrap exchange
///
/// This type is deliberately not `Debug` because it carries plaintext authority.
#[derive(Serialize)]
pub struct BootstrapExchangeResponse {
    /// Queue the worker may use
    pub queue_id: WorkQueueId,
    /// Exact managed worker identity
    pub worker_id: WorkerId,
    /// Worker-specific runtime bearer credential
    pub worker_token: String,
}

impl QueueInitializationRequest {
    /// Converts the request into durable initialization input
    ///
    /// The plaintext credential is consumed here and never stored.
    pub fn into_initialization(self) -> Option<QueueInitialization> {
        Some(QueueInitialization {
            worker_source: QueueWorkerSource::External(
                WorkerCredential::parse(self.worker_token).ok()?.hash(),
            ),
            request: self.request,
            units: self.units,
        })
    }
}

/// Reduced queue status returned to a worker
///
/// Rates, estimates, and worker identities stay behind operator authority.
#[derive(Debug, Serialize)]
pub struct WorkerStatus {
    /// Queue identity
    pub queue_id: WorkQueueId,
    /// Current aggregate lifecycle
    pub state: QueueState,
    /// Total submitted units
    pub total_units: u64,
    /// Units eligible for claim
    pub pending_units: u64,
    /// Units with active leases
    pub leased_units: u64,
    /// Successfully completed units
    pub completed_units: u64,
    /// Terminally failed units
    pub failed_units: u64,
    /// Cancelled units
    pub cancelled_units: u64,
}

impl From<QueueSummary> for WorkerStatus {
    fn from(summary: QueueSummary) -> Self {
        Self {
            queue_id: summary.queue_id,
            state: summary.state,
            total_units: summary.total_units,
            pending_units: summary.pending_units,
            leased_units: summary.leased_units,
            completed_units: summary.completed_units,
            failed_units: summary.failed_units,
            cancelled_units: summary.cancelled_units,
        }
    }
}

/// Readiness of the deployment's own configuration
#[derive(Debug, Serialize)]
pub struct Readiness {
    /// Whether the gateway can authenticate requests
    pub ready: bool,
}

/// A failure on a route outside the versioned work protocol
#[derive(Debug, Deserialize, Serialize)]
pub struct RouteError {
    /// Stable machine-readable label
    pub error: String,
    /// Sanitized human-readable message
    pub message: String,
}

impl RouteError {
    /// Builds a sanitized route failure
    #[must_use]
    pub fn new(error: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            message: message.into(),
        }
    }
}
