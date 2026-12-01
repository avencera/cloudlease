//! Separately versioned wire types for durable leased-work services

use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::{Value, value::RawValue};
use thiserror::Error;

use crate::domain::{
    LeaseId, MAX_RESULT_BYTES, MaximumActiveLeases, MutationId, QueueSummary, ResultPolicy,
    WorkAssignment, WorkFailureCategory, WorkPayloadDigest, WorkProgress, WorkQueueId, WorkUnitId,
    WorkUnitState, WorkerId, WorkerLogStream, WorkerSummary, WorkerTelemetrySample,
};
use crate::{ArtifactAccessSpec, ArtifactAccessUrl};

/// The supported durable leased-work protocol major versions
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum WorkProtocolVersion {
    /// The legacy protocol used by queues created before protocol v3
    LegacyV2,
    /// The protocol with lease-scoped artifact access
    #[default]
    V3,
}

impl WorkProtocolVersion {
    /// The legacy protocol version number
    pub const LEGACY_V2: u16 = 2;
    /// The current protocol version number
    pub const CURRENT: u16 = 3;

    /// Returns the numeric wire version
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        match self {
            Self::LegacyV2 => Self::LEGACY_V2,
            Self::V3 => Self::CURRENT,
        }
    }

    /// Returns whether this is the legacy v2 protocol
    #[must_use]
    pub const fn is_legacy_v2(self) -> bool {
        matches!(self, Self::LegacyV2)
    }
}

impl fmt::Display for WorkProtocolVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_u16().fmt(formatter)
    }
}

impl FromStr for WorkProtocolVersion {
    type Err = WorkProtocolValueError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let version = value
            .parse::<u16>()
            .map_err(|_| WorkProtocolValueError::UnsupportedVersion { actual: 0 })?;
        Self::try_from(version)
    }
}

impl From<WorkProtocolVersion> for u16 {
    fn from(value: WorkProtocolVersion) -> Self {
        value.as_u16()
    }
}

impl From<WorkProtocolVersion> for u64 {
    fn from(value: WorkProtocolVersion) -> Self {
        u64::from(value.as_u16())
    }
}

impl PartialEq<u16> for WorkProtocolVersion {
    fn eq(&self, other: &u16) -> bool {
        self.as_u16() == *other
    }
}

impl PartialEq<WorkProtocolVersion> for u16 {
    fn eq(&self, other: &WorkProtocolVersion) -> bool {
        *self == other.as_u16()
    }
}

impl TryFrom<u16> for WorkProtocolVersion {
    type Error = WorkProtocolValueError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            Self::LEGACY_V2 => Ok(Self::LegacyV2),
            Self::CURRENT => Ok(Self::V3),
            actual => Err(WorkProtocolValueError::UnsupportedVersion { actual }),
        }
    }
}

impl Serialize for WorkProtocolVersion {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_u16(self.as_u16())
    }
}

impl<'de> Deserialize<'de> for WorkProtocolVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::try_from(u16::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

/// Current durable leased-work protocol major version number
pub const WORK_PROTOCOL_VERSION: u16 = WorkProtocolVersion::CURRENT;
/// Typed current durable leased-work protocol version
pub const CURRENT_WORK_PROTOCOL_VERSION: WorkProtocolVersion = WorkProtocolVersion::V3;
/// Maximum UTF-8 bytes in a worker failure reason
pub const MAX_FAILURE_REASON_BYTES: usize = 1_024;
/// Maximum UTF-8 bytes in one worker log line
pub const MAX_LOG_LINE_BYTES: usize = 1_024;
/// Maximum log lines in one worker observation push
pub const MAX_LOG_CHUNKS_PER_PUSH: usize = 64;
/// Maximum log lines returned by one operator worker-log request
pub const MAX_WORKER_LOG_LINES: u16 = 256;
/// Maximum unit identifiers in one explicit operator requeue request
pub const MAX_REQUEUE_UNITS: usize = 10_000;
/// Maximum unit events returned by one operator inspection
pub const MAX_UNIT_INSPECTION_EVENTS: u16 = 256;
/// Maximum unit summaries returned by one operator request
pub const MAX_UNIT_SUMMARIES: u16 = 256;
/// Maximum completed result records returned by one operator request
pub const MAX_UNIT_RESULTS: u16 = 256;
/// Maximum estimated serialized bytes in one completed result page
pub const MAX_UNIT_RESULT_PAGE_BYTES: usize = 4 * 1024 * 1024;

/// A versioned leased-work request envelope
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorkProtocolRequest {
    /// Protocol major version
    pub version: WorkProtocolVersion,
    /// Operation-specific request body
    #[serde(flatten)]
    pub action: WorkAction,
}

impl WorkProtocolRequest {
    /// Constructs an envelope using the current protocol version
    #[must_use]
    pub const fn new(action: WorkAction) -> Self {
        Self {
            version: CURRENT_WORK_PROTOCOL_VERSION,
            action,
        }
    }

    /// Constructs an envelope for an explicit protocol version
    pub fn for_version(
        version: WorkProtocolVersion,
        action: WorkAction,
    ) -> Result<Self, WorkProtocolValueError> {
        validate_action_version(version, &action)?;
        Ok(Self { version, action })
    }
}

impl<'de> Deserialize<'de> for WorkProtocolRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // decode outside adjacent-tag buffering so retained result bytes remain exact
        let request = RawWorkProtocolRequest::deserialize(deserializer)?;
        let payload = request.payload.get();
        let action = match request.action {
            WorkActionName::Register => decode_action(payload, WorkAction::Register),
            WorkActionName::Claim => decode_action(payload, WorkAction::Claim),
            WorkActionName::Renew => decode_action(payload, WorkAction::Renew),
            WorkActionName::Complete => decode_action(payload, WorkAction::Complete),
            WorkActionName::Fail => decode_action(payload, WorkAction::Fail),
            WorkActionName::Heartbeat => decode_action(payload, WorkAction::Heartbeat),
            WorkActionName::QueueSummary => decode_action(payload, WorkAction::QueueSummary),
            WorkActionName::WorkerSummaries => decode_action(payload, WorkAction::WorkerSummaries),
            WorkActionName::QueueControls => decode_action(payload, WorkAction::QueueControls),
            WorkActionName::QueueClaimControl => {
                decode_action(payload, WorkAction::QueueClaimControl)
            }
            WorkActionName::UnitSummaries => decode_action(payload, WorkAction::UnitSummaries),
            WorkActionName::UnitResults => decode_action(payload, WorkAction::UnitResults),
            WorkActionName::UnitInspection => decode_action(payload, WorkAction::UnitInspection),
            WorkActionName::Cancel => decode_action(payload, WorkAction::Cancel),
            WorkActionName::Requeue => decode_action(payload, WorkAction::Requeue),
            WorkActionName::SetMaxActiveLeases => {
                decode_action(payload, WorkAction::SetMaxActiveLeases)
            }
            WorkActionName::SetQueueClaimMode => {
                decode_action(payload, WorkAction::SetQueueClaimMode)
            }
            WorkActionName::PublishWorkerObservation => {
                decode_action(payload, WorkAction::PublishWorkerObservation)
            }
            WorkActionName::WorkerLogs => decode_action(payload, WorkAction::WorkerLogs),
            WorkActionName::ResolveArtifactAccess => {
                decode_action(payload, WorkAction::ResolveArtifactAccess)
            }
        }
        .map_err(de::Error::custom)?;

        validate_action_version(request.version, &action).map_err(de::Error::custom)?;

        Ok(Self {
            version: request.version,
            action,
        })
    }
}

fn decode_action<T>(
    payload: &str,
    action: impl FnOnce(T) -> WorkAction,
) -> Result<WorkAction, serde_json::Error>
where
    T: for<'de> Deserialize<'de>,
{
    serde_json::from_str(payload).map(action)
}

