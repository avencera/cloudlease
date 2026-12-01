//! Validated values for durable leased-work queues

use std::{
    collections::BTreeSet,
    fmt,
    num::{NonZeroU16, NonZeroU32, NonZeroU64},
    str::FromStr,
};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::{Uuid, Variant, Version};

use crate::{
    artifact::{
        ArtifactAccessMode, ArtifactAccessSpec, ArtifactAccessState, ArtifactError,
        ArtifactIssuerId,
    },
    capability::{CapabilityDigest, RequiredCapability, WorkloadCapabilities},
    digest::Sha256Digest,
    hex,
    protocol::WorkProtocolVersion,
    random::{self, RandomError},
};

const MAX_OPAQUE_ID_BYTES: usize = 128;
const MAX_SCHEMA_ID_BYTES: usize = 128;
const MAX_PROGRESS_LABEL_BYTES: usize = 64;
const MAX_WORK_UNITS: usize = 1_000_000;
const MAX_GPU_NAME_BYTES: usize = 128;
const MAX_PROVIDER_INSTANCE_ID_BYTES: usize = 64;
const MIN_GPU_TEMPERATURE_CELSIUS: i16 = -50;
const MAX_GPU_TEMPERATURE_CELSIUS: i16 = 150;

/// The default maximum serialized size for one inline work payload
pub const DEFAULT_PAYLOAD_BYTES: u32 = 1024 * 1024;
/// The hard maximum serialized size for one inline work payload
pub const MAX_PAYLOAD_BYTES: u32 = 1024 * 1024;
/// The default maximum serialized retained result size
pub const DEFAULT_RESULT_BYTES: u32 = 64 * 1024;
/// The hard maximum serialized retained result size
pub const MAX_RESULT_BYTES: u32 = 1024 * 1024;

/// A lowercase hexadecimal SHA-256 request digest
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestDigest(String);

impl RequestDigest {
    /// Encodes raw SHA-256 output into its canonical wire representation
    #[must_use]
    pub fn from_sha256(bytes: [u8; 32]) -> Self {
        Self(hex::encode(&bytes))
    }

    /// Returns the canonical lowercase hexadecimal representation
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

string_value_impls!(RequestDigest, |value: &str| {
    if hex::decode::<32>(value).is_none() {
        return Err(WorkQueueValidationError::InvalidDigest);
    }
    Ok(Self(value.to_owned()))
});

/// A SHA-256 identity for the exact workload revision that runs a queue
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkloadRevision([u8; 32]);

impl WorkloadRevision {
    /// Hashes canonical workload bytes into a revision
    #[must_use]
    pub fn digest(canonical_workload: &[u8]) -> Self {
        Self(Sha256::digest(canonical_workload).into())
    }

    /// Returns the raw SHA-256 bytes
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for WorkloadRevision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        hex::write(formatter, &self.0)
    }
}

impl FromStr for WorkloadRevision {
    type Err = WorkQueueValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self(decode_hex::<32>(value, "workload revision")?))
    }
}

serialize_display_from_str!(WorkloadRevision);

/// An RFC 9562 UUID version 7 queue identifier
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkQueueId(String);

impl WorkQueueId {
    /// Validates a UUID as a canonical RFC 9562 version 7 queue identifier
    pub fn from_uuid(uuid: Uuid) -> Result<Self, WorkQueueValidationError> {
        validate_uuid_v7(uuid, "queue id")?;
        Ok(Self(uuid.to_string()))
    }

    /// Returns the canonical lowercase UUID representation
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the parsed UUID
    #[must_use]
    pub fn as_uuid(&self) -> Uuid {
        Uuid::parse_str(self.as_str()).expect("validated queue UUID remains valid")
    }
}

string_value_impls!(WorkQueueId, |value: &str| {
    let uuid = parse_canonical_uuid(value, "queue id")?;
    Self::from_uuid(uuid)
});

/// A stable bounded identifier for one explicit work unit
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkUnitId(String);

impl WorkUnitId {
    /// Validates an opaque work-unit identifier
    pub fn new(value: impl Into<String>) -> Result<Self, WorkQueueValidationError> {
        Ok(Self(validate_opaque_id("work unit id", value.into())?))
    }

    /// Returns the identifier
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

string_value_impls!(WorkUnitId, |value: &str| Self::new(value));

/// A stable bounded authenticated worker identifier
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkerId(String);

impl WorkerId {
    /// Validates an opaque worker identifier
    pub fn new(value: impl Into<String>) -> Result<Self, WorkQueueValidationError> {
        Ok(Self(validate_opaque_id("worker id", value.into())?))
    }

    /// Returns the identifier
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

string_value_impls!(WorkerId, |value: &str| Self::new(value));

/// An unguessable 128-bit active lease identifier
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LeaseId([u8; 16]);

impl LeaseId {
    /// Generates a lease identifier with 128 bits of platform randomness
    pub fn new() -> Result<Self, RandomError> {
        let mut bytes = [0_u8; 16];
        random::fill(&mut bytes)?;
        Ok(Self(bytes))
    }

    /// Constructs a lease identifier from random bytes
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Returns the random bytes
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl fmt::Display for LeaseId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        hex::write(formatter, &self.0)
    }
}

impl FromStr for LeaseId {
    type Err = WorkQueueValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self(decode_hex::<16>(value, "lease id")?))
    }
}

serialize_display_from_str!(LeaseId);

/// A caller-generated UUIDv7 identity for one protocol mutation
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MutationId(String);

impl MutationId {
    /// Generates a new RFC 9562 UUID version 7 mutation identity
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7().to_string())
    }

    /// Returns the canonical lowercase UUID representation
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for MutationId {
    fn default() -> Self {
        Self::new()
    }
}

string_value_impls!(MutationId, |value: &str| {
    let uuid = parse_canonical_uuid(value, "mutation id")?;
    validate_uuid_v7(uuid, "mutation id")?;
    Ok(Self(value.to_owned()))
});

/// A bounded opaque identifier describing the work payload schema
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PayloadSchemaId(String);

impl PayloadSchemaId {
    /// Validates a payload schema identifier
    pub fn new(value: impl Into<String>) -> Result<Self, WorkQueueValidationError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > MAX_SCHEMA_ID_BYTES
            || value.chars().any(char::is_control)
        {
            return Err(WorkQueueValidationError::InvalidBoundedString {
                field: "payload schema id",
                maximum: MAX_SCHEMA_ID_BYTES,
            });
        }
        Ok(Self(value))
    }

    /// Returns the schema identifier
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

string_value_impls!(PayloadSchemaId, |value: &str| Self::new(value));

/// A bounded human-readable name for one progress unit
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProgressUnitLabel(String);

impl ProgressUnitLabel {
    /// Validates a progress unit label
    pub fn new(value: impl Into<String>) -> Result<Self, WorkQueueValidationError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > MAX_PROGRESS_LABEL_BYTES
            || value.chars().any(char::is_control)
        {
            return Err(WorkQueueValidationError::InvalidBoundedString {
                field: "progress unit label",
                maximum: MAX_PROGRESS_LABEL_BYTES,
            });
        }
        Ok(Self(value))
    }

    /// Returns the unit label
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

string_value_impls!(ProgressUnitLabel, |value: &str| Self::new(value));

/// A lowercase hexadecimal SHA-256 payload, manifest, or result identity
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkPayloadDigest(RequestDigest);

impl WorkPayloadDigest {
    /// Hashes canonical bytes into a work payload digest
    #[must_use]
    pub fn digest(bytes: impl AsRef<[u8]>) -> Self {
        Self(RequestDigest::from_sha256(
            Sha256::digest(bytes.as_ref()).into(),
        ))
    }

    /// Wraps raw SHA-256 output into a work payload digest
    #[must_use]
    pub fn from_sha256(bytes: [u8; 32]) -> Self {
        Self(RequestDigest::from_sha256(bytes))
    }

    /// Returns the canonical lowercase hexadecimal representation
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Returns the shared request digest representation
    #[must_use]
    pub fn as_request_digest(&self) -> &RequestDigest {
        &self.0
    }

    /// Returns the generic SHA-256 representation of this digest
    #[must_use]
    pub fn as_sha256(&self) -> Sha256Digest {
        self.as_str()
            .parse()
            .expect("validated work payload digest remains valid")
    }
}

impl fmt::Display for WorkPayloadDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for WorkPayloadDigest {
    type Err = WorkQueueValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .parse::<RequestDigest>()
            .map(Self)
            .map_err(|_| WorkQueueValidationError::InvalidDigest)
    }
}

serialize_display_from_str!(WorkPayloadDigest);

/// The maximum serialized JSON payload bytes accepted for one inline work payload
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct PayloadSizeLimit(NonZeroU32);

