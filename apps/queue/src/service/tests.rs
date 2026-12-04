//! Shared harness for the host tests of transitions, claims, replay, and alarms

use std::num::NonZeroU64;

use cloudlease_queue::protocol::SetQueueClaimModeRequest;
use cloudlease_queue::{
    ActiveLeaseIdentity, BootstrapClaims, BootstrapId, CancelQueueRequest, CancellationSupport,
    ClaimWorkRequest, CompleteLeaseRequest, FailLeaseRequest, HeartbeatRequest, LaunchId,
    LeaseDurationSeconds, MAX_LOG_CHUNKS_PER_PUSH, MAX_WORKER_LOG_LINES, ManagedPoolId,
    MaximumActiveLeases, MutationId, PayloadCapacity, PayloadSchemaId, PayloadSizeLimit,
    ProfileDigest, ProgressUnitLabel, ProtocolVersions, PublishWorkerObservationRequest,
    QueueClaimMode, QueueProtocol, QueueRequest, QueueState, RegisterWorkerRequest,
    RenewLeaseRequest, RequeueWorkUnitsRequest, RequiredCapability, ResultCapacity, ResultPolicy,
    ResultSizeLimit, ResumeSupport, RetryPolicy, SchemaVersion, SchemaVersions,
    SetMaxActiveLeasesRequest, Sha256Digest, UnitInspectionRequest, UnitResultsRequest,
    UnitSummariesRequest, WorkAction, WorkAssignment, WorkErrorCode, WorkFailureCategory,
    WorkFailureReason, WorkHandshakeRequest, WorkPayloadDigest, WorkProgress, WorkProtocolVersion,
    WorkQueueId, WorkRate, WorkResult, WorkResultBody, WorkUnitId, WorkUnitSpec, WorkUnitState,
    WorkUnitSummaryStatus, WorkerCredential, WorkerId, WorkerLogChunk, WorkerLogStream,
    WorkerLogsRequest, WorkerState, WorkerTelemetrySample, WorkloadCapabilities, WorkloadFamily,
    WorkloadRevision, capability_digest,
};
use serde_json::json;

use super::{
    MAX_SAFE_COUNT, MUTATION_RETENTION_SECONDS, QueueService, RETAINED_OBSERVABILITY_SECONDS,
    RETAINED_WORKER_LOG_ROWS, ServiceError,
    init::{QueueInitialization, QueueReservation},
};
use crate::store::{
    LeaseStatus, QueueControlRow, QueueStore, QueueWorkerSource, UnitRow, WorkerLogRow,
    test_support::MemoryQueueStore,
};
use crate::{
    authority::{QueueAuthority, requires_operator},
    store::QueueRow,
};

mod artifact;
mod capability;
mod claim;
mod init;
mod lease;
mod observation;
mod operator;
mod reap;

const NOW: i64 = 1_700_000_000;
const QUEUE_ID: &str = "01912345-6789-7abc-8def-0123456789ab";
const LEASE_SECONDS: u32 = 60;

fn queue_id() -> WorkQueueId {
    QUEUE_ID.parse().unwrap()
}

/// Builds a distinct canonical UUIDv7 mutation identity for one test step
fn mutation(seed: u8) -> MutationId {
    format!("01912345-6789-7abc-8def-0123456789{seed:02x}")
        .parse()
        .unwrap()
}

fn worker(name: &str) -> WorkerId {
    WorkerId::new(name).unwrap()
}

fn unit_id(ordinal: usize) -> WorkUnitId {
    WorkUnitId::new(format!("unit-{ordinal}")).unwrap()
}

fn units(count: usize) -> Vec<WorkUnitSpec> {
    (0..count)
        .map(|ordinal| {
            WorkUnitSpec::new(
                unit_id(ordinal),
                ordinal as u64,
                json!({ "n": ordinal }),
                NonZeroU64::new(100),
            )
            .unwrap()
        })
        .collect()
}

/// Builds a manifest whose units declare no progress semantics
fn units_without_progress(count: usize) -> Vec<WorkUnitSpec> {
    (0..count)
        .map(|ordinal| {
            WorkUnitSpec::new(
                unit_id(ordinal),
                ordinal as u64,
                json!({ "n": ordinal }),
                None,
            )
            .unwrap()
        })
        .collect()
}