fn validate_action_version(
    version: WorkProtocolVersion,
    action: &WorkAction,
) -> Result<(), WorkProtocolValueError> {
    if version.is_legacy_v2() && matches!(action, WorkAction::ResolveArtifactAccess(_)) {
        return Err(WorkProtocolValueError::ArtifactAccessRequiresV3);
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWorkProtocolRequest {
    version: WorkProtocolVersion,
    action: WorkActionName,
    payload: Box<RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum WorkActionName {
    Register,
    Claim,
    Renew,
    Complete,
    Fail,
    Heartbeat,
    QueueSummary,
    WorkerSummaries,
    QueueControls,
    QueueClaimControl,
    UnitSummaries,
    UnitResults,
    UnitInspection,
    Cancel,
    Requeue,
    SetMaxActiveLeases,
    SetQueueClaimMode,
    PublishWorkerObservation,
    WorkerLogs,
    ResolveArtifactAccess,
}

/// Operations supported by the versioned leased-work service
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", content = "payload", rename_all = "snake_case")]
pub enum WorkAction {
    /// Register or authenticate a queue-scoped worker identity
    Register(RegisterWorkerRequest),
    /// Claim the next deterministic eligible unit
    Claim(ClaimWorkRequest),
    /// Extend an active lease with monotonic progress
    Renew(RenewLeaseRequest),
    /// Accept one final result for an active lease
    Complete(CompleteLeaseRequest),
    /// Record one typed active-lease failure
    Fail(FailLeaseRequest),
    /// Record worker liveness while it holds no work
    Heartbeat(HeartbeatRequest),
    /// Inspect aggregate queue progress
    QueueSummary(QueueSummaryRequest),
    /// Inspect registered worker observations
    WorkerSummaries(WorkerSummariesRequest),
    /// Inspect mutable operator controls for one queue
    QueueControls(QueueControlsRequest),
    /// Inspect whether new claims are open or paused for one queue
    QueueClaimControl(QueueClaimControlRequest),
    /// Inspect a bounded filtered page of work units
    UnitSummaries(UnitSummariesRequest),
    /// Inspect a bounded page of completed unit results
    UnitResults(UnitResultsRequest),
    /// Inspect one unit, its retained result, and a bounded event page
    UnitInspection(UnitInspectionRequest),
    /// Record monotonic operator cancellation intent
    Cancel(CancelQueueRequest),
    /// Requeue selected terminal failures through operator authority
    Requeue(RequeueWorkUnitsRequest),
    /// Set the queue-level active lease limit through operator authority
    SetMaxActiveLeases(SetMaxActiveLeasesRequest),
    /// Set whether new claims are open or paused through operator authority
    SetQueueClaimMode(SetQueueClaimModeRequest),
    /// Record a worker hardware telemetry sample and bounded log lines
    PublishWorkerObservation(PublishWorkerObservationRequest),
    /// Inspect a bounded page of a worker's retained log lines
    WorkerLogs(WorkerLogsRequest),
    /// Resolve one exact artifact location for an active lease
    ResolveArtifactAccess(ResolveArtifactAccessRequest),
}

impl WorkAction {
    /// Returns whether the operation changes durable or latest-observation state
    #[must_use]
    pub const fn is_mutating(&self) -> bool {
        !matches!(
            self,
            Self::QueueSummary(_)
                | Self::WorkerSummaries(_)
                | Self::QueueControls(_)
                | Self::QueueClaimControl(_)
                | Self::UnitSummaries(_)
                | Self::UnitResults(_)
                | Self::UnitInspection(_)
                | Self::WorkerLogs(_)
        )
    }

    /// Returns the stable operation name used in diagnostics
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Register(_) => "register",
            Self::Claim(_) => "claim",
            Self::Renew(_) => "renew",
            Self::Complete(_) => "complete",
            Self::Fail(_) => "fail",
            Self::Heartbeat(_) => "heartbeat",
            Self::QueueSummary(_) => "queue_summary",
            Self::WorkerSummaries(_) => "worker_summaries",
            Self::QueueControls(_) => "queue_controls",
            Self::QueueClaimControl(_) => "queue_claim_control",
            Self::UnitSummaries(_) => "unit_summaries",
            Self::UnitResults(_) => "unit_results",
            Self::UnitInspection(_) => "unit_inspection",
            Self::Cancel(_) => "cancel",
            Self::Requeue(_) => "requeue",
            Self::SetMaxActiveLeases(_) => "set_max_active_leases",
            Self::SetQueueClaimMode(_) => "set_queue_claim_mode",
            Self::PublishWorkerObservation(_) => "publish_worker_observation",
            Self::WorkerLogs(_) => "worker_logs",
            Self::ResolveArtifactAccess(_) => "resolve_artifact_access",
        }
    }
}

/// Queue and worker identity supplied when a worker first connects
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterWorkerRequest {
    /// Queue protected by the HTTP credential
    pub queue_id: WorkQueueId,
    /// Stable worker identity
    pub worker_id: WorkerId,
    /// Idempotency identity for this registration
    pub mutation_id: MutationId,
}

/// Idempotent request for the next eligible unit
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimWorkRequest {
    /// Queue to claim from
    pub queue_id: WorkQueueId,
    /// Authenticated worker making the claim
    pub worker_id: WorkerId,
    /// Identity that returns the same still-active lease after uncertain delivery
    pub mutation_id: MutationId,
}

/// Complete authority required for any active-lease mutation
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveLeaseIdentity {
    /// Owning queue
    pub queue_id: WorkQueueId,
    /// Leased work unit
    pub unit_id: WorkUnitId,
    /// Authenticated lease holder
    pub worker_id: WorkerId,
    /// Unguessable active lease authority
    pub lease_id: LeaseId,
}

/// Request to resolve one queue-declared artifact for an active lease
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveArtifactAccessRequest {
    /// Complete active lease identity
    pub lease: ActiveLeaseIdentity,
    /// Exact declaration from the assigned unit
    pub spec: ArtifactAccessSpec,
    /// Idempotency identity for this resolution
    pub mutation_id: MutationId,
}

impl ResolveArtifactAccessRequest {
    /// Constructs a lease-scoped artifact resolution request
    #[must_use]
    pub const fn new(
        lease: ActiveLeaseIdentity,
        spec: ArtifactAccessSpec,
        mutation_id: MutationId,
    ) -> Self {
        Self {
            lease,
            spec,
            mutation_id,
        }
    }
}

/// Idempotent active-lease renewal
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewLeaseRequest {
    /// Complete active lease identity
    pub lease: ActiveLeaseIdentity,
    /// Idempotency identity for this observation
    pub mutation_id: MutationId,
    /// Latest monotonic progress, when the queue defines progress semantics
    pub progress: Option<WorkProgress>,
}

/// A bounded opaque JSON result body
#[derive(Debug, Clone)]
pub struct WorkResultBody {
    raw: Box<RawValue>,
    value: Value,
}

impl PartialEq for WorkResultBody {
    fn eq(&self, other: &Self) -> bool {
        self.raw.get() == other.raw.get()
    }
}

impl Eq for WorkResultBody {}

impl WorkResultBody {
    /// Validates a result against the compiled retained-result safety ceiling
    pub fn new(value: Value) -> Result<Self, WorkProtocolValueError> {
        let encoded =
            serde_json::to_string(&value).map_err(WorkProtocolValueError::EncodeResult)?;
        let raw = RawValue::from_string(encoded).map_err(WorkProtocolValueError::EncodeResult)?;
        if raw.get().len() > MAX_RESULT_BYTES as usize {
            return Err(WorkProtocolValueError::ResultTooLarge {
                maximum: MAX_RESULT_BYTES,
                actual: raw.get().len(),
            });
        }

        Ok(Self { raw, value })
    }

    /// Returns the opaque JSON value
    #[must_use]
    pub const fn value(&self) -> &Value {
        &self.value
    }

    /// Consumes the wrapper and returns the opaque JSON value
    #[must_use]
    pub fn into_value(self) -> Value {
        self.value
    }

    /// Returns the exact UTF-8 JSON representation bound by this result's digest
    #[must_use]
    pub fn raw_json(&self) -> &str {
        self.raw.get()
    }

    /// Returns the SHA-256 identity of the exact JSON body
    pub fn digest(&self) -> Result<WorkPayloadDigest, WorkProtocolValueError> {
        Ok(WorkPayloadDigest::digest(self.raw.get().as_bytes()))
    }

    /// Validates this result body against a queue's retention policy
    pub fn validate_policy(&self, policy: ResultPolicy) -> Result<(), WorkProtocolValueError> {
        let ResultPolicy::RetainJson { max_bytes } = policy else {
            return Err(WorkProtocolValueError::ResultBodyNotRetained);
        };
        let actual = self.raw.get().len();
        if actual > max_bytes.get() as usize {
            return Err(WorkProtocolValueError::ResultTooLarge {
                maximum: max_bytes.get(),
                actual,
            });
        }
        Ok(())
    }
}

impl Serialize for WorkResultBody {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.raw.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for WorkResultBody {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        if raw.get().len() > MAX_RESULT_BYTES as usize {
            return Err(de::Error::custom(WorkProtocolValueError::ResultTooLarge {
                maximum: MAX_RESULT_BYTES,
                actual: raw.get().len(),
            }));
        }
        let value = serde_json::from_str(raw.get()).map_err(de::Error::custom)?;

        Ok(Self { raw, value })
    }
}

/// Idempotent active-lease completion
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteLeaseRequest {
    /// Complete active lease identity
    pub lease: ActiveLeaseIdentity,
    /// Idempotency identity for this completion delivery
    pub mutation_id: MutationId,
    /// Digest of the canonical application result, retained even without a body
    pub result_digest: WorkPayloadDigest,
    /// Optional bounded JSON body allowed by the queue result policy
    pub result: Option<WorkResultBody>,
}

impl CompleteLeaseRequest {
    /// Validates the optional result body against a queue's exact policy
    pub fn validate_result_policy(
        &self,
        policy: ResultPolicy,
    ) -> Result<(), WorkProtocolValueError> {
        match &self.result {
            Some(result) => {
                result.validate_policy(policy)?;
                if result.digest()? != self.result_digest {
                    return Err(WorkProtocolValueError::ResultDigestMismatch);
                }
                Ok(())
            }
            None => Ok(()),
        }
    }
}

/// A bounded sanitized worker failure reason
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkFailureReason(String);

impl WorkFailureReason {
    /// Validates a sanitized nonempty reason
    pub fn new(value: impl Into<String>) -> Result<Self, WorkProtocolValueError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > MAX_FAILURE_REASON_BYTES
            || value.chars().any(char::is_control)
        {
            return Err(WorkProtocolValueError::InvalidFailureReason);
        }
        Ok(Self(value))
    }

    /// Returns the sanitized reason
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WorkFailureReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for WorkFailureReason {
    type Err = WorkProtocolValueError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

impl Serialize for WorkFailureReason {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for WorkFailureReason {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

/// Idempotent active-lease failure report
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailLeaseRequest {
    /// Complete active lease identity
    pub lease: ActiveLeaseIdentity,
    /// Idempotency identity for this failure delivery
    pub mutation_id: MutationId,
    /// Stable application-independent failure category
    pub category: WorkFailureCategory,
    /// Sanitized bounded diagnostic
    pub reason: WorkFailureReason,
}

/// Idempotent idle worker liveness observation
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeartbeatRequest {
    /// Queue protected by the HTTP credential
    pub queue_id: WorkQueueId,
    /// Authenticated idle worker
    pub worker_id: WorkerId,
    /// Idempotency identity for this observation
    pub mutation_id: MutationId,
}

/// One bounded worker log line with a per-worker monotonic sequence
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerLogChunk {
    /// Per-worker strictly increasing line sequence
    pub sequence: u64,
    /// Origin stream for the line
    pub stream: WorkerLogStream,
    /// Line time as Unix time in whole seconds
    pub observed_at_unix_seconds: i64,
    /// Sanitized bounded log text without control characters
    pub text: String,
}

impl WorkerLogChunk {
    /// Validates the sanitized bounded line text
    pub fn validate(&self) -> Result<(), WorkProtocolValueError> {
        if self.text.is_empty()
            || self.text.len() > MAX_LOG_LINE_BYTES
            || self.text.chars().any(char::is_control)
        {
            return Err(WorkProtocolValueError::InvalidLogLine);
        }
        Ok(())
    }
}

/// Idempotent worker hardware telemetry and log push
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishWorkerObservationRequest {
    /// Queue protected by the HTTP credential
    pub queue_id: WorkQueueId,
    /// Authenticated worker reporting the observation
    pub worker_id: WorkerId,
    /// Idempotency identity for this observation delivery
    pub mutation_id: MutationId,
    /// Latest hardware and provider telemetry, when the worker collected any
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<WorkerTelemetrySample>,
    /// Bounded log lines with strictly increasing sequences
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<WorkerLogChunk>,
}

impl PublishWorkerObservationRequest {
    /// Validates the telemetry sample and the bounded monotonic log batch
    pub fn validate(&self) -> Result<(), WorkProtocolValueError> {
        if let Some(telemetry) = &self.telemetry {
            telemetry
                .validate()
                .map_err(|_| WorkProtocolValueError::InvalidTelemetrySample)?;
        }
        if self.logs.len() > MAX_LOG_CHUNKS_PER_PUSH {
            return Err(WorkProtocolValueError::InvalidLogChunkCount {
                actual: self.logs.len(),
            });
        }
        let mut previous: Option<u64> = None;
        for chunk in &self.logs {
            chunk.validate()?;
            if previous.is_some_and(|last| chunk.sequence <= last) {
                return Err(WorkProtocolValueError::NonMonotonicLogSequence);
            }
            previous = Some(chunk.sequence);
        }
        Ok(())
    }
}

/// Read-only queue summary request
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueSummaryRequest {
    /// Queue to inspect
    pub queue_id: WorkQueueId,
}

/// Read-only worker summary request
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSummariesRequest {
    /// Queue whose workers are inspected
    pub queue_id: WorkQueueId,
}

/// Read-only mutable queue-control request
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueControlsRequest {
    /// Queue whose controls are inspected
    pub queue_id: WorkQueueId,
}

/// Current mutable operator controls for one queue
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueControls {
    /// Queue that owns these controls
    pub queue_id: WorkQueueId,
    /// Current upper bound for simultaneous active leases
    pub max_active_leases: MaximumActiveLeases,
}

/// Whether a queue may create new claims
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueClaimMode {
    /// New claims may create leases
    Open,
    /// New claims are refused while active leases continue normally
    Paused,
}

/// Read-only request for the queue claim admission control
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueClaimControlRequest {
    /// Queue whose claim admission is inspected
    pub queue_id: WorkQueueId,
}

/// Current queue claim admission control
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueClaimControl {
    /// Queue that owns this control
    pub queue_id: WorkQueueId,
    /// Whether new claims may create leases
    pub claim_mode: QueueClaimMode,
}

/// Bounded operator-only work-unit list request
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitSummariesRequest {
    /// Queue whose units are inspected
    pub queue_id: WorkQueueId,
    /// Optional unique state filter; omission selects every state
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub states: Option<Vec<WorkUnitState>>,
    /// Return units whose manifest ordinal is larger than this cursor
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_ordinal: Option<u64>,
    /// Maximum rows to return
    pub limit: u16,
}

impl UnitSummariesRequest {
    /// Validates the page size and optional nonempty unique state filter
    pub fn validate(&self) -> Result<(), WorkProtocolValueError> {
        if self.limit == 0 || self.limit > MAX_UNIT_SUMMARIES {
            return Err(WorkProtocolValueError::InvalidUnitSummaryLimit { actual: self.limit });
        }
        let Some(states) = &self.states else {
            return Ok(());
        };
        if states.is_empty() {
            return Err(WorkProtocolValueError::EmptyUnitStateFilter);
        }
        let mut states = states.clone();
        states.sort_by_key(|state| *state as u8);
        if states.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(WorkProtocolValueError::DuplicateUnitStateFilter);
        }
        Ok(())
    }
}

/// Bounded operator-only completed-result page request
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitResultsRequest {
    /// Queue whose completed results are inspected
    pub queue_id: WorkQueueId,
    /// Return results whose manifest ordinal is larger than this cursor
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_ordinal: Option<u64>,
    /// Maximum records to return before the page byte budget is applied
    pub limit: u16,
}

impl UnitResultsRequest {
    /// Validates the nonzero completed-result page size
    pub fn validate(&self) -> Result<(), WorkProtocolValueError> {
        if self.limit == 0 || self.limit > MAX_UNIT_RESULTS {
            return Err(WorkProtocolValueError::InvalidUnitResultLimit { actual: self.limit });
        }
        Ok(())
    }
}

/// A failure retained on a pending, failed, or cancelled unit
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkUnitFailure {
    /// Stable failure category
    pub category: WorkFailureCategory,
    /// Sanitized failure reason
    pub reason: String,
}

/// State-specific data for one unit summary
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WorkUnitSummaryStatus {
    /// Unit is eligible for a claim
    Pending {
        /// Most recent retryable failure, when one exists
        last_failure: Option<WorkUnitFailure>,
    },
    /// Unit is owned by an active lease
    Leased {
        /// Worker holding the lease
        worker_id: WorkerId,
        /// Active lease identity
        lease_id: LeaseId,
        /// Latest monotonic lease progress
        progress: WorkProgress,
    },
    /// Unit completed with an accepted result digest
    Completed {
        /// Accepted result identity
        result_digest: WorkPayloadDigest,
    },
    /// Unit reached a terminal failure
    Failed {
        /// Terminal failure
        failure: WorkUnitFailure,
    },
    /// Unit ended because of queue cancellation
    Cancelled {
        /// Failure retained before cancellation, when one exists
        last_failure: Option<WorkUnitFailure>,
    },
}

/// One bounded operator row without payload or retained result bytes
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkUnitSummary {
    /// Stable unit identity
    pub unit_id: WorkUnitId,
    /// Zero-based manifest position
    pub ordinal: u64,
    /// Number of issued leases
    pub attempt_count: u64,
    /// Latest durable change time as Unix seconds
    pub updated_at_unix_seconds: i64,
    /// State-specific data
    pub status: WorkUnitSummaryStatus,
}

/// One bounded ascending page of unit summaries
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitSummaryPage {
    /// Owning queue
    pub queue_id: WorkQueueId,
    /// Unit rows in manifest order
    pub units: Vec<WorkUnitSummary>,
    /// Cursor for a later page, when more rows exist
    pub next_after_ordinal: Option<u64>,
}

/// One completed unit and its exact retained result, when available
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompletedUnitResult {
    /// Stable unit identity
    pub unit_id: WorkUnitId,
    /// Zero-based manifest position
    pub ordinal: u64,
    /// Digest of the exact accepted result bytes
    pub result_digest: WorkPayloadDigest,
    /// Exact retained JSON result, or none for a digest-only queue
    pub result: Option<WorkResultBody>,
}

/// One bounded ascending page of completed unit results
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitResultPage {
    /// Owning queue
    pub queue_id: WorkQueueId,
    /// Completed result rows in manifest order
    pub units: Vec<CompletedUnitResult>,
    /// Cursor for a later page, when more rows exist
    pub next_after_ordinal: Option<u64>,
}

/// Bounded operator-only inspection request for one work unit
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitInspectionRequest {
    /// Queue containing the unit
    pub queue_id: WorkQueueId,
    /// Unit to inspect
    pub unit_id: WorkUnitId,
    /// Return events with a larger sequence
    #[serde(default)]
    pub after_event_sequence: u64,
    /// Maximum event rows to return
    pub event_limit: u16,
}

impl UnitInspectionRequest {
    /// Validates the nonzero bounded event page size
    pub fn validate(&self) -> Result<(), WorkProtocolValueError> {
        if self.event_limit == 0 || self.event_limit > MAX_UNIT_INSPECTION_EVENTS {
            return Err(WorkProtocolValueError::InvalidInspectionEventLimit {
                actual: self.event_limit,
            });
        }
        Ok(())
    }
}

/// One append-only work-unit event returned to an operator
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkUnitEvent {
    /// Queue-wide durable event sequence
    pub sequence: u64,
    /// Lease related to the event, when present
    pub lease_id: Option<LeaseId>,
    /// Stable event kind
    pub kind: String,
    /// Observation time as Unix seconds
    pub observed_at_unix_seconds: i64,
    /// Bounded event detail, when present
    pub detail: Option<String>,
}

/// Bounded operator view of one unit and its retained output
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkUnitInspection {
    /// Owning queue
    pub queue_id: WorkQueueId,
    /// Stable unit identity
    pub unit_id: WorkUnitId,
    /// Current durable state
    pub state: WorkUnitState,
    /// Number of issued lease attempts
    pub attempt_count: u16,
    /// Accepted result identity, when completed
    pub result_digest: Option<WorkPayloadDigest>,
    /// Retained JSON result body, when queue policy permits it
    pub result: Option<WorkResultBody>,
    /// Stable terminal failure category, when present
    pub failure_category: Option<WorkFailureCategory>,
    /// Sanitized terminal failure reason, when present
    pub failure_reason: Option<String>,
    /// Bounded append-only event page
    pub events: Vec<WorkUnitEvent>,
    /// Last returned sequence for a later page
    pub next_event_sequence: u64,
}

/// Bounded operator-only request for one worker's retained log tail
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerLogsRequest {
    /// Queue containing the worker
    pub queue_id: WorkQueueId,
    /// Worker whose retained log tail is inspected
    pub worker_id: WorkerId,
    /// Return lines with a larger sequence
    #[serde(default)]
    pub after_sequence: u64,
    /// Maximum log lines to return
    pub limit: u16,
}

impl WorkerLogsRequest {
    /// Validates the nonzero bounded log page size
    pub fn validate(&self) -> Result<(), WorkProtocolValueError> {
        if self.limit == 0 || self.limit > MAX_WORKER_LOG_LINES {
            return Err(WorkProtocolValueError::InvalidWorkerLogLimit { actual: self.limit });
        }
        Ok(())
    }
}

/// One retained worker log line returned to an operator
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerLogLine {
    /// Per-worker monotonic line sequence
    pub sequence: u64,
    /// Origin stream for the line
    pub stream: WorkerLogStream,
    /// Line time as Unix time in whole seconds
    pub observed_at_unix_seconds: i64,
    /// Sanitized bounded log text
    pub text: String,
}

/// One bounded ascending page of a worker's retained log lines
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerLogPage {
    /// Owning queue
    pub queue_id: WorkQueueId,
    /// Worker that produced these lines
    pub worker_id: WorkerId,
    /// Log lines in ascending sequence order
    pub lines: Vec<WorkerLogLine>,
    /// Cursor for a later page, when more lines exist
    pub next_after_sequence: Option<u64>,
}

/// Idempotent operator cancellation request
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelQueueRequest {
    /// Queue to cancel
    pub queue_id: WorkQueueId,
    /// Idempotency identity for cancellation intent
    pub mutation_id: MutationId,
}

/// Explicit idempotent operator requeue request
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequeueWorkUnitsRequest {
    /// Queue containing the terminal failures
    pub queue_id: WorkQueueId,
    /// Idempotency identity for the exact selected set
    pub mutation_id: MutationId,
    /// Selected terminally failed unit identifiers
    pub unit_ids: Vec<WorkUnitId>,
}

impl RequeueWorkUnitsRequest {
    /// Validates a nonempty bounded set without duplicate units
    pub fn validate(&self) -> Result<(), WorkProtocolValueError> {
        if self.unit_ids.is_empty() || self.unit_ids.len() > MAX_REQUEUE_UNITS {
            return Err(WorkProtocolValueError::InvalidRequeueCount {
                actual: self.unit_ids.len(),
            });
        }
        let mut sorted = self.unit_ids.clone();
        sorted.sort();
        if sorted.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(WorkProtocolValueError::DuplicateRequeueUnit);
        }
        Ok(())
    }
}

/// Idempotent operator request for a new active-lease limit
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetMaxActiveLeasesRequest {
    /// Queue whose active-lease limit changes
    pub queue_id: WorkQueueId,
    /// Idempotency identity for this exact limit update
    pub mutation_id: MutationId,
    /// New upper bound for simultaneous active leases
    pub max_active_leases: MaximumActiveLeases,
}

/// Idempotent operator request for a new queue claim admission mode
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetQueueClaimModeRequest {
    /// Queue whose claim admission changes
    pub queue_id: WorkQueueId,
    /// Idempotency identity for this exact mode update
    pub mutation_id: MutationId,
    /// Whether new claims may create leases
    pub claim_mode: QueueClaimMode,
}

/// A versioned leased-work response envelope
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkProtocolResponse {
    /// Protocol major version
    pub version: WorkProtocolVersion,
    /// Successful operation result or structured failure
    #[serde(flatten)]
    pub result: WorkResult,
}

impl<'de> Deserialize<'de> for WorkProtocolResponse {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // decode outside adjacent-tag buffering so inspected result bytes remain exact
        let response = RawWorkProtocolResponse::deserialize(deserializer)?;
        let payload = response.payload.get();
        let result = match response.result {
            WorkResultName::Registered => decode_result(payload, WorkResult::Registered),
            WorkResultName::Claimed => decode_result(payload, WorkResult::Claimed),
            WorkResultName::Renewed => decode_result(payload, WorkResult::Renewed),
            WorkResultName::Completed => decode_result(payload, WorkResult::Completed),
            WorkResultName::Failed => decode_result(payload, WorkResult::Failed),
            WorkResultName::Heartbeat => decode_result(payload, WorkResult::Heartbeat),
            WorkResultName::QueueSummary => decode_result(payload, WorkResult::QueueSummary),
            WorkResultName::WorkerSummaries => decode_result(payload, WorkResult::WorkerSummaries),
            WorkResultName::QueueControls => decode_result(payload, WorkResult::QueueControls),
            WorkResultName::QueueClaimControl => {
                decode_result(payload, WorkResult::QueueClaimControl)
            }
            WorkResultName::UnitSummaries => decode_result(payload, WorkResult::UnitSummaries),
            WorkResultName::UnitResults => decode_result(payload, WorkResult::UnitResults),
            WorkResultName::UnitInspection => decode_result(payload, WorkResult::UnitInspection),
            WorkResultName::Cancelled => decode_result(payload, WorkResult::Cancelled),
            WorkResultName::Requeued => decode_result(payload, WorkResult::Requeued),
            WorkResultName::MaxActiveLeasesSet => {
                decode_result(payload, WorkResult::MaxActiveLeasesSet)
            }
            WorkResultName::QueueClaimModeSet => {
                decode_result(payload, WorkResult::QueueClaimModeSet)
            }
            WorkResultName::WorkerObservationPublished => {
                decode_result(payload, WorkResult::WorkerObservationPublished)
            }
            WorkResultName::WorkerLogs => decode_result(payload, WorkResult::WorkerLogs),
            WorkResultName::ArtifactAccessResolved => {
                decode_result(payload, WorkResult::ArtifactAccessResolved)
            }
            WorkResultName::Error => decode_result(payload, WorkResult::Error),
        }
        .map_err(de::Error::custom)?;

        validate_result_version(response.version, &result).map_err(de::Error::custom)?;

        Ok(Self {
            version: response.version,
            result,
        })
    }
}

fn decode_result<T>(
    payload: &str,
    result: impl FnOnce(T) -> WorkResult,
) -> Result<WorkResult, serde_json::Error>
where
    T: for<'de> Deserialize<'de>,
{
    serde_json::from_str(payload).map(result)
}

fn validate_result_version(
    version: WorkProtocolVersion,
    result: &WorkResult,
) -> Result<(), WorkProtocolValueError> {
    if version.is_legacy_v2() && matches!(result, WorkResult::ArtifactAccessResolved(_)) {
        return Err(WorkProtocolValueError::ArtifactAccessRequiresV3);
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWorkProtocolResponse {
    version: WorkProtocolVersion,
    result: WorkResultName,
    payload: Box<RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum WorkResultName {
    Registered,
    Claimed,
    Renewed,
    Completed,
    Failed,
    Heartbeat,
    QueueSummary,
    WorkerSummaries,
    QueueControls,
    QueueClaimControl,
    UnitSummaries,
    UnitResults,
    UnitInspection,
    Cancelled,
    Requeued,
    MaxActiveLeasesSet,
    QueueClaimModeSet,
    WorkerObservationPublished,
    WorkerLogs,
    ArtifactAccessResolved,
    Error,
}

impl WorkProtocolResponse {
    /// Constructs an envelope using the current protocol version
    #[must_use]
    pub const fn new(result: WorkResult) -> Self {
        Self {
            version: CURRENT_WORK_PROTOCOL_VERSION,
            result,
        }
    }

    /// Constructs an envelope for an explicit protocol version
    pub fn for_version(
        version: WorkProtocolVersion,
        result: WorkResult,
    ) -> Result<Self, WorkProtocolValueError> {
        validate_result_version(version, &result)?;
        Ok(Self { version, result })
    }
}

/// Successful and failed leased-work results
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", content = "payload", rename_all = "snake_case")]
pub enum WorkResult {
    /// Worker registration was accepted
    Registered(MutationReceipt),
    /// Claim resolved to an assignment or confirmed that no work is available
    Claimed(ClaimOutcome),
    /// Lease expiry was extended or queue cancellation was observed
    Renewed(RenewalOutcome),
    /// Completion was durably accepted or returned from stored history
    Completed(CompletionOutcome),
    /// Failure was durably accepted
    Failed(FailureOutcome),
    /// Idle heartbeat was accepted
    Heartbeat(MutationReceipt),
    /// Aggregate queue summary
    QueueSummary(QueueSummary),
    /// Latest worker summaries
    WorkerSummaries(Vec<WorkerSummary>),
    /// Current mutable queue controls
    QueueControls(QueueControls),
    /// Current queue claim admission control
    QueueClaimControl(QueueClaimControl),
    /// Bounded filtered page of unit summaries
    UnitSummaries(UnitSummaryPage),
    /// Bounded page of completed unit results
    UnitResults(UnitResultPage),
    /// One bounded operator-only unit inspection
    UnitInspection(WorkUnitInspection),
    /// Queue cancellation intent was accepted
    Cancelled(MutationReceipt),
    /// Selected failures were requeued
    Requeued(RequeueOutcome),
    /// Queue-level active-lease limit was accepted
    MaxActiveLeasesSet(MaxActiveLeasesSetOutcome),
    /// Queue claim admission mode was accepted
    QueueClaimModeSet(QueueClaimModeSetOutcome),
    /// Worker telemetry and log observation was accepted
    WorkerObservationPublished(MutationReceipt),
    /// Bounded page of a worker's retained log lines
    WorkerLogs(WorkerLogPage),
    /// Artifact access resolution outcome
    ArtifactAccessResolved(ArtifactAccessResolution),
    /// Stable structured service rejection
    Error(WorkProtocolError),
}

/// Receipt for a mutation with no additional result data
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MutationReceipt {
    /// Idempotency identity accepted by the service
    pub mutation_id: MutationId,
}

/// Claim result bound to its idempotency identity
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimOutcome {
    /// Claim identity that created or recovered this result
    pub mutation_id: MutationId,
    /// Active assignment, or none when no unit is eligible
    pub assignment: Option<WorkAssignment>,
}

/// The successful artifact URL and its exact authorization identity
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactAccessGrant {
    /// Resolution mutation identity
    pub mutation_id: MutationId,
    /// Lease authority that authorized this grant
    pub lease: ActiveLeaseIdentity,
    /// Exact declaration that was resolved
    pub spec: ArtifactAccessSpec,
    /// Short-lived object-specific URL
    pub url: ArtifactAccessUrl,
    /// Absolute expiry of the returned URL
    pub expires_at_unix_seconds: i64,
}

/// Why an artifact resolution can be retried under the same active lease
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ArtifactAccessRetryReason {
    /// The exact object is not published yet
    ArtifactNotPublished,
    /// The configured issuer is temporarily unavailable
    IssuerUnavailable,
    /// The returned URL expired before the transfer completed
    UrlExpired,
}

/// Why an artifact resolution cannot be retried
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ArtifactAccessTerminalReason {
    /// The active lease is no longer valid
    LeaseLost,
    /// Queue cancellation made the lease unusable
    Cancelled,
    /// The declaration was not authorized by the assigned unit
    Undeclared,
    /// A queue or declaration deadline passed
    DeadlineExceeded,
    /// The object identity changed after authorization
    ContentChanged,
}

/// Retryable artifact resolution outcome
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactAccessRetryable {
    /// Resolution mutation identity
    pub mutation_id: MutationId,
    /// Lease authority used by the request
    pub lease: ActiveLeaseIdentity,
    /// Exact declaration used by the request
    pub spec: ArtifactAccessSpec,
    /// Retry classification
    pub reason: ArtifactAccessRetryReason,
}

/// Terminal artifact resolution outcome
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactAccessTerminal {
    /// Resolution mutation identity
    pub mutation_id: MutationId,
    /// Lease authority used by the request
    pub lease: ActiveLeaseIdentity,
    /// Exact declaration used by the request
    pub spec: ArtifactAccessSpec,
    /// Terminal classification
    pub reason: ArtifactAccessTerminalReason,
}

/// Result of an artifact access resolution request
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "payload", rename_all = "snake_case")]
pub enum ArtifactAccessResolution {
    /// The issuer returned a bounded object-specific URL
    Granted(ArtifactAccessGrant),
    /// The worker may retry while the same lease and deadlines remain active
    Retryable(ArtifactAccessRetryable),
    /// The request cannot be retried for this lease
    Terminal(ArtifactAccessTerminal),
}

/// Lease renewal result
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewalOutcome {
    /// Renewal identity accepted by the service
    pub mutation_id: MutationId,
    /// New lease expiry as Unix time in whole seconds
    pub expires_at_unix_seconds: i64,
    /// Whether durable cancellation intent requires the worker to stop
    pub queue_cancelled: bool,
}

/// Idempotent completion result
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionOutcome {
    /// Completion mutation identity
    pub mutation_id: MutationId,
    /// Digest of the one accepted result
    pub result_digest: WorkPayloadDigest,
    /// Whether the outcome came from an earlier accepted delivery
    pub already_accepted: bool,
}

/// Durable failure transition result
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureOutcome {
    /// Failure mutation identity
    pub mutation_id: MutationId,
    /// Resulting pending or terminal state
    pub unit_state: WorkUnitState,
}

/// Explicit terminal-failure requeue result
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequeueOutcome {
    /// Requeue mutation identity
    pub mutation_id: MutationId,
    /// Number of selected units moved to pending
    pub requeued_units: u32,
}

/// Accepted active-lease limit update
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaxActiveLeasesSetOutcome {
    /// Update mutation identity
    pub mutation_id: MutationId,
    /// Active-lease limit accepted by this mutation
    pub max_active_leases: MaximumActiveLeases,
}

/// Accepted queue claim admission mode update
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueClaimModeSetOutcome {
    /// Update mutation identity
    pub mutation_id: MutationId,
    /// Claim admission mode accepted by this mutation
    pub claim_mode: QueueClaimMode,
}

/// Structured leased-work service error safe to log
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkProtocolError {
    /// Stable machine-readable error code
    pub code: WorkErrorCode,
    /// Sanitized human-readable message
    pub message: String,
    /// Whether the same idempotent request can be retried
    pub retryable: bool,
}

/// Stable protocol-v2 leased-work error code
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkErrorCode {
    /// Request JSON does not follow the protocol schema
    InvalidRequest,
    /// Request uses an unsupported protocol version
    UnsupportedVersion,
    /// Request body exceeds the service bound
    RequestTooLarge,
    /// HTTP authentication failed
    Unauthorized,
    /// Credential does not grant this queue or operator action
    Forbidden,
    /// Queue does not exist
    QueueNotFound,
    /// Work unit does not exist in the addressed queue
    UnknownUnit,
    /// Worker does not exist or is not registered
    WorkerNotRegistered,
    /// Queue is no longer accepting claims
    QueueClosed,
    /// No unit is currently eligible
    NoWorkAvailable,
    /// Active lease identity does not match durable state
    LeaseMismatch,
    /// Active lease expired before the mutation was accepted
    LeaseExpired,
    /// Progress moved backwards within one active lease
    ProgressConflict,
    /// An idempotency identity was reused with different content
    MutationConflict,
    /// An accepted completion has another result digest
    ResultConflict,
    /// Optional result body violates the queue policy
    ResultRejected,
    /// Worker capability document has another canonical identity
    CapabilityMismatch,
    /// Worker capability document does not support the required contract
    CapabilityUnsupported,
    /// Selected work unit is not an eligible terminal failure
    UnitNotRequeueable,
    /// Durable state rejected an invariant or database operation
    StateUnavailable,
    /// Service failed internally
    Internal,
    /// A newer service returned a code unknown to this client
    Unknown(String),
}

impl WorkErrorCode {
    /// Returns the stable wire label
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::UnsupportedVersion => "unsupported_version",
            Self::RequestTooLarge => "request_too_large",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::QueueNotFound => "queue_not_found",
            Self::UnknownUnit => "unknown_unit",
            Self::WorkerNotRegistered => "worker_not_registered",
            Self::QueueClosed => "queue_closed",
            Self::NoWorkAvailable => "no_work_available",
            Self::LeaseMismatch => "lease_mismatch",
            Self::LeaseExpired => "lease_expired",
            Self::ProgressConflict => "progress_conflict",
            Self::MutationConflict => "mutation_conflict",
            Self::ResultConflict => "result_conflict",
            Self::ResultRejected => "result_rejected",
            Self::CapabilityMismatch => "capability_mismatch",
            Self::CapabilityUnsupported => "capability_unsupported",
            Self::UnitNotRequeueable => "unit_not_requeueable",
            Self::StateUnavailable => "state_unavailable",
            Self::Internal => "internal",
            Self::Unknown(code) => code,
        }
    }
}