impl PayloadSizeLimit {
    /// Validates a payload size limit against the compiled safety ceiling
    pub fn new(bytes: u32) -> Result<Self, WorkQueueValidationError> {
        bounded_nonzero_u32("maximum payload bytes", bytes, MAX_PAYLOAD_BYTES).map(Self)
    }

    /// Returns the limit in serialized bytes
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

impl Default for PayloadSizeLimit {
    fn default() -> Self {
        Self(NonZeroU32::new(DEFAULT_PAYLOAD_BYTES).expect("default payload limit is nonzero"))
    }
}

impl TryFrom<u32> for PayloadSizeLimit {
    type Error = WorkQueueValidationError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<PayloadSizeLimit> for u32 {
    fn from(value: PayloadSizeLimit) -> Self {
        value.get()
    }
}

/// The maximum serialized JSON result bytes retained for one work unit
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct ResultSizeLimit(NonZeroU32);

impl ResultSizeLimit {
    /// Validates a result size limit against the compiled safety ceiling
    pub fn new(bytes: u32) -> Result<Self, WorkQueueValidationError> {
        bounded_nonzero_u32("maximum result bytes", bytes, MAX_RESULT_BYTES).map(Self)
    }

    /// Returns the limit in serialized bytes
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

impl Default for ResultSizeLimit {
    fn default() -> Self {
        Self(NonZeroU32::new(DEFAULT_RESULT_BYTES).expect("default result limit is nonzero"))
    }
}

impl TryFrom<u32> for ResultSizeLimit {
    type Error = WorkQueueValidationError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<ResultSizeLimit> for u32 {
    fn from(value: ResultSizeLimit) -> Self {
        value.get()
    }
}

/// Lease lifetime in whole seconds
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct LeaseDurationSeconds(NonZeroU32);

impl LeaseDurationSeconds {
    /// The shortest supported lease
    pub const MIN: u32 = 5;
    /// The longest supported lease
    pub const MAX: u32 = 24 * 60 * 60;

    /// Validates a lease lifetime
    pub fn new(seconds: u32) -> Result<Self, WorkQueueValidationError> {
        if !(Self::MIN..=Self::MAX).contains(&seconds) {
            return Err(WorkQueueValidationError::InvalidLeaseDuration {
                minimum: Self::MIN,
                maximum: Self::MAX,
                actual: seconds,
            });
        }
        Ok(Self(
            NonZeroU32::new(seconds).expect("validated lease duration is nonzero"),
        ))
    }

    /// Returns the lifetime in whole seconds
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

impl TryFrom<u32> for LeaseDurationSeconds {
    type Error = WorkQueueValidationError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<LeaseDurationSeconds> for u32 {
    fn from(value: LeaseDurationSeconds) -> Self {
        value.get()
    }
}

/// Queue-level upper bound for simultaneous active leases
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct MaximumActiveLeases(NonZeroU32);

impl MaximumActiveLeases {
    /// The compiled active-lease safety ceiling
    pub const MAX: u32 = 100_000;

    /// Validates an active lease limit
    pub fn new(value: u32) -> Result<Self, WorkQueueValidationError> {
        bounded_nonzero_u32("maximum active leases", value, Self::MAX).map(Self)
    }

    /// Returns the lease count
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

impl TryFrom<u32> for MaximumActiveLeases {
    type Error = WorkQueueValidationError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<MaximumActiveLeases> for u32 {
    fn from(value: MaximumActiveLeases) -> Self {
        value.get()
    }
}

/// Exact policy for retrying a complete work unit after lease loss or failure
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RetryPolicy {
    max_attempts: NonZeroU16,
    retry_worker_failures: bool,
    retry_deadline_exceeded: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetryPolicyWire {
    max_attempts: u16,
    retry_worker_failures: bool,
    retry_deadline_exceeded: bool,
}

impl<'de> Deserialize<'de> for RetryPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = RetryPolicyWire::deserialize(deserializer)?;
        Self::new(
            wire.max_attempts,
            wire.retry_worker_failures,
            wire.retry_deadline_exceeded,
        )
        .map_err(de::Error::custom)
    }
}

impl RetryPolicy {
    /// The compiled attempt-count safety ceiling
    pub const MAX_ATTEMPTS: u16 = 1_000;

    /// Constructs a bounded retry policy
    pub fn new(
        max_attempts: u16,
        retry_worker_failures: bool,
        retry_deadline_exceeded: bool,
    ) -> Result<Self, WorkQueueValidationError> {
        if max_attempts == 0 || max_attempts > Self::MAX_ATTEMPTS {
            return Err(WorkQueueValidationError::InvalidBoundedCount {
                field: "maximum attempts",
                maximum: u64::from(Self::MAX_ATTEMPTS),
                actual: u64::from(max_attempts),
            });
        }
        Ok(Self {
            max_attempts: NonZeroU16::new(max_attempts)
                .expect("validated maximum attempts is nonzero"),
            retry_worker_failures,
            retry_deadline_exceeded,
        })
    }

    /// Returns the maximum number of lease attempts, including the first
    #[must_use]
    pub const fn max_attempts(self) -> u16 {
        self.max_attempts.get()
    }

    /// Returns whether a category is eligible for another attempt
    #[must_use]
    pub const fn retries(self, category: WorkFailureCategory) -> bool {
        match category {
            WorkFailureCategory::WorkerUnavailable | WorkFailureCategory::HandlerFailed => {
                self.retry_worker_failures
            }
            WorkFailureCategory::DeadlineExceeded => self.retry_deadline_exceeded,
            WorkFailureCategory::InvalidPayload
            | WorkFailureCategory::InvalidResult
            | WorkFailureCategory::ApplicationRejected => false,
        }
    }
}

/// Policy for storing optional work result bodies
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResultPolicy {
    /// Persist only the result digest
    DigestOnly,
    /// Persist a JSON result body up to the given serialized byte count
    RetainJson {
        /// Maximum serialized JSON bytes retained per unit
        max_bytes: ResultSizeLimit,
    },
}

/// Durable protocol and artifact-access contract owned by one queue
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueueProtocol {
    /// Leased-work protocol selected when the queue was created
    pub version: WorkProtocolVersion,
    /// Queue-level artifact access policy
    pub artifact_access: ArtifactAccessMode,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueueProtocolWire {
    version: WorkProtocolVersion,
    artifact_access: ArtifactAccessMode,
}

impl<'de> Deserialize<'de> for QueueProtocol {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = QueueProtocolWire::deserialize(deserializer)?;
        Self::new(wire.version, wire.artifact_access).map_err(de::Error::custom)
    }
}

impl QueueProtocol {
    /// Returns the legacy v2 queue contract with artifact access disabled
    #[must_use]
    pub const fn legacy_v2() -> Self {
        Self {
            version: WorkProtocolVersion::LegacyV2,
            artifact_access: ArtifactAccessMode::Disabled,
        }
    }

    /// Returns the v3 queue contract with artifact access disabled
    #[must_use]
    pub const fn v3_disabled() -> Self {
        Self {
            version: WorkProtocolVersion::V3,
            artifact_access: ArtifactAccessMode::Disabled,
        }
    }

    /// Returns the v3 queue contract with one configured artifact issuer
    #[must_use]
    pub const fn v3_issuer(issuer_id: ArtifactIssuerId) -> Self {
        Self {
            version: WorkProtocolVersion::V3,
            artifact_access: ArtifactAccessMode::Issuer { issuer_id },
        }
    }

    /// Constructs and validates a queue protocol contract
    pub fn new(
        version: WorkProtocolVersion,
        artifact_access: ArtifactAccessMode,
    ) -> Result<Self, WorkQueueValidationError> {
        if version.is_legacy_v2() && !artifact_access.is_disabled() {
            return Err(WorkQueueValidationError::ArtifactAccessRequiresV3);
        }
        Ok(Self {
            version,
            artifact_access,
        })
    }

    /// Returns whether this is the legacy v2 contract
    #[must_use]
    pub const fn is_legacy_v2(&self) -> bool {
        self.version.is_legacy_v2()
    }

    /// Returns whether this is the v3 contract
    #[must_use]
    pub const fn is_v3(&self) -> bool {
        matches!(self.version, WorkProtocolVersion::V3)
    }