fn capabilities() -> WorkloadCapabilities {
    WorkloadCapabilities {
        protocol_versions: ProtocolVersions::new(vec![3]).unwrap(),
        workload_family: WorkloadFamily::new("test").unwrap(),
        request_schemas: SchemaVersions::new(vec![SchemaVersion::new(1).unwrap()]).unwrap(),
        result_schemas: SchemaVersions::new(vec![SchemaVersion::new(1).unwrap()]).unwrap(),
        proof_schemas: SchemaVersions::new(vec![SchemaVersion::new(1).unwrap()]).unwrap(),
        max_payload_bytes: PayloadSizeLimit::default().get().try_into().unwrap(),
        max_result_bytes: ResultSizeLimit::default().get().try_into().unwrap(),
        progress: None,
        cancellation: CancellationSupport::Cooperative,
        resume: ResumeSupport::UnitBoundary,
    }
}

fn required_capability() -> RequiredCapability {
    let capabilities = capabilities();
    RequiredCapability {
        capability_digest: capability_digest(&capabilities),
        identity: capabilities.negotiate(3).unwrap(),
    }
}

fn queue_request(units: &[WorkUnitSpec]) -> QueueRequest {
    let workload_payload = json!({"campaign": "test"});
    QueueRequest {
        queue_id: queue_id(),
        workload_revision: WorkloadRevision::digest(b"workload"),
        manifest_digest: QueueRequest::manifest_digest(units).unwrap(),
        payload_schema: PayloadSchemaId::new("test.v1").unwrap(),
        workload_payload_digest: WorkUnitSpec::digest_payload(&workload_payload).unwrap(),
        workload_payload,
        max_payload_bytes: PayloadSizeLimit::default(),
        lease_duration_seconds: LeaseDurationSeconds::new(LEASE_SECONDS).unwrap(),
        retry_policy: RetryPolicy::new(3, true, true).unwrap(),
        progress_unit: Some(ProgressUnitLabel::new("items").unwrap()),
        result_policy: ResultPolicy::DigestOnly,
        deadline_unix_seconds: NOW + 3_600,
        max_active_leases: MaximumActiveLeases::new(8).unwrap(),
        required_capability: None,
        protocol: QueueProtocol::v3_disabled(),
    }
}

fn legacy_request(units: &[WorkUnitSpec]) -> QueueRequest {
    let mut request = queue_request(units);
    request.protocol = QueueProtocol::legacy_v2();
    request.manifest_digest = QueueRequest::manifest_digest(units).unwrap();
    request
}

/// Seeds the rows a pre-v3 queue has after migration fallback decoding
fn seed_legacy_queue(
    store: &mut MemoryQueueStore,
    request: &QueueRequest,
    units: &[WorkUnitSpec],
    worker_source: &QueueWorkerSource,
) {
    store
        .put_queue(&QueueRow {
            queue_id: request.queue_id.clone(),
            request_digest: request.request_digest().unwrap(),
            request: request.clone(),
            protocol: QueueProtocol::legacy_v2(),
            controls: QueueControlRow {
                max_active_leases: request.max_active_leases,
                claim_mode: QueueClaimMode::Open,
            },
            state: QueueState::Active,
            worker_source: worker_source.clone(),
            created_at: NOW,
            updated_at: NOW,
        })
        .unwrap();
    for unit in units {
        store
            .put_unit(&UnitRow {
                unit_id: unit.unit_id.clone(),
                ordinal: unit.ordinal,
                payload: serde_json::to_string(&unit.payload).unwrap(),
                payload_digest: unit.payload_digest.clone(),
                artifact_access_specs: Vec::new(),
                progress_total: unit.progress_total,
                state: WorkUnitState::Pending,
                attempt_count: 0,
                active_lease_id: None,
                result_digest: None,
                result: None,
                failure_category: None,
                failure_reason: None,
                created_at: NOW,
                updated_at: NOW,
            })
            .unwrap();
    }
}

fn legacy_harness(unit_count: usize) -> Harness {
    let units = units_without_progress(unit_count);
    let request = legacy_request(&units);
    let worker_source = QueueWorkerSource::External(WorkerCredential::generate().unwrap().hash());
    let mut store = MemoryQueueStore::new();
    seed_legacy_queue(&mut store, &request, &units, &worker_source);
    Harness { store, now: NOW }
}

/// Initializes a fresh store from one manifest and an adjusted request
fn initialize(
    units: Vec<WorkUnitSpec>,
    adjust: impl FnOnce(&mut QueueRequest),
) -> Result<QueueReservation, ServiceError> {
    let mut request = queue_request(&units);
    adjust(&mut request);
    request.manifest_digest = QueueRequest::manifest_digest(&units).unwrap();

    let mut store = MemoryQueueStore::new();
    QueueService::new(&mut store, NOW).initialize(&QueueInitialization {
        request,
        units,
        worker_source: QueueWorkerSource::External(WorkerCredential::generate().unwrap().hash()),
    })
}