impl From<String> for WorkErrorCode {
    fn from(code: String) -> Self {
        match code.as_str() {
            "invalid_request" => Self::InvalidRequest,
            "unsupported_version" => Self::UnsupportedVersion,
            "request_too_large" => Self::RequestTooLarge,
            "unauthorized" => Self::Unauthorized,
            "forbidden" => Self::Forbidden,
            "queue_not_found" => Self::QueueNotFound,
            "unknown_unit" => Self::UnknownUnit,
            "worker_not_registered" => Self::WorkerNotRegistered,
            "queue_closed" => Self::QueueClosed,
            "no_work_available" => Self::NoWorkAvailable,
            "lease_mismatch" => Self::LeaseMismatch,
            "lease_expired" => Self::LeaseExpired,
            "progress_conflict" => Self::ProgressConflict,
            "mutation_conflict" => Self::MutationConflict,
            "result_conflict" => Self::ResultConflict,
            "result_rejected" => Self::ResultRejected,
            "capability_mismatch" => Self::CapabilityMismatch,
            "capability_unsupported" => Self::CapabilityUnsupported,
            "unit_not_requeueable" => Self::UnitNotRequeueable,
            "state_unavailable" => Self::StateUnavailable,
            "internal" => Self::Internal,
            _ => Self::Unknown(code),
        }
    }
}