    /// Returns whether this contract authorizes artifact access
    #[must_use]
    pub const fn artifact_access_enabled(&self) -> bool {
        !self.artifact_access.is_disabled()
    }
}

impl Default for QueueProtocol {
    fn default() -> Self {
        Self::v3_disabled()
    }
}

/// One immutable queue creation request
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueRequest {
    /// Caller-supplied canonical UUIDv7 queue identity
    pub queue_id: WorkQueueId,
    /// Exact workload revision that defines payload and result behavior
    pub workload_revision: WorkloadRevision,
    /// Digest of the ordered work-unit manifest
    pub manifest_digest: WorkPayloadDigest,
    /// Opaque schema identifier shared with the workload
    pub payload_schema: PayloadSchemaId,
    /// Opaque JSON interpreted by the workload and shared by every unit
    pub workload_payload: Value,
    /// SHA-256 of the canonical compact workload payload JSON
    pub workload_payload_digest: WorkPayloadDigest,
    /// Maximum serialized bytes in each inline unit or queue workload payload
    pub max_payload_bytes: PayloadSizeLimit,
    /// Active lease lifetime in whole seconds
    pub lease_duration_seconds: LeaseDurationSeconds,
    /// Attempt and failure retry behavior
    pub retry_policy: RetryPolicy,
    /// Unit used by optional per-unit progress observations
    pub progress_unit: Option<ProgressUnitLabel>,
    /// Result-body retention behavior
    pub result_policy: ResultPolicy,
    /// Absolute queue deadline as Unix time in whole seconds
    pub deadline_unix_seconds: i64,
    /// Initial queue-level active lease limit
    pub max_active_leases: MaximumActiveLeases,
    /// Capability identity a worker must present before it claims work
    ///
    /// Queues created before capability binding existed carry no requirement
    /// and accept any worker, so this field is absent from their stored request
    /// JSON and from the digest that identifies it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_capability: Option<RequiredCapability>,
    /// Protocol and artifact-access contract selected for this queue
    #[serde(
        default = "QueueProtocol::legacy_v2",
        skip_serializing_if = "QueueProtocol::is_legacy_v2"
    )]
    pub protocol: QueueProtocol,
}

/// Computes the canonical SHA-256 identity of a capability document
#[must_use]
pub fn capability_digest(capabilities: &WorkloadCapabilities) -> CapabilityDigest {
    CapabilityDigest::from_sha256(Sha256::digest(capabilities.canonical_bytes()).into())
}

impl QueueRequest {
    /// Validates queue-level invariants that do not require the work manifest
    pub fn validate(&self) -> Result<(), WorkQueueValidationError> {
        validate_payload(
            &self.workload_payload,
            &self.workload_payload_digest,
            self.max_payload_bytes.get(),
        )?;
        if self.deadline_unix_seconds <= 0 {
            return Err(WorkQueueValidationError::InvalidDeadline);
        }
        if let Some(required) = &self.required_capability
            && required.identity.protocol_version != self.protocol.version.as_u16()
        {
            return Err(WorkQueueValidationError::UnsupportedProtocolVersion {
                expected: self.protocol.version.as_u16(),
                actual: required.identity.protocol_version,
            });
        }
        if self.protocol.version == WorkProtocolVersion::LegacyV2
            && !self.protocol.artifact_access.is_disabled()
        {
            return Err(WorkQueueValidationError::ArtifactAccessRequiresV3);
        }
        Ok(())
    }

    /// Computes the canonical SHA-256 identity of this immutable request
    pub fn request_digest(&self) -> Result<RequestDigest, serde_json::Error> {
        Ok(RequestDigest::from_sha256(
            Sha256::digest(serde_json::to_vec(self)?).into(),
        ))
    }

    /// Validates the complete explicit unit manifest against this request
    pub fn validate_units(&self, units: &[WorkUnitSpec]) -> Result<(), WorkQueueValidationError> {
        self.validate()?;
        if units.is_empty() || units.len() > MAX_WORK_UNITS {
            return Err(WorkQueueValidationError::InvalidBoundedCount {
                field: "work units",
                maximum: MAX_WORK_UNITS as u64,
                actual: units.len() as u64,
            });
        }

        let mut identifiers = BTreeSet::new();
        for (expected_ordinal, unit) in units.iter().enumerate() {
            let expected_ordinal = expected_ordinal as u64;
            if unit.ordinal != expected_ordinal {
                return Err(WorkQueueValidationError::NonCanonicalOrdinal {
                    expected: expected_ordinal,
                    actual: unit.ordinal,
                });
            }
            if !identifiers.insert(&unit.unit_id) {
                return Err(WorkQueueValidationError::DuplicateWorkUnit(
                    unit.unit_id.clone(),
                ));
            }
            unit.validate_payload(self.max_payload_bytes)?;
            if self.progress_unit.is_none() && unit.progress_total.is_some() {
                return Err(WorkQueueValidationError::ProgressUnitNotDeclared);
            }
            validate_unit_artifact_access(&self.protocol, self.deadline_unix_seconds, unit)?;
        }

        let actual = Self::manifest_digest(units)
            .map_err(WorkQueueValidationError::ManifestSerialization)?;
        if actual != self.manifest_digest {
            return Err(WorkQueueValidationError::ManifestDigestMismatch {
                expected: self.manifest_digest.clone(),
                actual,
            });
        }
        Ok(())
    }

    /// Computes the digest of the ordered manifest without embedding payload bodies
    pub fn manifest_digest(units: &[WorkUnitSpec]) -> Result<WorkPayloadDigest, serde_json::Error> {
        #[derive(Serialize)]
        struct ManifestEntry<'a> {
            unit_id: &'a WorkUnitId,
            ordinal: u64,
            payload_digest: &'a WorkPayloadDigest,
            progress_total: Option<NonZeroU64>,
            #[serde(skip_serializing_if = "slice_is_empty")]
            artifact_access_specs: &'a [ArtifactAccessSpec],
        }

        let entries: Vec<_> = units
            .iter()
            .map(|unit| ManifestEntry {
                unit_id: &unit.unit_id,
                ordinal: unit.ordinal,
                payload_digest: &unit.payload_digest,
                progress_total: unit.progress_total,
                artifact_access_specs: &unit.artifact_access_specs,
            })
            .collect();
        Ok(WorkPayloadDigest::digest(serde_json::to_vec(&entries)?))
    }
}

fn slice_is_empty<T>(values: &&[T]) -> bool {
    values.is_empty()
}

/// One immutable work-unit definition
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkUnitSpec {
    /// Stable identifier unique within the queue
    pub unit_id: WorkUnitId,
    /// Zero-based position in the submitted manifest
    pub ordinal: u64,
    /// Opaque JSON interpreted only by the workload
    pub payload: Value,
    /// SHA-256 of the canonical compact payload JSON
    pub payload_digest: WorkPayloadDigest,
    /// Optional total number of declared progress units
    pub progress_total: Option<NonZeroU64>,
    /// Ordered exact artifact declarations available to this unit
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_access_specs: Vec<ArtifactAccessSpec>,
}

impl WorkUnitSpec {
    /// Constructs a unit and computes its canonical payload digest
    pub fn new(
        unit_id: WorkUnitId,
        ordinal: u64,
        payload: Value,
        progress_total: Option<NonZeroU64>,
    ) -> Result<Self, serde_json::Error> {
        let payload_digest = Self::digest_payload(&payload)?;
        Ok(Self {
            unit_id,
            ordinal,
            payload,
            payload_digest,
            progress_total,
            artifact_access_specs: Vec::new(),
        })
    }

    /// Constructs a unit with validated artifact access declarations
    pub fn new_with_artifact_access(
        unit_id: WorkUnitId,
        ordinal: u64,
        payload: Value,
        progress_total: Option<NonZeroU64>,
        artifact_access_specs: Vec<ArtifactAccessSpec>,
    ) -> Result<Self, WorkQueueValidationError> {
        validate_artifact_access_specs(&artifact_access_specs)?;
        let payload_digest = Self::digest_payload(&payload)
            .map_err(WorkQueueValidationError::PayloadSerialization)?;
        Ok(Self {
            unit_id,
            ordinal,
            payload,
            payload_digest,
            progress_total,
            artifact_access_specs,
        })
    }

    /// Constructs a unit builder for an explicit artifact-enabled unit
    #[must_use]
    pub fn builder(
        unit_id: WorkUnitId,
        ordinal: u64,
        payload: Value,
        progress_total: Option<NonZeroU64>,
    ) -> WorkUnitSpecBuilder {
        WorkUnitSpecBuilder {
            unit_id,
            ordinal,
            payload,
            progress_total,
            artifact_access_specs: Vec::new(),
        }
    }

    /// Returns the ordered artifact declarations
    #[must_use]
    pub fn artifact_access_specs(&self) -> &[ArtifactAccessSpec] {
        &self.artifact_access_specs
    }

    /// Computes the digest of canonical compact JSON payload bytes
    pub fn digest_payload(payload: &Value) -> Result<WorkPayloadDigest, serde_json::Error> {
        Ok(WorkPayloadDigest::digest(serde_json::to_vec(payload)?))
    }

