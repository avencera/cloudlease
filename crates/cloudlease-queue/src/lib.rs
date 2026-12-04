//! The cloudlease leased-work queue: its typed domain and its versioned wire contract
//!
//! The [`domain`] module holds the validated queue, unit, lease, and progress
//! values that a queue service stores. The [`protocol`] module holds the
//! separately versioned wire types exchanged with workers and operators, and
//! the [`credential`] module holds the queue-scoped bearer credential
//! primitives. Work protocols v2 and v3 are byte-for-byte the CloudDeck
//! protocols, so existing workers keep running unchanged.
//!
//! The [`managed`] module holds worker profiles and managed pools, the
//! [`provider`] module the four-operation contract of an external adapter such
//! as Modal's, and the [`vast`] module renders a Vast.ai profile into the
//! untrusted instance spec `cloudlease-provider` rents. Managed workers run a
//! command only; the private-network service workers CloudDeck once had are gone.
//!
//! This crate owns types, validation, digests, and the protocol only. Queue
//! persistence and transition execution belong to the service that uses it.
//! Nothing here reads a clock or the environment, so a caller supplies every
//! timestamp as Unix seconds and the crate builds unchanged for
//! `wasm32-unknown-unknown`

#![deny(missing_docs)]
#![forbid(unsafe_code)]

pub mod artifact;
pub mod capability;
pub mod control;
pub mod credential;
pub mod digest;
pub mod domain;
pub mod managed;
pub mod protocol;
pub mod provider;
pub mod random;
pub mod vast;

mod hex;
mod retired;

