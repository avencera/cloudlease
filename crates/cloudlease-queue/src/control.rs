//! Typed control-plane requests and observations outside work protocol v2

use serde::{Deserialize, Deserializer, Serialize, de};
use thiserror::Error;

use crate::{
    ManagedPoolRequest, ManagedWorker, ProfileDigest, QueueRequest, QueueState, QueueSummary,
    RequestDigest, Sha256Digest, WorkQueueId, WorkUnitSpec, WorkerProfile, WorkerProfileId,
    WorkerSummary,
};

/// Maximum UTF-8 bytes in a queue-overview status failure shown to an operator
pub const MAX_QUEUE_OVERVIEW_STATUS_ERROR_BYTES: usize = 1_024;
/// Maximum number of queues returned by one queue-overview page
pub const MAX_QUEUE_OVERVIEW_PAGE_LIMIT: u16 = 100;

/// One retained catalog operation shown with a queue entry
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum QueueCatalogOperation {
    /// An operation that is still making progress
    Running {
        /// Number of items completed so far
        completed_items: u32,
        /// Total number of items in the operation
        total_items: u32,
        /// Last update time as Unix seconds
        updated_at_unix_seconds: i64,
    },
    /// An operation that completed successfully
    Completed {
        /// Total number of items in the operation
        total_items: u32,
        /// Last update time as Unix seconds
        updated_at_unix_seconds: i64,
    },
    /// An operation that ended with a bounded reader-visible message
    Failed {
        /// Number of items completed before failure
        completed_items: u32,
        /// Total number of items in the operation
        total_items: u32,
        /// Sanitized failure message
        message: String,
        /// Last update time as Unix seconds
        updated_at_unix_seconds: i64,
    },
}

/// The two optional post-processing operations retained for one catalog entry
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueueCatalogOperations {
    /// Result-export operation, when one has been recorded
    pub result_export: Option<QueueCatalogOperation>,
    /// Provider-cleanup operation, when one has been recorded
    pub provider_cleanup: Option<QueueCatalogOperation>,
}

/// One queue entry in the deployment-wide catalog
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueueCatalogEntry {
    /// Canonical queue identity
    pub queue_id: WorkQueueId,
    /// Optional operator-facing label
    pub label: Option<String>,
    /// Catalog registration time as Unix seconds
    pub registered_at_unix_seconds: i64,
    /// Latest catalog change time as Unix seconds
    pub updated_at_unix_seconds: i64,
    /// Retained export and provider-cleanup state
    pub operations: QueueCatalogOperations,
}

/// A bounded, sanitized queue-overview failure shown to an operator
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct QueueOverviewStatusError(String);

impl QueueOverviewStatusError {
    /// Validates one reader-visible failure message
    pub fn new(value: impl Into<String>) -> Result<Self, QueueOverviewStatusErrorError> {
        let value = value.into().trim().to_owned();
        if value.is_empty()
            || value.len() > MAX_QUEUE_OVERVIEW_STATUS_ERROR_BYTES
            || value.chars().any(char::is_control)
        {
            return Err(QueueOverviewStatusErrorError);
        }
        Ok(Self(value))
    }

    /// Returns the sanitized failure message
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for QueueOverviewStatusError {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(de::Error::custom)
    }
}

/// A queue-overview status failure message violates its reader-visible bound
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error(
    "queue overview status error must contain 1 to {MAX_QUEUE_OVERVIEW_STATUS_ERROR_BYTES} UTF-8 bytes without control characters"
)]
pub struct QueueOverviewStatusErrorError;

/// The compact queue status used by the dashboard overview page
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueueOverviewStatus {
    /// Aggregate queue progress
    pub summary: QueueSummary,
    /// Current upper bound for simultaneous active leases
    pub max_active_leases: crate::MaximumActiveLeases,
    /// Whether new claims may create leases
    pub claim_mode: crate::QueueClaimMode,
}

/// One queue entry with either an available status or a bounded status failure
///
/// The unit fields force the unused JSON member to be `null`, so callers cannot
/// construct a state with both a status and a status error.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum QueueOverview {
    /// The queue status was read successfully
    Available {
        /// Catalog entry for this queue
        entry: QueueCatalogEntry,
        /// Compact operator status
        status: QueueOverviewStatus,
        /// Always serialized as JSON null
        status_error: (),
    },
    /// The queue status could not be read
    Unavailable {
        /// Catalog entry for this queue
        entry: QueueCatalogEntry,
        /// Always serialized as JSON null
        status: (),
        /// Bounded reader-visible failure
        status_error: QueueOverviewStatusError,
    },
}

impl QueueOverview {
    /// Constructs an overview with an available queue status
    #[must_use]
    pub fn available(entry: QueueCatalogEntry, status: QueueOverviewStatus) -> Self {
        Self::Available {
            entry,
            status,
            status_error: (),
        }
    }