    /// Validates payload size and identity
    pub fn validate_payload(
        &self,
        limit: PayloadSizeLimit,
    ) -> Result<(), WorkQueueValidationError> {
        validate_payload(&self.payload, &self.payload_digest, limit.get())
    }
}

/// Builder for a work unit with optional artifact access declarations
#[derive(Debug, Clone)]
pub struct WorkUnitSpecBuilder {
    unit_id: WorkUnitId,
    ordinal: u64,
    payload: Value,
    progress_total: Option<NonZeroU64>,
    artifact_access_specs: Vec<ArtifactAccessSpec>,
}

impl WorkUnitSpecBuilder {
    /// Replaces the unit's ordered artifact declarations
    #[must_use]
    pub fn artifact_access_specs(mut self, specs: Vec<ArtifactAccessSpec>) -> Self {
        self.artifact_access_specs = specs;
        self
    }

    /// Builds and validates the work-unit definition
    pub fn build(self) -> Result<WorkUnitSpec, WorkQueueValidationError> {
        WorkUnitSpec::new_with_artifact_access(
            self.unit_id,
            self.ordinal,
            self.payload,
            self.progress_total,
            self.artifact_access_specs,
        )
    }
}

/// Aggregate durable queue lifecycle
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueState {
    /// The queue accepts claims
    Active,
    /// Cancellation is durable while active leases drain
    Cancelling,
    /// Every unit completed successfully
    Completed,
    /// Every unit is terminal and at least one failed
    Failed,
    /// Operator cancellation made every unit terminal
    Cancelled,
    /// The absolute queue deadline made every unit terminal
    DeadlineExceeded,
}

impl QueueState {
    /// Returns whether the aggregate outcome is final
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::DeadlineExceeded
        )
    }
}

/// Durable lifecycle of one independently claimable work unit
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkUnitState {
    /// Eligible for a future claim
    Pending,
    /// Owned by one active lease
    Leased,
    /// Completed with an accepted result digest
    Completed,
    /// Reached a terminal failure
    Failed,
    /// Cancelled by queue intent
    Cancelled,
}

impl WorkUnitState {
    /// Returns whether this unit can no longer change
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Stable worker failure category with defined retry semantics
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkFailureCategory {
    /// The worker or provider stopped before completion
    WorkerUnavailable,
    /// The application handler exited unsuccessfully
    HandlerFailed,
    /// The application exceeded its lease-safe deadline
    DeadlineExceeded,
    /// The worker cannot interpret the assigned payload
    InvalidPayload,
    /// The worker produced a malformed result
    InvalidResult,
    /// The application rejected the work as permanently invalid
    ApplicationRejected,
}

/// A finite nonnegative progress rate measured in units per second
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct WorkRate(f64);

impl WorkRate {
    /// Validates a rate in progress units per second
    pub fn new(units_per_second: f64) -> Result<Self, WorkQueueValidationError> {
        if !units_per_second.is_finite() || units_per_second < 0.0 {
            return Err(WorkQueueValidationError::InvalidRate);
        }
        Ok(Self(units_per_second))
    }

    /// Returns progress units per second
    #[must_use]
    pub const fn units_per_second(self) -> f64 {
        self.0
    }
}

impl TryFrom<f64> for WorkRate {
    type Error = WorkQueueValidationError;