/// One initialized queue, its store, and the observation time under test
struct Harness {
    store: MemoryQueueStore,
    now: i64,
}

impl Harness {
    fn new(unit_count: usize) -> Self {
        Self::with_request(units(unit_count), |_| {})
    }

    fn with_request(units: Vec<WorkUnitSpec>, adjust: impl FnOnce(&mut QueueRequest)) -> Self {
        let mut request = queue_request(&units);
        adjust(&mut request);
        request.manifest_digest = QueueRequest::manifest_digest(&units).unwrap();

        let credential = WorkerCredential::generate().unwrap();
        let mut store = MemoryQueueStore::new();
        let reservation = QueueService::new(&mut store, NOW)
            .initialize(&QueueInitialization {
                request,
                units,
                worker_source: QueueWorkerSource::External(credential.hash()),
            })
            .unwrap();
        assert_eq!(reservation, QueueReservation::Created);

        Self { store, now: NOW }
    }

    fn at(&mut self, now: i64) -> &mut Self {
        self.now = now;
        self
    }

    fn service(&mut self) -> QueueService<'_, MemoryQueueStore> {
        QueueService::new(&mut self.store, self.now)
    }

    fn execute(&mut self, action: WorkAction) -> Result<WorkResult, ServiceError> {
        let authority = if requires_operator(&action) {
            QueueAuthority::Operator
        } else {
            QueueAuthority::Worker(self.queue().external_credential_hash().unwrap())
        };
        self.service().execute(action, authority)
    }

    fn queue(&self) -> QueueRow {
        self.store.queue().unwrap().unwrap()
    }

    fn register(&mut self, name: &str, seed: u8) {
        self.execute(WorkAction::Register(RegisterWorkerRequest {
            queue_id: queue_id(),
            worker_id: worker(name),
            mutation_id: mutation(seed),
        }))
        .unwrap();
    }

    fn claim(&mut self, name: &str, seed: u8) -> Option<WorkAssignment> {
        let result = self
            .execute(WorkAction::Claim(ClaimWorkRequest {
                queue_id: queue_id(),
                worker_id: worker(name),
                mutation_id: mutation(seed),
            }))
            .unwrap();
        assignment(result)
    }

    fn queue_state(&mut self) -> QueueState {
        self.service().queue_state().unwrap()
    }

    fn requeue_eligibility(&mut self) -> cloudlease_queue::RequeueEligibility {
        let eligibility = self.service().queue_requeue_eligibility().unwrap();
        assert_eq!(eligibility.queue_id, queue_id());
        eligibility.requeue
    }

    fn unit_state(&self, ordinal: usize) -> WorkUnitState {
        self.store.unit(&unit_id(ordinal)).unwrap().unwrap().state
    }
}

fn assignment(result: WorkResult) -> Option<WorkAssignment> {
    match result {
        WorkResult::Claimed(outcome) => outcome.assignment,
        other => panic!("expected a claim result, got {other:?}"),
    }
}

fn lease_identity(assignment: &WorkAssignment, name: &str) -> ActiveLeaseIdentity {
    ActiveLeaseIdentity {
        queue_id: queue_id(),
        unit_id: assignment.unit_id.clone(),
        worker_id: worker(name),
        lease_id: assignment.lease_id,
    }
}

fn complete(assignment: &WorkAssignment, name: &str, seed: u8, digest: &str) -> WorkAction {
    WorkAction::Complete(CompleteLeaseRequest {
        lease: lease_identity(assignment, name),
        mutation_id: mutation(seed),
        result_digest: WorkPayloadDigest::digest(digest),
        result: None,
    })
}

fn fail(
    assignment: &WorkAssignment,
    name: &str,
    seed: u8,
    category: WorkFailureCategory,
) -> WorkAction {
    WorkAction::Fail(FailLeaseRequest {
        lease: lease_identity(assignment, name),
        mutation_id: mutation(seed),
        category,
        reason: WorkFailureReason::new("handler exited").unwrap(),
    })
}

fn set_max_active_leases(seed: u8, value: u32) -> WorkAction {
    WorkAction::SetMaxActiveLeases(SetMaxActiveLeasesRequest {
        queue_id: queue_id(),
        mutation_id: mutation(seed),
        max_active_leases: MaximumActiveLeases::new(value).unwrap(),
    })
}

fn set_queue_claim_mode(seed: u8, claim_mode: QueueClaimMode) -> WorkAction {
    WorkAction::SetQueueClaimMode(SetQueueClaimModeRequest {
        queue_id: queue_id(),
        mutation_id: mutation(seed),
        claim_mode,
    })
}