    /// Constructs an overview with an unavailable queue status
    #[must_use]
    pub fn unavailable(entry: QueueCatalogEntry, status_error: QueueOverviewStatusError) -> Self {
        Self::Unavailable {
            entry,
            status: (),
            status_error,
        }
    }

    /// Returns the catalog entry regardless of status availability
    #[must_use]
    pub const fn entry(&self) -> &QueueCatalogEntry {
        match self {
            Self::Available { entry, .. } | Self::Unavailable { entry, .. } => entry,
        }
    }

    /// Returns the compact status when the queue read succeeded
    #[must_use]
    pub const fn status(&self) -> Option<&QueueOverviewStatus> {
        match self {
            Self::Available { status, .. } => Some(status),
            Self::Unavailable { .. } => None,
        }
    }

    /// Returns the bounded failure when the queue read failed
    #[must_use]
    pub const fn status_error(&self) -> Option<&QueueOverviewStatusError> {
        match self {
            Self::Available { .. } => None,
            Self::Unavailable { status_error, .. } => Some(status_error),
        }
    }
}

/// One bounded page of queue catalog entries with compact live status
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueueOverviewPage {
    /// Queue overviews in catalog order
    pub queues: Vec<QueueOverview>,
    /// Cursor for the next page, or null when this is the last page
    pub next_before_queue_id: Option<WorkQueueId>,
}

/// One atomic managed queue and worker-pool initialization request
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedQueueInitializationRequest {
    /// Immutable queue policy
    pub request: QueueRequest,
    /// Complete explicit ordered unit manifest
    pub units: Vec<WorkUnitSpec>,
    /// Exact managed pool request
    pub pool: ManagedPoolRequest,
}

/// One atomic external-worker queue initialization request
///
/// This type does not implement `Debug` because it contains the plaintext queue
/// worker credential.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalQueueInitializationRequest {
    /// Immutable queue policy
    pub request: QueueRequest,
    /// Complete explicit ordered unit manifest
    pub units: Vec<WorkUnitSpec>,
    /// Queue-scoped external worker credential
    pub worker_token: String,
}

/// Result of an idempotent queue initialization
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueueInitializationResponse {
    /// Canonical queue identity
    pub queue_id: WorkQueueId,
    /// Whether this request created the queue
    pub created: bool,
    /// Current aggregate lifecycle
    pub state: QueueState,
}

/// Immutable identity of one durable queue definition
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueueIdentity {
    /// Canonical queue identity
    pub queue_id: WorkQueueId,
    /// Digest of the complete immutable queue request
    pub request_digest: RequestDigest,
}

/// The work protocol version one queue answers at
///
/// A queue keeps the version it was created with, so callers may cache this
/// per queue instead of reading the full definition.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueueProtocolVersion {
    /// Canonical queue identity
    pub queue_id: WorkQueueId,
    /// Work protocol version every `/v1/work` request for this queue must carry
    pub version: crate::WorkProtocolVersion,
}

/// Whether an operator may requeue failed units of one queue right now
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueueRequeueEligibility {
    /// Canonical queue identity
    pub queue_id: WorkQueueId,
    /// The queue-level answer a requeue would get
    pub requeue: RequeueEligibility,
}

/// The queue-level answer a requeue would get
///
/// An open queue can still refuse a unit that is not failed or pending.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum RequeueEligibility {
    /// A requeue of failed units is accepted
    Open,
    /// Every requeue answers `queue_closed`
    Closed {
        /// Why the queue no longer accepts a requeue
        reason: RequeueClosedReason,
    },
}

/// Why a queue no longer accepts a requeue
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequeueClosedReason {
    /// The queue was cancelled and never reopens
    Cancelled,
    /// The queue deadline has passed, so requeued units would only fail again
    DeadlinePassed,
    /// The queue is terminal and its managed pool has drained for good
    ManagedPoolDrained,
}

/// Exact non-secret queue request and its canonical digest for offline evidence
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueueDefinition {
    /// Immutable queue request stored by the queue owner
    pub request: QueueRequest,
    /// Canonical digest of `request`
    pub request_digest: RequestDigest,
}

/// Full queue status returned to an operator
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorStatus {
    /// Aggregate queue progress
    pub summary: QueueSummary,
    /// Latest observation for every registered worker
    pub workers: Vec<WorkerSummary>,
}

/// Full durable status of one managed worker pool
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedPoolStatus {
    /// Immutable pool request
    pub pool: ManagedPoolRequest,
    /// Exact immutable worker profile
    pub profile: WorkerProfile,
    /// Whether the pool has entered terminal drain
    pub draining: bool,
    /// Durable state of every explicit worker slot
    pub workers: Vec<ManagedWorker>,
    /// Number of earlier worker generations retired with exact absence evidence
    pub retired_worker_count: u64,
    /// Number of workers observed as interrupted by the provider
    #[serde(default)]
    pub interrupted_worker_count: u64,
    /// Ordered commitment to every retired worker identity and absence proof
    pub retired_absence_digest: Option<Sha256Digest>,
    /// Whether every slot has exact provider absence evidence
    pub exact_absence_proved: bool,
}