    fn try_from(value: f64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<WorkRate> for f64 {
    fn from(value: WorkRate) -> Self {
        value.units_per_second()
    }
}

/// Latest monotonic observation for one active lease
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct WorkProgress {
    completed_units: u64,
    total_units: Option<NonZeroU64>,
    rate: Option<WorkRate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkProgressWire {
    completed_units: u64,
    total_units: Option<NonZeroU64>,
    rate: Option<WorkRate>,
}

impl<'de> Deserialize<'de> for WorkProgress {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = WorkProgressWire::deserialize(deserializer)?;
        Self::new(wire.completed_units, wire.total_units, wire.rate).map_err(de::Error::custom)
    }
}

impl WorkProgress {
    /// Constructs a validated progress observation
    pub fn new(
        completed_units: u64,
        total_units: Option<NonZeroU64>,
        rate: Option<WorkRate>,
    ) -> Result<Self, WorkQueueValidationError> {
        if total_units.is_some_and(|total| completed_units > total.get()) {
            return Err(WorkQueueValidationError::ProgressExceedsTotal);
        }
        Ok(Self {
            completed_units,
            total_units,
            rate,
        })
    }

    /// Returns completed progress units
    #[must_use]
    pub const fn completed_units(self) -> u64 {
        self.completed_units
    }

    /// Returns total progress units when the unit declares a total
    #[must_use]
    pub const fn total_units(self) -> Option<NonZeroU64> {
        self.total_units
    }

    /// Returns the latest observed rate
    #[must_use]
    pub const fn rate(self) -> Option<WorkRate> {
        self.rate
    }

    /// Validates that this observation does not move an active lease backwards
    pub fn validate_monotonic_after(self, previous: Self) -> Result<(), WorkQueueValidationError> {
        if self.completed_units < previous.completed_units
            || self.total_units != previous.total_units
        {
            return Err(WorkQueueValidationError::ProgressMovedBackwards);
        }
        Ok(())
    }
}

/// Complete lease-bound work assignment returned to one worker
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkAssignment {
    /// Owning queue
    pub queue_id: WorkQueueId,
    /// Assigned unit
    pub unit_id: WorkUnitId,
    /// Opaque JSON interpreted by the workload and shared by every unit
    pub workload_payload: Value,
    /// Expected canonical workload payload digest
    pub workload_payload_digest: WorkPayloadDigest,
    /// Opaque workload payload
    pub payload: Value,
    /// Expected canonical payload digest
    pub payload_digest: WorkPayloadDigest,
    /// Optional total number of declared progress units
    pub progress_total: Option<NonZeroU64>,
    /// Manifest ordinal
    pub ordinal: u64,
    /// Unguessable authority for active-lease mutations
    pub lease_id: LeaseId,
    /// One-based attempt number
    pub attempt: NonZeroU16,
    /// Lease issue time as Unix time in whole seconds
    pub issued_at_unix_seconds: i64,
    /// Lease expiry time as Unix time in whole seconds
    pub expires_at_unix_seconds: i64,
    /// Queue-authorized artifact access state for this assignment
    #[serde(default, skip_serializing_if = "ArtifactAccessState::is_disabled")]
    pub artifact_access: ArtifactAccessState,
}

impl WorkAssignment {
    /// Returns the queue-authorized artifact access state
    #[must_use]
    pub const fn artifact_access_state(&self) -> &ArtifactAccessState {
        &self.artifact_access
    }

    /// Validates the lease window and canonical payload identity
    pub fn validate(&self) -> Result<(), WorkQueueValidationError> {
        if self.issued_at_unix_seconds <= 0
            || self.expires_at_unix_seconds <= self.issued_at_unix_seconds
        {
            return Err(WorkQueueValidationError::InvalidLeaseWindow);
        }
        validate_payload(
            &self.workload_payload,
            &self.workload_payload_digest,
            MAX_PAYLOAD_BYTES,
        )?;
        validate_payload(&self.payload, &self.payload_digest, MAX_PAYLOAD_BYTES)?;
        self.artifact_access
            .validate()
            .map_err(WorkQueueValidationError::ArtifactAccess)?;
        Ok(())
    }
}

fn validate_artifact_access_specs(
    specs: &[ArtifactAccessSpec],
) -> Result<(), WorkQueueValidationError> {
    if specs.len() > crate::MAX_ARTIFACT_ACCESS_SPECS {
        return Err(WorkQueueValidationError::TooManyArtifactAccessSpecs {
            maximum: crate::MAX_ARTIFACT_ACCESS_SPECS,
            actual: specs.len(),
        });
    }
    for (index, spec) in specs.iter().enumerate() {
        if specs[..index].iter().any(|previous| {
            previous.location() == spec.location() && previous.operation() == spec.operation()
        }) {
            return Err(WorkQueueValidationError::DuplicateArtifactAccessSpec);
        }
        if spec.not_after_unix_seconds() <= 0 {
            return Err(WorkQueueValidationError::InvalidArtifactAccessExpiry);
        }
    }
    Ok(())
}

fn validate_unit_artifact_access(
    protocol: &QueueProtocol,
    deadline_unix_seconds: i64,
    unit: &WorkUnitSpec,
) -> Result<(), WorkQueueValidationError> {
    validate_artifact_access_specs(&unit.artifact_access_specs)?;
    if unit.artifact_access_specs.is_empty() {
        return Ok(());
    }
    if protocol.version.is_legacy_v2() || protocol.artifact_access.is_disabled() {
        return Err(WorkQueueValidationError::ArtifactAccessDisabled);
    }
    if unit
        .artifact_access_specs
        .iter()
        .any(|spec| spec.not_after_unix_seconds() > deadline_unix_seconds)
    {
        return Err(WorkQueueValidationError::ArtifactAccessAfterQueueDeadline);
    }
    Ok(())
}

fn validate_payload(
    payload: &Value,
    expected_digest: &WorkPayloadDigest,
    maximum: u32,
) -> Result<(), WorkQueueValidationError> {
    let encoded =
        serde_json::to_vec(payload).map_err(WorkQueueValidationError::PayloadSerialization)?;
    if encoded.len() > maximum as usize {
        return Err(WorkQueueValidationError::PayloadTooLarge {
            maximum,
            actual: encoded.len(),
        });
    }
    let actual = WorkPayloadDigest::digest(encoded);
    if actual != *expected_digest {
        return Err(WorkQueueValidationError::PayloadDigestMismatch {
            expected: expected_digest.clone(),
            actual,
        });
    }
    Ok(())
}

/// Aggregate count and fresh-rate queue view
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueSummary {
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
    /// Number of attempts beyond each unit's first attempt
    pub reschedule_count: u64,
    /// Total leases issued
    pub attempt_count: u64,
    /// Workers with a fresh observation
    pub active_workers: u32,
    /// Workers whose latest observation is stale
    pub stale_workers: u32,
    /// Sum of fresh worker rates
    pub aggregate_rate: Option<WorkRate>,
    /// Estimated remaining whole seconds when rate semantics are available
    pub eta_seconds: Option<u64>,
}

/// Freshness state of a registered worker
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    /// The latest heartbeat or lease observation is fresh
    Active,
    /// The latest observation exceeded the service freshness threshold
    Stale,
}

/// Origin stream for one worker log line
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerLogStream {
    /// Standard output captured from the workload
    Stdout,
    /// Standard error captured from the workload
    Stderr,
    /// Runtime lifecycle line generated by the worker itself
    System,
}

/// Latest bounded hardware and provider observation for one worker
///
/// Every field is optional so a worker without a GPU, or one that cannot read a
/// provider identity, still reports a valid sample.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerTelemetrySample {
    /// Accelerator model name, when a GPU is present
    pub gpu_name: Option<String>,
    /// Accelerator utilization percentage from 0 to 100
    pub gpu_utilization_percent: Option<u8>,
    /// Accelerator temperature in whole degrees Celsius
    pub gpu_temperature_celsius: Option<i16>,
    /// Used accelerator memory in mebibytes
    pub gpu_memory_used_mib: Option<u32>,
    /// Total accelerator memory in mebibytes
    pub gpu_memory_total_mib: Option<u32>,
    /// Self-reported provider instance identity, such as a Vast.ai instance id
    pub provider_instance_id: Option<String>,
    /// Sample time as Unix time in whole seconds
    pub observed_at_unix_seconds: i64,
}

impl WorkerTelemetrySample {
    /// Validates every present field against its compiled bound
    pub fn validate(&self) -> Result<(), WorkQueueValidationError> {
        if let Some(name) = &self.gpu_name
            && (name.is_empty()
                || name.len() > MAX_GPU_NAME_BYTES
                || name.chars().any(char::is_control))
        {
            return Err(WorkQueueValidationError::InvalidBoundedString {
                field: "gpu_name",
                maximum: MAX_GPU_NAME_BYTES,
            });
        }
        if self
            .gpu_utilization_percent
            .is_some_and(|value| value > 100)
        {
            return Err(WorkQueueValidationError::InvalidTelemetryValue {
                field: "gpu_utilization_percent",
            });
        }
        if self.gpu_temperature_celsius.is_some_and(|value| {
            !(MIN_GPU_TEMPERATURE_CELSIUS..=MAX_GPU_TEMPERATURE_CELSIUS).contains(&value)
        }) {
            return Err(WorkQueueValidationError::InvalidTelemetryValue {
                field: "gpu_temperature_celsius",
            });
        }
        if let (Some(used), Some(total)) = (self.gpu_memory_used_mib, self.gpu_memory_total_mib)
            && used > total
        {
            return Err(WorkQueueValidationError::InvalidTelemetryValue {
                field: "gpu_memory_used_mib",
            });
        }
        if let Some(instance_id) = &self.provider_instance_id {
            let valid = !instance_id.is_empty()
                && instance_id.len() <= MAX_PROVIDER_INSTANCE_ID_BYTES
                && instance_id
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic() || byte == b' ');
            if !valid {
                return Err(WorkQueueValidationError::InvalidBoundedString {
                    field: "provider_instance_id",
                    maximum: MAX_PROVIDER_INSTANCE_ID_BYTES,
                });
            }
        }
        Ok(())
    }
}

/// Latest bounded observation for one registered worker
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSummary {
    /// Worker identity
    pub worker_id: WorkerId,
    /// Observation freshness
    pub state: WorkerState,
    /// Latest observation time as Unix time in whole seconds
    pub last_seen_unix_seconds: i64,
    /// Unit held by the worker, when any
    pub active_unit_id: Option<WorkUnitId>,
    /// Active lease held by the worker, when any
    pub active_lease_id: Option<LeaseId>,
    /// Latest active-lease progress
    pub progress: Option<WorkProgress>,
    /// Latest hardware and provider telemetry, when the worker has reported any
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<WorkerTelemetrySample>,
    /// Leases this worker ended in terminal failure
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed_attempts: u64,
    /// Leases this worker ended in retryable failure
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retryable_failed_attempts: u64,
    /// Leases the service reaped from this worker after expiry
    #[serde(default, skip_serializing_if = "is_zero")]
    pub expired_attempts: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// A leased-work value violates a durable domain invariant
#[derive(Debug, Error)]
pub enum WorkQueueValidationError {
    /// A UUID value is not valid syntax
    #[error("invalid {field} UUID: {source}")]
    InvalidUuid {
        /// Domain field being parsed
        field: &'static str,
        /// UUID parser failure
        #[source]
        source: uuid::Error,
    },
    /// A UUID is not in its one canonical representation
    #[error("{field} must use the canonical lowercase UUID representation")]
    NonCanonicalUuid {
        /// Domain field being parsed
        field: &'static str,
    },
    /// A UUID is not RFC UUID version 7
    #[error("{field} must be an RFC 9562 UUID version 7")]
    UuidNotVersionSeven {
        /// Domain field being parsed
        field: &'static str,
    },
    /// A UUID does not use the RFC variant
    #[error("{field} must use the RFC 9562 UUID variant")]
    UuidNotRfcVariant {
        /// Domain field being parsed
        field: &'static str,
    },
    /// An opaque identifier is empty, too long, or contains control characters
    #[error("{field} must contain 1 to {maximum} bytes without control characters")]
    InvalidBoundedString {
        /// Invalid domain field
        field: &'static str,
        /// Maximum UTF-8 byte count
        maximum: usize,
    },
    /// A hexadecimal identity has the wrong syntax or length
    #[error("{field} must contain exactly {digits} lowercase hexadecimal digits")]
    InvalidHex {
        /// Invalid domain field
        field: &'static str,
        /// Required hexadecimal digit count
        digits: usize,
    },
    /// A SHA-256 digest has invalid syntax
    #[error("work payload digest must contain 64 lowercase hexadecimal digits")]
    InvalidDigest,
    /// A bounded nonzero count is outside its supported range
    #[error("{field} must be between 1 and {maximum}, got {actual}")]
    InvalidBoundedCount {
        /// Invalid domain field
        field: &'static str,
        /// Compiled safety ceiling
        maximum: u64,
        /// Supplied value
        actual: u64,
    },
    /// A lease lifetime is outside its supported range
    #[error("lease duration must be between {minimum} and {maximum} seconds, got {actual}")]
    InvalidLeaseDuration {
        /// Shortest supported lease in seconds
        minimum: u32,
        /// Longest supported lease in seconds
        maximum: u32,
        /// Supplied seconds
        actual: u32,
    },
    /// An assignment lease does not have a positive increasing time window
    #[error("work assignment lease must have positive issue time before expiry time")]
    InvalidLeaseWindow,
    /// An absolute deadline is not a positive Unix timestamp
    #[error("queue deadline must be a positive Unix timestamp in seconds")]
    InvalidDeadline,
    /// A required capability targets a protocol version other than the current version
    #[error(
        "required capability uses worker protocol version {actual}; this service supports version {expected}"
    )]
    UnsupportedProtocolVersion {
        /// Protocol version supported by this service
        expected: u16,
        /// Protocol version bound by the queue
        actual: u16,
    },
    /// A manifest ordinal is not its canonical zero-based position
    #[error("manifest ordinal must be {expected}, got {actual}")]
    NonCanonicalOrdinal {
        /// Expected zero-based ordinal
        expected: u64,
        /// Supplied ordinal
        actual: u64,
    },
    /// A manifest repeats a work-unit identifier
    #[error("work unit id `{0}` appears more than once")]
    DuplicateWorkUnit(WorkUnitId),
    /// Unit progress was supplied without queue-level unit semantics
    #[error("work-unit progress total requires a queue progress unit")]
    ProgressUnitNotDeclared,
    /// A manifest digest does not match its ordered units
    #[error("manifest digest mismatch: expected {expected}, got {actual}")]
    ManifestDigestMismatch {
        /// Digest declared by the queue request
        expected: WorkPayloadDigest,
        /// Digest computed from the manifest
        actual: WorkPayloadDigest,
    },
    /// A payload cannot be serialized to canonical JSON
    #[error("failed to serialize work manifest: {0}")]
    ManifestSerialization(#[source] serde_json::Error),
    /// A queue protocol attempts to enable artifact access under v2
    #[error("artifact access requires queue protocol version 3")]
    ArtifactAccessRequiresV3,
    /// A unit declares artifact access for a queue that has it disabled
    #[error("work unit declares artifact access but the queue does not authorize it")]
    ArtifactAccessDisabled,
    /// A unit repeats one artifact location and operation pair
    #[error("work unit declares a duplicate artifact location and operation")]
    DuplicateArtifactAccessSpec,
    /// A unit declares more artifact access specifications than the compiled bound
    #[error("work unit declares {actual} artifact access specifications; maximum is {maximum}")]
    TooManyArtifactAccessSpecs {
        /// Maximum specifications in one unit
        maximum: usize,
        /// Supplied specification count
        actual: usize,
    },
    /// A unit declaration has no positive absolute expiry
    #[error("artifact access expiry must be a positive Unix timestamp")]
    InvalidArtifactAccessExpiry,
    /// An artifact declaration outlives its queue
    #[error("artifact access expiry must not exceed the queue deadline")]
    ArtifactAccessAfterQueueDeadline,
    /// An artifact access state is malformed
    #[error("invalid artifact access state: {0}")]
    ArtifactAccess(#[source] ArtifactError),
    /// A payload cannot be serialized to canonical JSON
    #[error("failed to serialize work payload: {0}")]
    PayloadSerialization(#[source] serde_json::Error),
    /// A serialized payload exceeds its queue policy
    #[error("work payload is {actual} bytes; maximum is {maximum} bytes")]
    PayloadTooLarge {
        /// Maximum serialized bytes
        maximum: u32,
        /// Actual serialized bytes
        actual: usize,
    },
    /// A payload body does not match its declared digest
    #[error("payload digest mismatch: expected {expected}, got {actual}")]
    PayloadDigestMismatch {
        /// Digest declared by the payload owner
        expected: WorkPayloadDigest,
        /// Digest computed from the payload
        actual: WorkPayloadDigest,
    },
    /// A progress rate is negative, infinite, or NaN
    #[error("work rate must be finite and nonnegative")]
    InvalidRate,
    /// Completed progress is greater than the declared total
    #[error("completed progress units cannot exceed total progress units")]
    ProgressExceedsTotal,
    /// A new progress observation is lower or changes the total
    #[error("progress cannot move backwards or change its declared total within one lease")]
    ProgressMovedBackwards,
    /// A telemetry value is outside its compiled range
    #[error("telemetry field {field} is outside its permitted range")]
    InvalidTelemetryValue {
        /// Telemetry field that violated its bound
        field: &'static str,
    },
}

fn validate_opaque_id(
    field: &'static str,
    value: String,
) -> Result<String, WorkQueueValidationError> {
    if value.is_empty() || value.len() > MAX_OPAQUE_ID_BYTES || value.chars().any(char::is_control)
    {
        return Err(WorkQueueValidationError::InvalidBoundedString {
            field,
            maximum: MAX_OPAQUE_ID_BYTES,
        });
    }
    Ok(value)
}

fn parse_canonical_uuid(
    value: &str,
    field: &'static str,
) -> Result<Uuid, WorkQueueValidationError> {
    let uuid = Uuid::parse_str(value)
        .map_err(|source| WorkQueueValidationError::InvalidUuid { field, source })?;
    if uuid.to_string() != value {
        return Err(WorkQueueValidationError::NonCanonicalUuid { field });
    }
    Ok(uuid)
}

fn validate_uuid_v7(uuid: Uuid, field: &'static str) -> Result<(), WorkQueueValidationError> {
    if uuid.get_version() != Some(Version::SortRand) {
        return Err(WorkQueueValidationError::UuidNotVersionSeven { field });
    }
    if uuid.get_variant() != Variant::RFC4122 {
        return Err(WorkQueueValidationError::UuidNotRfcVariant { field });
    }
    Ok(())
}

fn bounded_nonzero_u32(
    field: &'static str,
    value: u32,
    maximum: u32,
) -> Result<NonZeroU32, WorkQueueValidationError> {
    if value == 0 || value > maximum {
        return Err(WorkQueueValidationError::InvalidBoundedCount {
            field,
            maximum: u64::from(maximum),
            actual: u64::from(value),
        });
    }
    Ok(NonZeroU32::new(value).expect("validated bounded count is nonzero"))
}

fn decode_hex<const N: usize>(
    value: &str,
    field: &'static str,
) -> Result<[u8; N], WorkQueueValidationError> {
    hex::decode::<N>(value).ok_or(WorkQueueValidationError::InvalidHex {
        field,
        digits: N * 2,
    })
}

macro_rules! string_value_impls {
    ($type:ty, $parse:expr) => {
        impl fmt::Display for $type {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl FromStr for $type {
            type Err = WorkQueueValidationError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                ($parse)(value)
            }
        }

        impl Serialize for $type {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $type {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                String::deserialize(deserializer)?
                    .parse()
                    .map_err(de::Error::custom)
            }
        }
    };
}

macro_rules! serialize_display_from_str {
    ($type:ty) => {
        impl Serialize for $type {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(&self.to_string())
            }
        }

        impl<'de> Deserialize<'de> for $type {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                String::deserialize(deserializer)?
                    .parse()
                    .map_err(de::Error::custom)
            }
        }
    };
}

use serialize_display_from_str;
use string_value_impls;

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU16, NonZeroU64};