impl fmt::Display for WorkErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for WorkErrorCode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for WorkErrorCode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(String::deserialize(deserializer)?.into())
    }
}

/// A protocol primitive violates a versioned bound or policy
#[derive(Debug, Error)]
pub enum WorkProtocolValueError {
    /// A wire envelope uses a protocol version other than v2 or v3
    #[error("unsupported work protocol version {actual}; expected 2 or 3")]
    UnsupportedVersion {
        /// Supplied wire version
        actual: u16,
    },
    /// Artifact access is available only in protocol v3
    #[error("artifact access requires work protocol version 3")]
    ArtifactAccessRequiresV3,
    /// A failure reason is empty, too long, or contains control characters
    #[error(
        "failure reason must contain 1 to {MAX_FAILURE_REASON_BYTES} bytes without control characters"
    )]
    InvalidFailureReason,
    /// A result body cannot be serialized
    #[error("failed to encode work result: {0}")]
    EncodeResult(#[source] serde_json::Error),
    /// A serialized result body exceeds its compiled or queue-specific bound
    #[error("work result is {actual} bytes; maximum is {maximum} bytes")]
    ResultTooLarge {
        /// Maximum serialized JSON bytes
        maximum: u32,
        /// Actual serialized JSON bytes
        actual: usize,
    },
    /// A result body was supplied for a digest-only queue
    #[error("queue result policy does not retain result bodies")]
    ResultBodyNotRetained,
    /// A retained result body does not match its declared digest
    #[error("retained result body does not match its declared digest")]
    ResultDigestMismatch,
    /// A requeue selection is empty or exceeds its compiled limit
    #[error("requeue request contains {actual} units; expected 1 to {MAX_REQUEUE_UNITS}")]
    InvalidRequeueCount {
        /// Actual selected unit count
        actual: usize,
    },
    /// A requeue request selects one unit more than once
    #[error("requeue request contains a duplicate unit id")]
    DuplicateRequeueUnit,
    /// A unit inspection asks for zero or too many event rows
    #[error("unit inspection event limit is {actual}; expected 1 to {MAX_UNIT_INSPECTION_EVENTS}")]
    InvalidInspectionEventLimit {
        /// Requested event count
        actual: u16,
    },
    /// A unit-summary request asks for zero or too many rows
    #[error("unit summary limit is {actual}; expected 1 to {MAX_UNIT_SUMMARIES}")]
    InvalidUnitSummaryLimit {
        /// Requested row count
        actual: u16,
    },
    /// A completed-result request asks for zero or too many records
    #[error("unit result limit is {actual}; expected 1 to {MAX_UNIT_RESULTS}")]
    InvalidUnitResultLimit {
        /// Requested record count
        actual: u16,
    },
    /// A supplied unit-state filter contains no states
    #[error("unit summary state filter cannot be empty")]
    EmptyUnitStateFilter,
    /// A supplied unit-state filter repeats one state
    #[error("unit summary state filter contains a duplicate state")]
    DuplicateUnitStateFilter,
    /// A telemetry sample violates a compiled bound
    #[error("worker telemetry sample is outside its permitted bounds")]
    InvalidTelemetrySample,
    /// A log line is empty, too long, or contains control characters
    #[error("log line must contain 1 to {MAX_LOG_LINE_BYTES} bytes without control characters")]
    InvalidLogLine,
    /// A worker observation carries more than the compiled log-line limit
    #[error("worker observation contains {actual} log lines; maximum is {MAX_LOG_CHUNKS_PER_PUSH}")]
    InvalidLogChunkCount {
        /// Actual log-line count
        actual: usize,
    },
    /// Log lines in one push are not strictly increasing by sequence
    #[error("worker observation log sequences must strictly increase")]
    NonMonotonicLogSequence,
    /// A worker-log request asks for zero or too many lines
    #[error("worker log limit is {actual}; expected 1 to {MAX_WORKER_LOG_LINES}")]
    InvalidWorkerLogLimit {
        /// Requested line count
        actual: u16,
    },
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        ActiveLeaseIdentity, ArtifactAccessGrant, ArtifactAccessResolution,
        ArtifactAccessRetryReason, ArtifactAccessRetryable, ClaimWorkRequest, CompleteLeaseRequest,
        CompletedUnitResult, MutationReceipt, PublishWorkerObservationRequest, QueueClaimControl,
        QueueClaimControlRequest, QueueClaimMode, QueueClaimModeSetOutcome,
        ResolveArtifactAccessRequest, UnitResultPage, UnitResultsRequest, WorkAction,
        WorkErrorCode, WorkFailureReason, WorkProtocolRequest, WorkProtocolResponse,
        WorkProtocolValueError, WorkProtocolVersion, WorkResult, WorkResultBody, WorkerLogChunk,
        WorkerLogsRequest,
    };
    use crate::WORK_PROTOCOL_VERSION;
    use crate::domain::{
        LeaseId, MutationId, WorkPayloadDigest, WorkQueueId, WorkUnitId, WorkerId, WorkerLogStream,
        WorkerTelemetrySample,
    };
    use crate::{ArtifactAccessOperation, ArtifactAccessSpec, ArtifactAccessUrl, ArtifactLocation};

    fn queue_id() -> WorkQueueId {
        "01912345-6789-7abc-8def-0123456789ab".parse().unwrap()
    }

    fn mutation_id() -> MutationId {
        "01912345-6789-7abc-8def-0123456789ac".parse().unwrap()
    }

    #[test]
    fn requests_use_a_versioned_flat_action_envelope() {
        let request = WorkProtocolRequest::new(WorkAction::Claim(ClaimWorkRequest {
            queue_id: queue_id(),
            worker_id: WorkerId::new("worker-a").unwrap(),
            mutation_id: mutation_id(),
        }));

        let json = serde_json::to_value(request).unwrap();
        assert_eq!(json["version"], WORK_PROTOCOL_VERSION);
        assert_eq!(json["action"], "claim");
        assert_eq!(json["payload"]["queue_id"], queue_id().as_str());
    }

    #[test]
    fn protocol_versions_are_typed_and_v2_resolve_is_rejected() {
        let claim = WorkProtocolRequest::new(WorkAction::Claim(ClaimWorkRequest {
            queue_id: queue_id(),
            worker_id: WorkerId::new("worker-a").unwrap(),
            mutation_id: mutation_id(),
        }));
        assert_eq!(claim.version, WorkProtocolVersion::V3);
        assert_eq!(serde_json::to_value(&claim).unwrap()["version"], 3);
        assert!(WorkProtocolVersion::try_from(1).is_err());
        assert!(serde_json::from_str::<WorkProtocolRequest>(
            r#"{"version":1,"action":"claim","payload":{"queue_id":"01912345-6789-7abc-8def-0123456789ab","worker_id":"worker-a","mutation_id":"01912345-6789-7abc-8def-0123456789ac"}}"#
        )
        .is_err());

        let spec = ArtifactAccessSpec::new(
            ArtifactLocation::new("s3://bucket/model.bin").unwrap(),
            ArtifactAccessOperation::Read,
            1_789_000_000,
        )
        .unwrap();
        let resolve = WorkAction::ResolveArtifactAccess(ResolveArtifactAccessRequest::new(
            ActiveLeaseIdentity {
                queue_id: queue_id(),
                unit_id: WorkUnitId::new("unit-a").unwrap(),
                worker_id: WorkerId::new("worker-a").unwrap(),
                lease_id: LeaseId::from_bytes([1; 16]),
            },
            spec,
            mutation_id(),
        ));
        let v2 = WorkProtocolRequest::for_version(WorkProtocolVersion::LegacyV2, resolve.clone());
        assert!(matches!(
            v2,
            Err(WorkProtocolValueError::ArtifactAccessRequiresV3)
        ));
        let encoded = serde_json::to_string(&WorkProtocolRequest::new(resolve)).unwrap();
        assert!(encoded.contains(r#""version":3"#));
        assert!(serde_json::from_str::<WorkProtocolRequest>(&encoded).is_ok());
        let v2_wire = encoded.replacen("\"version\":3", "\"version\":2", 1);
        assert!(serde_json::from_str::<WorkProtocolRequest>(&v2_wire).is_err());
    }

    #[test]
    fn artifact_access_response_round_trips_typed_outcomes() {
        let spec = ArtifactAccessSpec::new(
            ArtifactLocation::new("s3://bucket/model.bin").unwrap(),
            ArtifactAccessOperation::Read,
            1_789_000_000,
        )
        .unwrap();
        let lease = ActiveLeaseIdentity {
            queue_id: queue_id(),
            unit_id: WorkUnitId::new("unit-a").unwrap(),
            worker_id: WorkerId::new("worker-a").unwrap(),
            lease_id: LeaseId::from_bytes([1; 16]),
        };
        let grant = ArtifactAccessGrant {
            mutation_id: mutation_id(),
            lease: lease.clone(),
            spec: spec.clone(),
            url: ArtifactAccessUrl::new("https://objects.example/model.bin?sig=secret").unwrap(),
            expires_at_unix_seconds: 1_789_000_000,
        };
        let response = WorkProtocolResponse::new(WorkResult::ArtifactAccessResolved(
            ArtifactAccessResolution::Granted(grant),
        ));
        let encoded = serde_json::to_string(&response).unwrap();
        assert!(encoded.contains("sig=secret"));
        assert_eq!(
            serde_json::from_str::<WorkProtocolResponse>(&encoded).unwrap(),
            response
        );

        let retry = ArtifactAccessResolution::Retryable(ArtifactAccessRetryable {
            mutation_id: mutation_id(),
            lease,
            spec,
            reason: ArtifactAccessRetryReason::IssuerUnavailable,
        });
        let v2 = WorkProtocolResponse::for_version(
            WorkProtocolVersion::LegacyV2,
            WorkResult::ArtifactAccessResolved(retry),
        );
        assert!(matches!(
            v2,
            Err(WorkProtocolValueError::ArtifactAccessRequiresV3)
        ));
    }

    #[test]
    fn responses_use_a_versioned_flat_result_envelope() {
        let response = WorkProtocolResponse::new(WorkResult::Registered(MutationReceipt {
            mutation_id: mutation_id(),
        }));
        let encoded = serde_json::to_string(&response).unwrap();

        assert_eq!(
            encoded,
            format!(
                r#"{{"version":3,"result":"registered","payload":{{"mutation_id":"{}"}}}}"#,
                mutation_id()
            )
        );
        assert_eq!(
            serde_json::from_str::<WorkProtocolResponse>(&encoded).unwrap(),
            response
        );
    }

    #[test]
    fn request_payloads_deny_unknown_fields() {
        let value = json!({
            "version": 2,
            "action": "claim",
            "payload": {
                "queue_id": queue_id(),
                "worker_id": "worker-a",
                "mutation_id": mutation_id(),
                "surprise": true
            }
        });

        assert!(serde_json::from_str::<WorkProtocolRequest>(&value.to_string()).is_err());

        let value = json!({
            "version": 2,
            "action": "claim",
            "payload": {
                "queue_id": queue_id(),
                "worker_id": "worker-a",
                "mutation_id": mutation_id()
            },
            "surprise": true
        });
        assert!(serde_json::from_str::<WorkProtocolRequest>(&value.to_string()).is_err());
    }

    #[test]
    fn result_and_reason_bounds_are_enforced_during_deserialization() {
        let oversized = Value::String("x".repeat(super::MAX_RESULT_BYTES as usize));
        assert!(matches!(
            WorkResultBody::new(oversized),
            Err(WorkProtocolValueError::ResultTooLarge { .. })
        ));
        assert!(WorkFailureReason::new("x".repeat(super::MAX_FAILURE_REASON_BYTES + 1)).is_err());
    }

    #[test]
    fn result_body_preserves_the_exact_wire_json_for_its_digest() {
        let source = r#"{"z":1, "a":{"nested":true}}"#;
        let result: WorkResultBody = serde_json::from_str(source).unwrap();

        assert_eq!(result.raw_json(), source);
        assert_eq!(serde_json::to_string(&result).unwrap(), source);
        assert_eq!(result.digest().unwrap(), WorkPayloadDigest::digest(source));
    }

    #[test]
    fn completion_request_with_a_result_body_round_trips() {
        let result: WorkResultBody = serde_json::from_str(r#"{"matches": [ ]}"#).unwrap();
        let request = WorkProtocolRequest::new(WorkAction::Complete(CompleteLeaseRequest {
            lease: ActiveLeaseIdentity {
                queue_id: queue_id(),
                unit_id: WorkUnitId::new("unit-a").unwrap(),
                worker_id: WorkerId::new("worker-a").unwrap(),
                lease_id: LeaseId::from_bytes([1; 16]),
            },
            mutation_id: "01912345-6789-7abc-8def-0123456789ae".parse().unwrap(),
            result_digest: result.digest().unwrap(),
            result: Some(result),
        }));
        let encoded = serde_json::to_vec(&request).unwrap();

        let decoded = serde_json::from_slice::<WorkProtocolRequest>(&encoded).unwrap();

        assert_eq!(decoded, request);
    }

    #[test]
    fn envelope_decoding_keeps_retained_result_bytes_exact() {
        // whitespace and key order are part of the accepted SHA-256 identity
        let body = r#"{"z":1,  "a":[ 2 ]}"#;
        let digest = WorkPayloadDigest::digest(body);
        let envelope = format!(
            r#"{{"version":2,"action":"complete","payload":{{"lease":{{"queue_id":"{queue}","unit_id":"unit-a","worker_id":"worker-a","lease_id":"{lease}"}},"mutation_id":"{mutation}","result_digest":"{digest}","result":{body}}}}}"#,
            queue = queue_id(),
            lease = LeaseId::from_bytes([1; 16]),
            mutation = mutation_id(),
        );

        let decoded = serde_json::from_str::<WorkProtocolRequest>(&envelope).unwrap();
        let WorkAction::Complete(completion) = decoded.action else {
            panic!("complete envelope must decode to a completion action");
        };
        let result = completion.result.expect("completion retains its body");

        assert_eq!(result.raw_json(), body);
        assert_eq!(result.digest().unwrap(), digest);
        assert_eq!(completion.result_digest, digest);
    }

    #[test]
    fn stable_codes_preserve_unknown_future_values() {
        let known: WorkErrorCode = serde_json::from_str(r#""lease_expired""#).unwrap();
        assert_eq!(known, WorkErrorCode::LeaseExpired);

        let unknown: WorkErrorCode = serde_json::from_str(r#""future_code""#).unwrap();
        assert_eq!(unknown.as_str(), "future_code");
        assert_eq!(serde_json::to_string(&unknown).unwrap(), r#""future_code""#);
    }

    #[test]
    fn queue_claim_controls_have_distinct_read_and_mutation_names() {
        let read = WorkAction::QueueClaimControl(QueueClaimControlRequest {
            queue_id: queue_id(),
        });
        assert!(!read.is_mutating());
        assert_eq!(read.name(), "queue_claim_control");

        let mode = QueueClaimModeSetOutcome {
            mutation_id: mutation_id(),
            claim_mode: QueueClaimMode::Paused,
        };
        let response = WorkProtocolResponse::new(WorkResult::QueueClaimModeSet(mode));
        let encoded = serde_json::to_string(&response).unwrap();
        assert!(encoded.starts_with(r#"{"version":3,"result":"queue_claim_mode_set""#));
        assert!(serde_json::from_str::<WorkProtocolResponse>(&encoded).is_ok());

        let control = WorkProtocolResponse::new(WorkResult::QueueClaimControl(QueueClaimControl {
            queue_id: queue_id(),
            claim_mode: QueueClaimMode::Open,
        }));
        assert_eq!(
            serde_json::to_string(&control).unwrap(),
            format!(
                r#"{{"version":3,"result":"queue_claim_control","payload":{{"queue_id":"{}","claim_mode":"open"}}}}"#,
                queue_id()
            )
        );
    }

    #[test]
    fn unit_result_pages_preserve_exact_retained_result_bytes() {
        let body: WorkResultBody = serde_json::from_str(r#"{"z":1, "a":[ 2 ]}"#).unwrap();
        let response = WorkProtocolResponse::new(WorkResult::UnitResults(UnitResultPage {
            queue_id: queue_id(),
            units: vec![
                CompletedUnitResult {
                    unit_id: WorkUnitId::new("unit-a").unwrap(),
                    ordinal: 4,
                    result_digest: body.digest().unwrap(),
                    result: Some(body.clone()),
                },
                CompletedUnitResult {
                    unit_id: WorkUnitId::new("unit-b").unwrap(),
                    ordinal: 8,
                    result_digest: WorkPayloadDigest::digest("digest-only"),
                    result: None,
                },
            ],
            next_after_ordinal: Some(8),
        }));
        let encoded = serde_json::to_string(&response).unwrap();
        assert!(encoded.contains(r#"{"z":1, "a":[ 2 ]}"#));

        let decoded: WorkProtocolResponse = serde_json::from_str(&encoded).unwrap();
        let WorkResult::UnitResults(page) = decoded.result else {
            panic!("response must decode as a unit result page");
        };
        assert_eq!(
            page.units[0].result.as_ref().unwrap().raw_json(),
            body.raw_json()
        );
        assert!(page.units[1].result.is_none());
    }

    #[test]
    fn unit_result_request_enforces_the_record_bound() {
        let request = UnitResultsRequest {
            queue_id: queue_id(),
            after_ordinal: None,
            limit: 0,
        };
        assert!(matches!(
            request.validate(),
            Err(WorkProtocolValueError::InvalidUnitResultLimit { actual: 0 })
        ));

        let request = UnitResultsRequest {
            limit: super::MAX_UNIT_RESULTS + 1,
            ..request
        };
        assert!(matches!(
            request.validate(),
            Err(WorkProtocolValueError::InvalidUnitResultLimit { actual: 257 })
        ));

        let request = UnitResultsRequest {
            limit: super::MAX_UNIT_RESULTS,
            ..request
        };
        assert!(request.validate().is_ok());
        assert_eq!(super::MAX_UNIT_RESULT_PAGE_BYTES, 4 * 1024 * 1024);
    }

    #[test]
    fn unknown_unit_has_a_stable_error_code() {
        let code: WorkErrorCode = serde_json::from_str(r#""unknown_unit""#).unwrap();
        assert_eq!(code, WorkErrorCode::UnknownUnit);
        assert_eq!(serde_json::to_string(&code).unwrap(), r#""unknown_unit""#);
    }

    fn worker_id() -> WorkerId {
        WorkerId::new("worker-a").unwrap()
    }

    fn log_chunk(sequence: u64, text: &str) -> WorkerLogChunk {
        WorkerLogChunk {
            sequence,
            stream: WorkerLogStream::Stdout,
            observed_at_unix_seconds: 1_700_000_000,
            text: text.to_owned(),
        }
    }

    fn telemetry_sample() -> WorkerTelemetrySample {
        WorkerTelemetrySample {
            gpu_name: Some("NVIDIA GeForce RTX 4090".to_owned()),
            gpu_utilization_percent: Some(97),
            gpu_temperature_celsius: Some(69),
            gpu_memory_used_mib: Some(21_800),
            gpu_memory_total_mib: Some(24_564),
            provider_instance_id: Some("12345".to_owned()),
            observed_at_unix_seconds: 1_700_000_000,
        }
    }

    #[test]
    fn publish_worker_observation_round_trips_through_the_envelope() {
        let request = WorkProtocolRequest::new(WorkAction::PublishWorkerObservation(
            PublishWorkerObservationRequest {
                queue_id: queue_id(),
                worker_id: worker_id(),
                mutation_id: mutation_id(),
                telemetry: Some(telemetry_sample()),
                logs: vec![log_chunk(1, "unit 8841 ok"), log_chunk(2, "unit 8842 ok")],
            },
        ));

        let encoded = serde_json::to_string(&request).unwrap();
        assert_eq!(
            serde_json::from_str::<WorkProtocolRequest>(&encoded).unwrap(),
            request
        );
        assert!(request.action.is_mutating());
        assert_eq!(request.action.name(), "publish_worker_observation");
        let WorkAction::PublishWorkerObservation(inner) = request.action else {
            panic!("expected publish observation action");
        };
        assert!(inner.validate().is_ok());
    }

    #[test]
    fn worker_logs_request_is_read_only() {
        let request = WorkAction::WorkerLogs(WorkerLogsRequest {
            queue_id: queue_id(),
            worker_id: worker_id(),
            after_sequence: 0,
            limit: super::MAX_WORKER_LOG_LINES,
        });
        assert!(!request.is_mutating());
        assert_eq!(request.name(), "worker_logs");
    }

    #[test]
    fn observation_rejects_oversized_and_disordered_batches() {
        let base = PublishWorkerObservationRequest {
            queue_id: queue_id(),
            worker_id: worker_id(),
            mutation_id: mutation_id(),
            telemetry: None,
            logs: vec![log_chunk(2, "second"), log_chunk(1, "first")],
        };
        assert!(matches!(
            base.validate(),
            Err(WorkProtocolValueError::NonMonotonicLogSequence)
        ));

        let too_many = PublishWorkerObservationRequest {
            logs: (0..=super::MAX_LOG_CHUNKS_PER_PUSH as u64)
                .map(|sequence| log_chunk(sequence, "line"))
                .collect(),
            ..base.clone()
        };
        assert!(matches!(
            too_many.validate(),
            Err(WorkProtocolValueError::InvalidLogChunkCount { .. })
        ));

        let control_char = PublishWorkerObservationRequest {
            logs: vec![log_chunk(1, "bad\u{1b}[0m line")],
            ..base
        };
        assert!(matches!(
            control_char.validate(),
            Err(WorkProtocolValueError::InvalidLogLine)
        ));
    }

    #[test]
    fn telemetry_sample_rejects_out_of_range_values() {
        let mut sample = telemetry_sample();
        sample.gpu_utilization_percent = Some(120);
        assert!(sample.validate().is_err());

        let mut sample = telemetry_sample();
        sample.gpu_memory_used_mib = Some(30_000);
        sample.gpu_memory_total_mib = Some(24_564);
        assert!(sample.validate().is_err());
    }

    #[test]
    fn worker_logs_request_enforces_a_bounded_limit() {
        let request = WorkerLogsRequest {
            queue_id: queue_id(),
            worker_id: worker_id(),
            after_sequence: 0,
            limit: 0,
        };
        assert!(matches!(
            request.validate(),
            Err(WorkProtocolValueError::InvalidWorkerLogLimit { actual: 0 })
        ));
    }
}