/// One immutable worker profile and its durable catalog metadata
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StoredWorkerProfile {
    /// Exact immutable profile
    pub profile: WorkerProfile,
    /// Digest of the profile's canonical JSON identity
    pub profile_digest: ProfileDigest,
    /// Catalog creation time as Unix seconds
    pub created_at_unix_seconds: i64,
}

/// Bounded ordered page of immutable worker profiles
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerProfilePage {
    /// Profiles in stable profile-identity order
    pub profiles: Vec<StoredWorkerProfile>,
    /// Cursor for the next page, when more profiles exist
    pub next_after_profile_id: Option<WorkerProfileId>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue_id() -> WorkQueueId {
        "01912345-6789-7abc-8def-0123456789ab".parse().unwrap()
    }

    fn entry() -> QueueCatalogEntry {
        QueueCatalogEntry {
            queue_id: queue_id(),
            label: Some("nightly".to_owned()),
            registered_at_unix_seconds: 1_700_000_000,
            updated_at_unix_seconds: 1_700_000_001,
            operations: QueueCatalogOperations::default(),
        }
    }

    fn status() -> QueueOverviewStatus {
        QueueOverviewStatus {
            summary: QueueSummary {
                queue_id: queue_id(),
                state: QueueState::Active,
                total_units: 2,
                pending_units: 2,
                leased_units: 0,
                completed_units: 0,
                failed_units: 0,
                cancelled_units: 0,
                reschedule_count: 0,
                attempt_count: 0,
                active_workers: 0,
                stale_workers: 0,
                aggregate_rate: None,
                eta_seconds: None,
            },
            max_active_leases: crate::MaximumActiveLeases::new(4).unwrap(),
            claim_mode: crate::QueueClaimMode::Open,
        }
    }

    #[test]
    fn overview_variants_serialize_exactly_one_status_value() {
        let available = serde_json::to_value(QueueOverview::available(entry(), status())).unwrap();
        assert!(available["status"].is_object());
        assert!(available["status_error"].is_null());
        assert!(serde_json::from_value::<QueueOverview>(available).is_ok());

        let error = QueueOverviewStatusError::new("queue status is unavailable").unwrap();
        let unavailable = serde_json::to_value(QueueOverview::unavailable(entry(), error)).unwrap();
        assert!(unavailable["status"].is_null());
        assert!(unavailable["status_error"].is_string());
        assert!(serde_json::from_value::<QueueOverview>(unavailable).is_ok());
    }

    #[test]
    fn overview_status_errors_are_bounded_and_reader_safe() {
        assert!(QueueOverviewStatusError::new(String::new()).is_err());
        assert!(QueueOverviewStatusError::new("line\nbreak").is_err());
        assert!(
            QueueOverviewStatusError::new("x".repeat(MAX_QUEUE_OVERVIEW_STATUS_ERROR_BYTES + 1))
                .is_err()
        );
        assert_eq!(
            QueueOverviewStatusError::new("  queue unavailable  ")
                .unwrap()
                .as_str(),
            "queue unavailable"
        );
    }

    #[test]
    fn overview_page_keeps_a_nullable_cursor_field() {
        let page = QueueOverviewPage {
            queues: Vec::new(),
            next_before_queue_id: None,
        };
        let encoded = serde_json::to_value(page).unwrap();
        assert!(encoded["next_before_queue_id"].is_null());
    }

    #[test]
    fn requeue_eligibility_is_tagged_by_state() {
        let closed = QueueRequeueEligibility {
            queue_id: queue_id(),
            requeue: RequeueEligibility::Closed {
                reason: RequeueClosedReason::ManagedPoolDrained,
            },
        };
        assert_eq!(
            serde_json::to_value(&closed).unwrap(),
            serde_json::json!({
                "queue_id": "01912345-6789-7abc-8def-0123456789ab",
                "requeue": { "state": "closed", "reason": "managed_pool_drained" }
            })
        );
        let open: QueueRequeueEligibility = serde_json::from_value(serde_json::json!({
            "queue_id": "01912345-6789-7abc-8def-0123456789ab",
            "requeue": { "state": "open" }
        }))
        .unwrap();
        assert_eq!(open.requeue, RequeueEligibility::Open);
    }

    #[test]
    fn protocol_version_is_the_bare_wire_number() {
        let legacy = QueueProtocolVersion {
            queue_id: queue_id(),
            version: crate::WorkProtocolVersion::LegacyV2,
        };
        assert_eq!(
            serde_json::to_value(&legacy).unwrap(),
            serde_json::json!({ "queue_id": "01912345-6789-7abc-8def-0123456789ab", "version": 2 })
        );
    }
}

/// Stable failure returned by a control-plane route
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControlPlaneError {
    /// Stable machine-readable error label
    pub error: String,
    /// Sanitized human-readable message
    pub message: String,
}