    use serde::Serialize;
    use serde_json::json;
    use uuid::{Uuid, Variant, Version};

    use super::{
        LeaseId, MutationId, PayloadSchemaId, PayloadSizeLimit, ProgressUnitLabel, QueueProtocol,
        QueueRequest, ResultPolicy, RetryPolicy, WorkAssignment, WorkPayloadDigest, WorkProgress,
        WorkQueueId, WorkQueueValidationError, WorkRate, WorkUnitId, WorkUnitSpec, WorkerId,
        WorkerSummary, WorkerTelemetrySample, WorkloadRevision, capability_digest,
    };
    use crate::{
        ArtifactAccessOperation, ArtifactAccessSpec, ArtifactAccessState, ArtifactIssuerId,
        ArtifactLocation,
        capability::{
            CancellationSupport, ProtocolVersions, RequiredCapability, ResumeSupport,
            SchemaVersion, SchemaVersions, WorkloadCapabilities, WorkloadFamily,
        },
        domain::MaximumActiveLeases,
    };

    #[test]
    fn worker_summary_parses_without_the_observability_fields() {
        // an older control plane omits telemetry and per-worker counts entirely
        let legacy = json!({
            "worker_id": "worker-a",
            "state": "active",
            "last_seen_unix_seconds": 1_700_000_000_i64,
            "active_unit_id": null,
            "active_lease_id": null,
            "progress": null,
        });
        let summary: WorkerSummary = serde_json::from_value(legacy).unwrap();
        assert!(summary.telemetry.is_none());
        assert_eq!(summary.failed_attempts, 0);
        assert_eq!(summary.retryable_failed_attempts, 0);
        assert_eq!(summary.expired_attempts, 0);
    }

    #[test]
    fn telemetry_sample_accepts_a_gpu_free_worker() {
        let sample = WorkerTelemetrySample {
            gpu_name: None,
            gpu_utilization_percent: None,
            gpu_temperature_celsius: None,
            gpu_memory_used_mib: None,
            gpu_memory_total_mib: None,
            provider_instance_id: Some("C.12345".to_owned()),
            observed_at_unix_seconds: 1_700_000_000,
        };
        assert!(sample.validate().is_ok());
    }

