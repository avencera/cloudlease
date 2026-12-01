//! Deterministic request fixtures for one smoke queue
//!
//! The manifest is fixed at three units because the phases divide them by role:
//! unit-0 proves exact-byte result retention, unit-1 proves lease expiry and
//! reclaim, and unit-2 stays pending so the post-restart phase can still claim
//! work from durable state.

use cloudlease_queue::{
    CancellationSupport, ExternalQueueInitializationRequest, LeaseDurationSeconds,
    MaximumActiveLeases, PayloadCapacity, PayloadSchemaId, PayloadSizeLimit, ProtocolVersions,
    QueueProtocol, QueueRequest, ResultCapacity, ResultPolicy, ResultSizeLimit, ResumeSupport,
    RetryPolicy, SchemaVersion, SchemaVersions, WorkQueueId, WorkUnitId, WorkUnitSpec,
    WorkloadCapabilities, WorkloadFamily, WorkloadRevision,
};
use serde_json::json;
use uuid::Uuid;

use crate::SmokeError;

/// Lease lifetime short enough that one smoke run can watch a lease expire
pub const LEASE_SECONDS: u32 = 5;
/// Units in the smoke manifest
pub const UNIT_COUNT: usize = 3;

/// Generates one fresh canonical UUIDv7 queue identity
pub fn queue_id() -> Result<WorkQueueId, SmokeError> {
    WorkQueueId::from_uuid(Uuid::now_v7()).map_err(|error| SmokeError::Fixture(error.to_string()))
}

/// Generates a 64-character queue-scoped worker credential
///
/// Two UUIDv7 values supply the bytes so the smoke binary needs no separate
/// randomness dependency; this token authenticates one throwaway local queue.
#[must_use]
pub fn worker_token() -> String {
    format!(
        "{first}{second}",
        first = Uuid::now_v7().simple(),
        second = Uuid::now_v7().simple()
    )
}

/// Builds the fixed three-unit manifest
pub fn units() -> Result<Vec<WorkUnitSpec>, SmokeError> {
    (0..UNIT_COUNT)
        .map(|ordinal| {
            let unit_id = WorkUnitId::new(format!("unit-{ordinal}"))
                .map_err(|error| SmokeError::Fixture(error.to_string()))?;
            WorkUnitSpec::new(unit_id, ordinal as u64, json!({ "n": ordinal }), None)
                .map_err(SmokeError::Encode)
        })
        .collect()
}

/// Builds one immutable queue request over the given manifest
pub fn queue_request(
    queue_id: WorkQueueId,
    units: &[WorkUnitSpec],
    deadline_unix_seconds: i64,
) -> Result<QueueRequest, SmokeError> {
    let invalid =
        |error: cloudlease_queue::WorkQueueValidationError| SmokeError::Fixture(error.to_string());
    let workload_payload = json!({"campaign": "cloudlease-smoke"});
    Ok(QueueRequest {
        queue_id,
        protocol: QueueProtocol::v3_disabled(),
        workload_revision: WorkloadRevision::digest(b"cloudlease-smoke"),
        manifest_digest: QueueRequest::manifest_digest(units).map_err(SmokeError::Encode)?,
        payload_schema: PayloadSchemaId::new("cloudlease.smoke.v1").map_err(invalid)?,
        workload_payload_digest: WorkUnitSpec::digest_payload(&workload_payload)
            .map_err(SmokeError::Encode)?,
        workload_payload,
        max_payload_bytes: PayloadSizeLimit::default(),
        lease_duration_seconds: LeaseDurationSeconds::new(LEASE_SECONDS).map_err(invalid)?,
        retry_policy: RetryPolicy::new(3, true, false).map_err(invalid)?,
        progress_unit: None,
        // the completion flow proves that the exact result bytes survive storage
        result_policy: ResultPolicy::RetainJson {
            max_bytes: ResultSizeLimit::default(),
        },
        deadline_unix_seconds,
        max_active_leases: MaximumActiveLeases::new(8).map_err(invalid)?,
        required_capability: None,
    })
}

/// Builds one complete external-worker queue initialization
pub fn initialization(
    request: QueueRequest,
    units: Vec<WorkUnitSpec>,
    worker_token: String,
) -> ExternalQueueInitializationRequest {
    ExternalQueueInitializationRequest {
        request,
        units,
        worker_token,
    }
}

/// Builds the capability document the smoke worker publishes
pub fn capabilities() -> Result<WorkloadCapabilities, SmokeError> {
    let invalid = |error: cloudlease_queue::CapabilityError| SmokeError::Fixture(error.to_string());
    let schemas =
        SchemaVersions::new(vec![SchemaVersion::new(1).map_err(invalid)?]).map_err(invalid)?;
    Ok(WorkloadCapabilities {
        protocol_versions: ProtocolVersions::new(vec![3]).map_err(invalid)?,
        workload_family: WorkloadFamily::new("cloudlease-smoke").map_err(invalid)?,
        request_schemas: schemas.clone(),
        result_schemas: schemas.clone(),
        proof_schemas: schemas,
        max_payload_bytes: PayloadCapacity::try_from(PayloadSizeLimit::default().get())
            .map_err(invalid)?,
        max_result_bytes: ResultCapacity::try_from(ResultSizeLimit::default().get())
            .map_err(invalid)?,
        progress: None,
        cancellation: CancellationSupport::Cooperative,
        resume: ResumeSupport::UnitBoundary,
    })
}