pub use artifact::{
    ArtifactAccessMode, ArtifactAccessOperation, ArtifactAccessSpec, ArtifactAccessSpecs,
    ArtifactAccessState, ArtifactAccessUrl, ArtifactCompression, ArtifactError, ArtifactIssuerId,
    ArtifactLocation, ArtifactRef, MAX_ARTIFACT_ACCESS_SPECS, MAX_ARTIFACT_ACCESS_URL_BYTES,
    MAX_ARTIFACT_BYTES, MAX_ARTIFACT_ISSUER_ID_BYTES, MAX_ARTIFACT_LOCATION_BYTES,
    MAX_MEDIA_TYPE_BYTES, MediaType,
};
pub use capability::{
    AcceptedCapability, CancellationSupport, CapabilityDigest, CapabilityError,
    MAX_CAPABILITY_LABEL_BYTES, MAX_DECLARED_VERSIONS, PayloadCapacity, ProgressCapability,
    ProgressKind, ProgressUnitName, ProtocolVersions, RequiredCapability, ResultCapacity,
    ResumeSupport, SchemaVersion, SchemaVersions, WorkHandshakeRequest, WorkHandshakeResponse,
    WorkHandshakeResult, WorkloadCapabilities, WorkloadFamily, WorkloadIdentity,
};
pub use control::{
    ControlPlaneError, ExternalQueueInitializationRequest, MAX_QUEUE_OVERVIEW_PAGE_LIMIT,
    MAX_QUEUE_OVERVIEW_STATUS_ERROR_BYTES, ManagedPoolStatus, ManagedQueueInitializationRequest,
    OperatorStatus, QueueCatalogEntry, QueueCatalogOperation, QueueCatalogOperations,
    QueueDefinition, QueueIdentity, QueueInitializationResponse, QueueOverview, QueueOverviewPage,
    QueueOverviewStatus, QueueOverviewStatusError, QueueOverviewStatusErrorError,
    QueueProtocolVersion, QueueRequeueEligibility, RequeueClosedReason, RequeueEligibility,
    StoredWorkerProfile, WorkerProfilePage,
};
pub use credential::{CredentialError, WorkerCredential, WorkerCredentialHash};
pub use digest::{Sha256Digest, Sha256DigestError};
pub use domain::{
    DEFAULT_PAYLOAD_BYTES, DEFAULT_RESULT_BYTES, LeaseDurationSeconds, LeaseId, MAX_PAYLOAD_BYTES,
    MAX_RESULT_BYTES, MaximumActiveLeases, MutationId, PayloadSchemaId, PayloadSizeLimit,
    ProgressUnitLabel, QueueProtocol, QueueRequest, QueueState, QueueSummary, RequestDigest,
    ResultPolicy, ResultSizeLimit, RetryPolicy, WorkAssignment, WorkFailureCategory,
    WorkPayloadDigest, WorkProgress, WorkQueueId, WorkQueueValidationError, WorkRate, WorkUnitId,
    WorkUnitSpec, WorkUnitSpecBuilder, WorkUnitState, WorkerId, WorkerLogStream, WorkerState,
    WorkerSummary, WorkerTelemetrySample, WorkloadRevision, capability_digest,
};
pub use managed::{
    AbsenceProof, BootstrapClaims, BootstrapId, BootstrapSigningKey, BootstrapToken,
    BootstrapTokenError, CapacityError, ContainerImage, CpuMillis, CudaVersion, LaunchId,
    ManagedPoolId, ManagedPoolRequest, ManagedProvider, ManagedReusePolicy, ManagedRuntime,
    ManagedWorker, ManagedWorkerFailure, ManagedWorkerLifecycle, MemoryMib, ModalWorkerProfile,
    NetworkPolicy, PoolCapacity, ProfileDigest, ProviderResourceId, RegionName, SecretBindingName,
    VastAiProviderProfile, WorkerProfile, WorkerProfileId, WorkerProfileValidationError,
    WorkerTimeoutSeconds,
};
pub use protocol::{
    ActiveLeaseIdentity, ArtifactAccessGrant, ArtifactAccessResolution, ArtifactAccessRetryReason,
    ArtifactAccessRetryable, ArtifactAccessTerminal, ArtifactAccessTerminalReason,
    CURRENT_WORK_PROTOCOL_VERSION, CancelQueueRequest, ClaimOutcome, ClaimWorkRequest,
    CompleteLeaseRequest, CompletedUnitResult, CompletionOutcome, FailLeaseRequest, FailureOutcome,
    HeartbeatRequest, MAX_FAILURE_REASON_BYTES, MAX_LOG_CHUNKS_PER_PUSH, MAX_LOG_LINE_BYTES,
    MAX_REQUEUE_UNITS, MAX_UNIT_INSPECTION_EVENTS, MAX_UNIT_RESULT_PAGE_BYTES, MAX_UNIT_RESULTS,
    MAX_UNIT_SUMMARIES, MAX_WORKER_LOG_LINES, MaxActiveLeasesSetOutcome, MutationReceipt,
    PublishWorkerObservationRequest, QueueClaimControl, QueueClaimControlRequest, QueueClaimMode,
    QueueClaimModeSetOutcome, QueueControls, QueueControlsRequest, QueueSummaryRequest,
    RegisterWorkerRequest, RenewLeaseRequest, RenewalOutcome, RequeueOutcome,
    RequeueWorkUnitsRequest, ResolveArtifactAccessRequest, SetMaxActiveLeasesRequest,
    SetQueueClaimModeRequest, UnitInspectionRequest, UnitResultPage, UnitResultsRequest,
    UnitSummariesRequest, UnitSummaryPage, WORK_PROTOCOL_VERSION, WorkAction, WorkErrorCode,
    WorkFailureReason, WorkProtocolError, WorkProtocolRequest, WorkProtocolResponse,
    WorkProtocolValueError, WorkProtocolVersion, WorkResult, WorkResultBody, WorkUnitEvent,
    WorkUnitFailure, WorkUnitInspection, WorkUnitSummary, WorkUnitSummaryStatus, WorkerLogChunk,
    WorkerLogLine, WorkerLogPage, WorkerLogsRequest, WorkerSummariesRequest,
};
pub use provider::{
    EnsureWorkerRequest, EnsureWorkerResponse, InspectWorkerRequest, InspectWorkerResponse,
    ProveAbsenceRequest, ProveAbsenceResponse, ProviderWorkerState, ProviderWorkerTarget,
    TerminateWorkerRequest, TerminateWorkerResponse, WorkerInterruption,
};
pub use random::RandomError;
pub use vast::{VastLaunch, VastLaunchError};