    fn units() -> Vec<WorkUnitSpec> {
        vec![
            WorkUnitSpec::new(
                WorkUnitId::new("first").unwrap(),
                0,
                json!({"range": [0, 10]}),
                NonZeroU64::new(10),
            )
            .unwrap(),
            WorkUnitSpec::new(
                WorkUnitId::new("second").unwrap(),
                1,
                json!({"range": [10, 20]}),
                NonZeroU64::new(10),
            )
            .unwrap(),
        ]
    }

    fn queue_request(units: &[WorkUnitSpec]) -> QueueRequest {
        let workload_payload = json!({"campaign": "example"});
        QueueRequest {
            queue_id: "01912345-6789-7abc-8def-0123456789ab".parse().unwrap(),
            workload_revision: WorkloadRevision::digest(b"worker"),
            manifest_digest: QueueRequest::manifest_digest(units).unwrap(),
            payload_schema: PayloadSchemaId::new("example/range-v1").unwrap(),
            workload_payload_digest: WorkUnitSpec::digest_payload(&workload_payload).unwrap(),
            workload_payload,
            max_payload_bytes: PayloadSizeLimit::default(),
            lease_duration_seconds: 60_u32.try_into().unwrap(),
            retry_policy: RetryPolicy::new(3, true, true).unwrap(),
            progress_unit: Some(ProgressUnitLabel::new("items").unwrap()),
            result_policy: ResultPolicy::DigestOnly,
            deadline_unix_seconds: 2_000_000_000,
            max_active_leases: MaximumActiveLeases::new(8).unwrap(),
            required_capability: None,
            protocol: QueueProtocol::legacy_v2(),
        }
    }

    fn capabilities() -> WorkloadCapabilities {
        WorkloadCapabilities {
            protocol_versions: ProtocolVersions::new(vec![2]).unwrap(),
            workload_family: WorkloadFamily::new("example").unwrap(),
            request_schemas: SchemaVersions::new(vec![SchemaVersion::new(1).unwrap()]).unwrap(),
            result_schemas: SchemaVersions::new(vec![SchemaVersion::new(1).unwrap()]).unwrap(),
            proof_schemas: SchemaVersions::new(vec![SchemaVersion::new(1).unwrap()]).unwrap(),
            max_payload_bytes: 65_536.try_into().unwrap(),
            max_result_bytes: 65_536.try_into().unwrap(),
            progress: None,
            cancellation: CancellationSupport::Cooperative,
            resume: ResumeSupport::UnitBoundary,
        }
    }

    #[test]
    fn identifiers_use_bounded_canonical_wire_values() {
        let queue = "01912345-6789-7abc-8def-0123456789ab"
            .parse::<WorkQueueId>()
            .unwrap();
        assert_eq!(queue.as_uuid().get_version(), Some(Version::SortRand));
        assert_eq!(queue.as_uuid().get_variant(), Variant::RFC4122);
        assert_eq!(queue.to_string().parse::<WorkQueueId>().unwrap(), queue);
        assert!(
            "01912345-6789-7ABC-8DEF-0123456789AB"
                .parse::<WorkQueueId>()
                .is_err()
        );

        let mutation = "01912345-6789-7abc-8def-0123456789ac"
            .parse::<MutationId>()
            .unwrap();
        assert_eq!(
            mutation.to_string().parse::<MutationId>().unwrap(),
            mutation
        );
        assert!(WorkUnitId::new("").is_err());
        assert!(WorkerId::new("x".repeat(129)).is_err());
    }

    #[test]
    fn lease_ids_are_random_128_bit_canonical_hex() {
        let first = LeaseId::new().unwrap();
        let second = LeaseId::new().unwrap();

        assert_ne!(first, second);
        assert_eq!(first.to_string().len(), 32);
        assert_eq!(first.to_string().parse::<LeaseId>().unwrap(), first);
        assert!("AA".repeat(16).parse::<LeaseId>().is_err());
    }

    #[test]
    fn queue_validation_binds_order_identity_payload_and_progress() {
        let units = units();
        let request = queue_request(&units);
        assert!(request.validate_units(&units).is_ok());

        let mut reordered = units.clone();
        reordered.swap(0, 1);
        assert!(matches!(
            request.validate_units(&reordered),
            Err(WorkQueueValidationError::NonCanonicalOrdinal { .. })
        ));

        let mut changed = units.clone();
        changed[0].payload = json!({"range": [0, 11]});
        assert!(matches!(
            request.validate_units(&changed),
            Err(WorkQueueValidationError::PayloadDigestMismatch { .. })
        ));

        let mut changed = request.clone();
        changed.workload_payload = json!({"campaign": "changed"});
        assert!(matches!(
            changed.validate_units(&units),
            Err(WorkQueueValidationError::PayloadDigestMismatch { .. })
        ));
    }

    #[test]
    fn legacy_manifest_bytes_and_request_bytes_omit_new_fields() {
        let units = units();
        let request = queue_request(&units);
        let encoded = serde_json::to_string(&request).unwrap();
        assert!(!encoded.contains("protocol"));
        assert!(
            !serde_json::to_string(&units[0])
                .unwrap()
                .contains("artifact_access_specs")
        );

        #[derive(Serialize)]
        struct LegacyEntry<'a> {
            unit_id: &'a WorkUnitId,
            ordinal: u64,
            payload_digest: &'a WorkPayloadDigest,
            progress_total: Option<NonZeroU64>,
        }
        let legacy_entries: Vec<_> = units
            .iter()
            .map(|unit| LegacyEntry {
                unit_id: &unit.unit_id,
                ordinal: unit.ordinal,
                payload_digest: &unit.payload_digest,
                progress_total: unit.progress_total,
            })
            .collect();
        assert_eq!(
            QueueRequest::manifest_digest(&units).unwrap(),
            WorkPayloadDigest::digest(serde_json::to_vec(&legacy_entries).unwrap())
        );
    }

    #[test]
    fn v3_artifact_access_is_digest_bound_and_deadline_checked() {
        let location = ArtifactLocation::new("s3://bucket/model.bin").unwrap();
        let spec = ArtifactAccessSpec::new(location, ArtifactAccessOperation::Read, 1_900_000_000)
            .unwrap();
        let unit = WorkUnitSpec::new_with_artifact_access(
            WorkUnitId::new("artifact").unwrap(),
            0,
            json!({"model": "candidate"}),
            None,
            vec![spec.clone()],
        )
        .unwrap();
        let issuer = ArtifactIssuerId::new("validation-artifacts").unwrap();
        let mut request = queue_request(std::slice::from_ref(&unit));
        request.protocol = QueueProtocol::v3_issuer(issuer);
        request.manifest_digest =
            QueueRequest::manifest_digest(std::slice::from_ref(&unit)).unwrap();
        assert!(request.validate_units(std::slice::from_ref(&unit)).is_ok());

        let mut changed = unit.clone();
        changed.artifact_access_specs[0] = ArtifactAccessSpec::new(
            changed.artifact_access_specs[0].location().clone(),
            changed.artifact_access_specs[0].operation(),
            1_900_000_001,
        )
        .unwrap();
        assert_ne!(
            QueueRequest::manifest_digest(&[unit]).unwrap(),
            QueueRequest::manifest_digest(&[changed]).unwrap()
        );

        let late = ArtifactAccessSpec::new(
            ArtifactLocation::new("s3://bucket/late.bin").unwrap(),
            ArtifactAccessOperation::Read,
            request.deadline_unix_seconds + 1,
        )
        .unwrap();
        let late_unit = WorkUnitSpec::new_with_artifact_access(
            WorkUnitId::new("late").unwrap(),
            0,
            json!({"model": "late"}),
            None,
            vec![late],
        )
        .unwrap();
        let mut late_request = request;
        late_request.manifest_digest =
            QueueRequest::manifest_digest(std::slice::from_ref(&late_unit)).unwrap();
        assert!(matches!(
            late_request.validate_units(&[late_unit]),
            Err(WorkQueueValidationError::ArtifactAccessAfterQueueDeadline)
        ));
    }

    #[test]
    fn v2_and_disabled_v3_reject_artifact_declarations() {
        let spec = ArtifactAccessSpec::new(
            ArtifactLocation::new("s3://bucket/model.bin").unwrap(),
            ArtifactAccessOperation::Read,
            1_900_000_000,
        )
        .unwrap();
        let unit = WorkUnitSpec::new_with_artifact_access(
            WorkUnitId::new("artifact").unwrap(),
            0,
            json!({"model": "candidate"}),
            None,
            vec![spec],
        )
        .unwrap();
        let mut legacy = queue_request(std::slice::from_ref(&unit));
        legacy.manifest_digest =
            QueueRequest::manifest_digest(std::slice::from_ref(&unit)).unwrap();
        assert!(matches!(
            legacy.validate_units(std::slice::from_ref(&unit)),
            Err(WorkQueueValidationError::ArtifactAccessDisabled)
        ));

        let mut disabled = legacy;
        disabled.protocol = QueueProtocol::v3_disabled();
        assert!(matches!(
            disabled.validate_units(&[unit]),
            Err(WorkQueueValidationError::ArtifactAccessDisabled)
        ));
    }

    #[test]
    fn artifact_access_identity_rejects_expiry_only_duplicates() {
        let specs = vec![
            ArtifactAccessSpec::new(
                ArtifactLocation::new("s3://bucket/model.bin").unwrap(),
                ArtifactAccessOperation::Read,
                1_900_000_000,
            )
            .unwrap(),
            ArtifactAccessSpec::new(
                ArtifactLocation::new("s3://bucket/model.bin").unwrap(),
                ArtifactAccessOperation::Read,
                1_900_000_001,
            )
            .unwrap(),
        ];
        assert!(matches!(
            WorkUnitSpec::new_with_artifact_access(
                WorkUnitId::new("duplicate").unwrap(),
                0,
                json!({"model": "candidate"}),
                None,
                specs,
            ),
            Err(WorkQueueValidationError::DuplicateArtifactAccessSpec)
        ));
    }

    #[test]
    fn issuer_queue_policy_allows_units_without_artifact_specs() {
        let units = units();
        let mut request = queue_request(&units);
        request.protocol =
            QueueProtocol::v3_issuer(ArtifactIssuerId::new("validation-artifacts").unwrap());
        assert!(request.validate_units(&units).is_ok());
    }

    #[test]
    fn request_digest_is_stable_and_changes_with_policy() {
        let units = units();
        let mut request = queue_request(&units);
        let original = request.request_digest().unwrap();
        assert_eq!(original, request.request_digest().unwrap());

        request.retry_policy = RetryPolicy::new(4, true, true).unwrap();
        assert_ne!(original, request.request_digest().unwrap());

        request.workload_payload = json!({"campaign": "changed"});
        assert_ne!(original, request.request_digest().unwrap());
    }

    #[test]
    fn stored_queue_json_without_a_capability_keeps_its_identity() {
        let units = units();
        let request = queue_request(&units);

        // a queue stored before capability binding existed has no such field
        let stored = serde_json::to_value(&request).unwrap();
        assert!(stored.get("required_capability").is_none());

        let legacy = r#"{
            "queue_id": "01912345-6789-7abc-8def-0123456789ab",
            "workload_revision": "5eba1d4de2b1f5b9ab5da4bbb42e2c6f1c2cbbfe8e0a04a3b0f5a2cbf0e1a2b3",
            "manifest_digest": "3f2f4d0e1c8a7b6d5e4f3a2b1c0d9e8f7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d",
            "payload_schema": "example/range-v1",
            "workload_payload": {"campaign":"example"},
            "workload_payload_digest": "2f80f56b368b88ab532b351fd22f3a90ba41140344c7b68dd353c06bf9d7cf74",
            "max_payload_bytes": 65536,
            "lease_duration_seconds": 60,
            "retry_policy": {
                "max_attempts": 3,
                "retry_worker_failures": true,
                "retry_deadline_exceeded": true
            },
            "progress_unit": "items",
            "result_policy": {"mode": "digest_only"},
            "deadline_unix_seconds": 2000000000,
            "max_active_leases": 8
        }"#;
        let restored = serde_json::from_str::<QueueRequest>(legacy).unwrap();
        assert_eq!(restored.required_capability, None);

        // an unbound queue serializes and identifies exactly as it did before
        let capabilities = capabilities();
        let bound = QueueRequest {
            required_capability: Some(RequiredCapability {
                capability_digest: capability_digest(&capabilities),
                identity: capabilities.negotiate(2).unwrap(),
            }),
            ..request.clone()
        };
        assert_ne!(
            request.request_digest().unwrap(),
            bound.request_digest().unwrap()
        );
        assert_eq!(
            serde_json::from_str::<QueueRequest>(&serde_json::to_string(&bound).unwrap()).unwrap(),
            bound
        );
    }

    #[test]
    fn payload_and_result_limits_enforce_compiled_ceilings() {
        assert!(PayloadSizeLimit::new(0).is_err());
        assert!(PayloadSizeLimit::new(super::MAX_PAYLOAD_BYTES).is_ok());
        assert!(PayloadSizeLimit::new(super::MAX_PAYLOAD_BYTES + 1).is_err());
        assert!(super::ResultSizeLimit::new(super::MAX_RESULT_BYTES + 1).is_err());
    }

    #[test]
    fn progress_is_bounded_and_monotonic_within_one_lease() {
        let total = NonZeroU64::new(100);
        let first = WorkProgress::new(10, total, Some(WorkRate::new(2.5).unwrap())).unwrap();
        let next = WorkProgress::new(20, total, Some(WorkRate::new(3.0).unwrap())).unwrap();

        assert!(next.validate_monotonic_after(first).is_ok());
        assert!(matches!(
            first.validate_monotonic_after(next),
            Err(WorkQueueValidationError::ProgressMovedBackwards)
        ));
        assert!(WorkProgress::new(101, total, None).is_err());
        assert!(WorkRate::new(f64::NAN).is_err());
    }

    #[test]
    fn typed_values_reject_unknown_json_fields() {
        let json = r#"{"max_attempts":3,"retry_worker_failures":true,"retry_deadline_exceeded":true,"surprise":1}"#;
        assert!(serde_json::from_str::<RetryPolicy>(json).is_err());

        let too_many_attempts = format!(
            r#"{{"max_attempts":{},"retry_worker_failures":true,"retry_deadline_exceeded":true}}"#,
            RetryPolicy::MAX_ATTEMPTS + 1
        );
        assert!(serde_json::from_str::<RetryPolicy>(&too_many_attempts).is_err());

        let impossible_progress = r#"{"completed_units":11,"total_units":10,"rate":null}"#;
        assert!(serde_json::from_str::<WorkProgress>(impossible_progress).is_err());
    }

    #[test]
    fn uuid_validation_rejects_non_v7_values() {
        assert!(matches!(
            WorkQueueId::from_uuid(Uuid::nil()),
            Err(WorkQueueValidationError::UuidNotVersionSeven { .. })
        ));
    }

    #[test]
    fn digest_wrapper_matches_sha256_and_round_trips() {
        let digest = WorkPayloadDigest::digest(b"payload");
        assert_eq!(digest.as_str().len(), 64);
        assert_eq!(
            digest.to_string().parse::<WorkPayloadDigest>().unwrap(),
            digest
        );
    }

    #[test]
    fn workload_revisions_use_canonical_lowercase_hex() {
        let revision = WorkloadRevision::digest(b"worker");
        assert_eq!(revision.to_string().len(), 64);
        assert_eq!(
            revision.to_string().parse::<WorkloadRevision>().unwrap(),
            revision
        );
        assert!(
            revision
                .to_string()
                .to_uppercase()
                .parse::<WorkloadRevision>()
                .is_err()
        );
        assert_eq!(
            serde_json::to_string(&revision).unwrap(),
            format!("\"{revision}\"")
        );
    }

    #[test]
    fn assignments_bind_payloads_to_valid_lease_windows() {
        let workload_payload = json!({"campaign": "example"});
        let payload = json!({"range": [0, 10]});
        let mut assignment = WorkAssignment {
            queue_id: "01912345-6789-7abc-8def-0123456789ab".parse().unwrap(),
            unit_id: WorkUnitId::new("first").unwrap(),
            workload_payload_digest: WorkUnitSpec::digest_payload(&workload_payload).unwrap(),
            workload_payload,
            payload_digest: WorkUnitSpec::digest_payload(&payload).unwrap(),
            payload,
            progress_total: NonZeroU64::new(10),
            ordinal: 0,
            lease_id: LeaseId::from_bytes([1; 16]),
            attempt: NonZeroU16::new(1).unwrap(),
            issued_at_unix_seconds: 100,
            expires_at_unix_seconds: 160,
            artifact_access: ArtifactAccessState::disabled(),
        };
        assert!(assignment.validate().is_ok());

        assignment.payload = json!({"range": [0, 11]});
        assert!(matches!(
            assignment.validate(),
            Err(WorkQueueValidationError::PayloadDigestMismatch { .. })
        ));

        assignment.payload = json!({"range": [0, 10]});
        assignment.workload_payload = json!({"campaign": "changed"});
        assert!(matches!(
            assignment.validate(),
            Err(WorkQueueValidationError::PayloadDigestMismatch { .. })
        ));
    }
}
