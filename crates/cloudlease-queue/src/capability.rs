//! Versioned application capability document and its pre-claim handshake
//!
//! A workload publishes a bounded [`WorkloadCapabilities`] document that
//! reports which transport protocol, workload family, and schema versions it
//! implements. [`WorkloadCapabilities::canonical_bytes`] encodes that document
//! in one fixed byte form so any language can reproduce its SHA-256 identity
//! and lets the service that binds a queue compute the digest from those bytes
//!
//! # Canonical encoding
//!
//! The canonical form is compact UTF-8 JSON with no insignificant whitespace
//! and these exact rules:
//!
//! - object keys appear once, in ascending byte order;
//! - version arrays appear in ascending numeric order without duplicates;
//! - integers use plain decimal digits with no sign, exponent, or leading zero;
//! - strings hold label or enumeration values only, so no escape sequence and
//!   no non-ASCII byte can appear;
//! - an absent progress declaration encodes as `null`
//!
//! One document therefore has exactly one byte representation:
//!
//! ```text
//! {"cancellation":"cooperative","max_payload_bytes":65536,"max_result_bytes":1048576,
//! "progress":{"kind":"bounded_counter","unit":"candidates"},"proof_schemas":[1],
//! "protocol_versions":[2],"request_schemas":[2],"result_schemas":[1],
//! "resume":"unit_boundary","workload_family":"recoverme"}
//! ```
//!
//! (shown wrapped; the real encoding contains no newline)
//!
//! # Wire versioning
//!
//! The handshake fixes the workload family and schema identity before a worker
//! claims work
//!
//! Assignments and completions do not repeat that identity, so the transport
//! stays at its negotiated protocol version. Adding schema identity to each
//! work assignment requires a new protocol version

use std::{fmt, num::NonZeroU32, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use thiserror::Error;

use crate::{
    digest::Sha256Digest,
    domain::{MAX_PAYLOAD_BYTES, MAX_RESULT_BYTES, WorkQueueId, WorkerId},
    protocol::{
        CURRENT_WORK_PROTOCOL_VERSION, WorkErrorCode, WorkProtocolError, WorkProtocolVersion,
    },
};

/// The maximum UTF-8 bytes in a capability label
pub const MAX_CAPABILITY_LABEL_BYTES: usize = 64;
/// The maximum number of versions declared in one capability list
pub const MAX_DECLARED_VERSIONS: usize = 16;

/// A bounded lowercase name for one application workload family
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkloadFamily(String);

impl WorkloadFamily {
    /// Validates a workload family name
    pub fn new(value: impl Into<String>) -> Result<Self, CapabilityError> {
        Ok(Self(validate_label("workload_family", value.into())?))
    }

    /// Returns the family name
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

label_value_impls!(WorkloadFamily, |value: &str| Self::new(value));

/// A bounded lowercase name for the unit counted by progress observations
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProgressUnitName(String);

impl ProgressUnitName {
    /// Validates a progress unit name
    pub fn new(value: impl Into<String>) -> Result<Self, CapabilityError> {
        Ok(Self(validate_label("progress unit", value.into())?))
    }

    /// Returns the unit name
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

label_value_impls!(ProgressUnitName, |value: &str| Self::new(value));

/// A nonzero application schema version
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct SchemaVersion(NonZeroU32);

impl SchemaVersion {
    /// Validates a nonzero schema version
    pub fn new(version: u32) -> Result<Self, CapabilityError> {
        NonZeroU32::new(version)
            .map(Self)
            .ok_or(CapabilityError::InvalidSchemaVersion)
    }

    /// Returns the version number
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

impl fmt::Display for SchemaVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0.get())
    }
}

impl TryFrom<u32> for SchemaVersion {
    type Error = CapabilityError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<SchemaVersion> for u32 {
    fn from(value: SchemaVersion) -> Self {
        value.get()
    }
}

/// A bounded ascending set of supported worker transport protocol versions
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ProtocolVersions(Vec<u16>);

impl ProtocolVersions {
    /// Validates a nonempty bounded set and stores it in ascending order
    pub fn new(mut versions: Vec<u16>) -> Result<Self, CapabilityError> {
        sort_unique("protocol_versions", &mut versions)?;
        Ok(Self(versions))
    }

    /// Returns the declared versions in ascending order
    #[must_use]
    pub fn as_slice(&self) -> &[u16] {
        &self.0
    }

    /// Returns whether the document declares one transport version
    #[must_use]
    pub fn supports(&self, version: u16) -> bool {
        self.0.contains(&version)
    }
}

impl<'de> Deserialize<'de> for ProtocolVersions {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::new(Vec::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

/// A bounded ascending set of supported application schema versions
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct SchemaVersions(Vec<SchemaVersion>);

impl SchemaVersions {
    /// Validates a nonempty bounded set and stores it in ascending order
    pub fn new(mut versions: Vec<SchemaVersion>) -> Result<Self, CapabilityError> {
        sort_unique("schema versions", &mut versions)?;
        Ok(Self(versions))
    }

    /// Returns the declared versions in ascending order
    #[must_use]
    pub fn as_slice(&self) -> &[SchemaVersion] {
        &self.0
    }

    /// Returns whether the document declares one schema version
    #[must_use]
    pub fn supports(&self, version: SchemaVersion) -> bool {
        self.0.contains(&version)
    }

    /// Returns the highest declared version
    #[must_use]
    pub fn highest(&self) -> SchemaVersion {
        *self
            .0
            .last()
            .expect("a validated schema version set is nonempty")
    }
}

impl<'de> Deserialize<'de> for SchemaVersions {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::new(Vec::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

/// The maximum serialized payload bytes one worker accepts
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct PayloadCapacity(NonZeroU32);

impl PayloadCapacity {
    /// Validates a payload capacity against the compiled protocol ceiling
    pub fn new(bytes: u32) -> Result<Self, CapabilityError> {
        bounded_capacity("max_payload_bytes", bytes, MAX_PAYLOAD_BYTES).map(Self)
    }

    /// Returns the capacity in serialized bytes
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

impl TryFrom<u32> for PayloadCapacity {
    type Error = CapabilityError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<PayloadCapacity> for u32 {
    fn from(value: PayloadCapacity) -> Self {
        value.get()
    }
}

/// The maximum serialized result bytes one worker produces
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct ResultCapacity(NonZeroU32);

impl ResultCapacity {
    /// Validates a result capacity against the compiled protocol ceiling
    pub fn new(bytes: u32) -> Result<Self, CapabilityError> {
        bounded_capacity("max_result_bytes", bytes, MAX_RESULT_BYTES).map(Self)
    }

    /// Returns the capacity in serialized bytes
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

impl TryFrom<u32> for ResultCapacity {
    type Error = CapabilityError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<ResultCapacity> for u32 {
    fn from(value: ResultCapacity) -> Self {
        value.get()
    }
}

/// Progress semantics the application reports during one lease
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressKind {
    /// Completed units advance towards a total declared by each work unit
    BoundedCounter,
    /// Completed units advance without a declared total
    UnboundedCounter,
}

impl ProgressKind {
    /// Returns the stable wire label
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BoundedCounter => "bounded_counter",
            Self::UnboundedCounter => "unbounded_counter",
        }
    }
}

/// The progress declaration of one capability document
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgressCapability {
    /// Counter semantics reported during a lease
    pub kind: ProgressKind,
    /// Name of the counted unit
    pub unit: ProgressUnitName,
}

/// How an application stops in-flight work when a queue is cancelled
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellationSupport {
    /// The application cannot stop before the unit finishes
    None,
    /// The application observes a cancellation signal and stops
    Cooperative,
    /// The supervisor terminates the process group
    Forced,
}

impl CancellationSupport {
    /// Returns the stable wire label
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Cooperative => "cooperative",
            Self::Forced => "forced",
        }
    }
}

/// How much completed work survives a lost lease
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumeSupport {
    /// A new attempt repeats the complete unit
    None,
    /// A new attempt restarts at the unit boundary
    UnitBoundary,
    /// A new attempt restarts at the last application checkpoint
    Checkpoint,
}

impl ResumeSupport {
    /// Returns the stable wire label
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::UnitBoundary => "unit_boundary",
            Self::Checkpoint => "checkpoint",
        }
    }
}

/// The bounded capability document published by one workload image
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadCapabilities {
    /// Worker transport protocol versions the image implements
    pub protocol_versions: ProtocolVersions,
    /// Application workload family
    pub workload_family: WorkloadFamily,
    /// Request schema versions the image accepts
    pub request_schemas: SchemaVersions,
    /// Result schema versions the image produces
    pub result_schemas: SchemaVersions,
    /// Completion-proof schema versions the image produces
    pub proof_schemas: SchemaVersions,
    /// Largest serialized payload the image accepts
    pub max_payload_bytes: PayloadCapacity,
    /// Largest serialized result the image produces
    pub max_result_bytes: ResultCapacity,
    /// Progress semantics, when the image reports progress
    pub progress: Option<ProgressCapability>,
    /// Cancellation behavior
    pub cancellation: CancellationSupport,
    /// Attempt-resume behavior
    pub resume: ResumeSupport,
}

impl WorkloadCapabilities {
    /// Encodes this document in its one canonical byte form
    ///
    /// Every protocol implementation must reproduce these bytes because a
    /// capability-bound queue compares their SHA-256 digest
    #[must_use]
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut encoded = String::new();
        encoded.push_str("{\"cancellation\":");
        push_string(&mut encoded, self.cancellation.as_str());
        encoded.push_str(",\"max_payload_bytes\":");
        encoded.push_str(&self.max_payload_bytes.get().to_string());
        encoded.push_str(",\"max_result_bytes\":");
        encoded.push_str(&self.max_result_bytes.get().to_string());
        encoded.push_str(",\"progress\":");
        match &self.progress {
            Some(progress) => {
                encoded.push_str("{\"kind\":");
                push_string(&mut encoded, progress.kind.as_str());
                encoded.push_str(",\"unit\":");
                push_string(&mut encoded, progress.unit.as_str());
                encoded.push('}');
            }
            None => encoded.push_str("null"),
        }
        encoded.push_str(",\"proof_schemas\":");
        push_array(&mut encoded, self.proof_schemas.as_slice());
        encoded.push_str(",\"protocol_versions\":");
        push_array(&mut encoded, self.protocol_versions.as_slice());
        encoded.push_str(",\"request_schemas\":");
        push_array(&mut encoded, self.request_schemas.as_slice());
        encoded.push_str(",\"result_schemas\":");
        push_array(&mut encoded, self.result_schemas.as_slice());
        encoded.push_str(",\"resume\":");
        push_string(&mut encoded, self.resume.as_str());
        encoded.push_str(",\"workload_family\":");
        push_string(&mut encoded, self.workload_family.as_str());
        encoded.push('}');
        encoded.into_bytes()
    }

    /// Selects the highest workload identity supported for one transport version
    pub fn negotiate(&self, protocol_version: u16) -> Result<WorkloadIdentity, CapabilityError> {
        if !self.protocol_versions.supports(protocol_version) {
            return Err(CapabilityError::UnsupportedProtocolVersion {
                required: protocol_version,
            });
        }
        Ok(WorkloadIdentity {
            protocol_version,
            workload_family: self.workload_family.clone(),
            request_schema: self.request_schemas.highest(),
            result_schema: self.result_schemas.highest(),
            proof_schema: self.proof_schemas.highest(),
        })
    }

    /// Selects the highest workload identity for a typed transport version
    pub fn negotiate_version(
        &self,
        protocol_version: WorkProtocolVersion,
    ) -> Result<WorkloadIdentity, CapabilityError> {
        self.negotiate(protocol_version.as_u16())
    }

    /// Validates that the image accepts payloads and results of a queue's size
    pub fn accepts_sizes(
        &self,
        max_payload_bytes: u32,
        max_result_bytes: u32,
    ) -> Result<(), CapabilityError> {
        if self.max_payload_bytes.get() < max_payload_bytes {
            return Err(CapabilityError::PayloadCapacityTooSmall {
                required: max_payload_bytes,
                declared: self.max_payload_bytes.get(),
            });
        }
        if self.max_result_bytes.get() < max_result_bytes {
            return Err(CapabilityError::ResultCapacityTooSmall {
                required: max_result_bytes,
                declared: self.max_result_bytes.get(),
            });
        }
        Ok(())
    }
}

/// The exact contract identity one queue's payloads were built for
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadIdentity {
    /// Worker transport protocol version
    pub protocol_version: u16,
    /// Application workload family
    pub workload_family: WorkloadFamily,
    /// Request schema version carried by every payload
    pub request_schema: SchemaVersion,
    /// Result schema version expected from every completion
    pub result_schema: SchemaVersion,
    /// Completion-proof schema version expected from every completion
    pub proof_schema: SchemaVersion,
}

impl WorkloadIdentity {
    /// Returns the typed transport protocol version
    pub fn protocol(&self) -> Result<WorkProtocolVersion, CapabilityError> {
        WorkProtocolVersion::try_from(self.protocol_version).map_err(|_| {
            CapabilityError::UnsupportedProtocolVersion {
                required: self.protocol_version,
            }
        })
    }

    /// Validates that a capability document supports this exact identity
    pub fn accept(&self, capabilities: &WorkloadCapabilities) -> Result<(), CapabilityError> {
        if !capabilities
            .protocol_versions
            .supports(self.protocol_version)
        {
            return Err(CapabilityError::UnsupportedProtocolVersion {
                required: self.protocol_version,
            });
        }
        if capabilities.workload_family != self.workload_family {
            return Err(CapabilityError::WorkloadFamilyMismatch {
                required: self.workload_family.clone(),
                declared: capabilities.workload_family.clone(),
            });
        }
        for (field, required, declared) in [
            (
                "request_schemas",
                self.request_schema,
                &capabilities.request_schemas,
            ),
            (
                "result_schemas",
                self.result_schema,
                &capabilities.result_schemas,
            ),
            (
                "proof_schemas",
                self.proof_schema,
                &capabilities.proof_schemas,
            ),
        ] {
            if !declared.supports(required) {
                return Err(CapabilityError::UnsupportedSchema { field, required });
            }
        }
        Ok(())
    }
}

/// The canonical SHA-256 identity of one capability document
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CapabilityDigest(Sha256Digest);

impl CapabilityDigest {
    /// Wraps raw SHA-256 output over canonical capability bytes
    #[must_use]
    pub fn from_sha256(bytes: [u8; 32]) -> Self {
        Self(Sha256Digest::from_bytes(bytes))
    }

    /// Returns the canonical lowercase hexadecimal representation
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Returns the shared SHA-256 digest value
    #[must_use]
    pub const fn as_sha256(&self) -> &Sha256Digest {
        &self.0
    }
}

label_value_impls!(CapabilityDigest, |value: &str| value
    .parse::<Sha256Digest>()
    .map(Self)
    .map_err(|_| CapabilityError::InvalidDigest));

/// The capability identity one queue requires before a worker claims work
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequiredCapability {
    /// Canonical digest of the one accepted capability document
    pub capability_digest: CapabilityDigest,
    /// Contract identity the queue's payloads were built for
    pub identity: WorkloadIdentity,
}

impl RequiredCapability {
    /// Validates a presented document against the bound digest and identity
    ///
    /// The caller computes `presented_digest` from the presented document's
    /// canonical bytes
    pub fn verify(
        &self,
        presented_digest: &CapabilityDigest,
        capabilities: &WorkloadCapabilities,
    ) -> Result<(), CapabilityError> {
        if presented_digest != &self.capability_digest {
            return Err(CapabilityError::DigestMismatch {
                expected: self.capability_digest.clone(),
                actual: presented_digest.clone(),
            });
        }
        self.identity.accept(capabilities)
    }
}

/// The contract identity a service accepted for one worker
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptedCapability {
    /// Negotiated worker transport protocol version
    pub protocol_version: u16,
    /// Accepted application workload family
    pub workload_family: WorkloadFamily,
    /// Accepted request schema version
    pub request_schema: SchemaVersion,
    /// Accepted result schema version
    pub result_schema: SchemaVersion,
    /// Accepted completion-proof schema version
    pub proof_schema: SchemaVersion,
    /// Digest the service computed from the presented document
    pub capability_digest: CapabilityDigest,
    /// Whether the queue binds this exact capability identity
    pub capability_bound: bool,
}

impl AcceptedCapability {
    /// Builds the accepted identity returned by a successful handshake
    #[must_use]
    pub fn new(
        identity: WorkloadIdentity,
        capability_digest: CapabilityDigest,
        capability_bound: bool,
    ) -> Self {
        Self {
            protocol_version: identity.protocol_version,
            workload_family: identity.workload_family,
            request_schema: identity.request_schema,
            result_schema: identity.result_schema,
            proof_schema: identity.proof_schema,
            capability_digest,
            capability_bound,
        }
    }
}

/// A worker's capability declaration, sent before it claims any work
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkHandshakeRequest {
    /// Worker transport protocol major version
    pub version: WorkProtocolVersion,
    /// Queue protected by the HTTP credential
    pub queue_id: WorkQueueId,
    /// Stable worker identity
    pub worker_id: WorkerId,
    /// Capability document published by the worker image
    pub capabilities: WorkloadCapabilities,
}

impl WorkHandshakeRequest {
    /// Constructs a handshake using the current protocol version
    #[must_use]
    pub const fn new(
        queue_id: WorkQueueId,
        worker_id: WorkerId,
        capabilities: WorkloadCapabilities,
    ) -> Self {
        Self {
            version: CURRENT_WORK_PROTOCOL_VERSION,
            queue_id,
            worker_id,
            capabilities,
        }
    }

    /// Constructs a handshake for an explicit protocol version
    #[must_use]
    pub const fn for_version(
        version: WorkProtocolVersion,
        queue_id: WorkQueueId,
        worker_id: WorkerId,
        capabilities: WorkloadCapabilities,
    ) -> Self {
        Self {
            version,
            queue_id,
            worker_id,
            capabilities,
        }
    }
}

/// A versioned handshake response envelope
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkHandshakeResponse {
    /// Worker transport protocol major version
    pub version: WorkProtocolVersion,
    /// Accepted identity or structured rejection
    #[serde(flatten)]
    pub result: WorkHandshakeResult,
}

impl WorkHandshakeResponse {
    /// Constructs an envelope using the current protocol version
    #[must_use]
    pub const fn new(result: WorkHandshakeResult) -> Self {
        Self {
            version: CURRENT_WORK_PROTOCOL_VERSION,
            result,
        }
    }

    /// Constructs a handshake response for an explicit protocol version
    #[must_use]
    pub const fn for_version(version: WorkProtocolVersion, result: WorkHandshakeResult) -> Self {
        Self { version, result }
    }
}

/// Accepted and rejected handshake results
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", content = "payload", rename_all = "snake_case")]
pub enum WorkHandshakeResult {
    /// The service accepted this exact contract identity
    Accepted(AcceptedCapability),
    /// The service rejected the presented capability document
    Error(WorkProtocolError),
}

/// A capability value or negotiation violates its contract
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CapabilityError {
    /// A label is empty, too long, or uses characters outside the label syntax
    #[error(
        "{field} must contain 1 to {MAX_CAPABILITY_LABEL_BYTES} bytes of lowercase letters, digits, and `-._/`"
    )]
    InvalidLabel {
        /// Invalid capability field
        field: &'static str,
    },
    /// A schema version is zero
    #[error("schema version must be greater than zero")]
    InvalidSchemaVersion,
    /// A version list is empty or exceeds its compiled bound
    #[error("{field} declares {actual} versions; expected 1 to {MAX_DECLARED_VERSIONS}")]
    InvalidVersionSet {
        /// Invalid capability field
        field: &'static str,
        /// Declared version count
        actual: usize,
    },
    /// A version list declares one version more than once
    #[error("{field} declares a duplicate version")]
    DuplicateVersion {
        /// Invalid capability field
        field: &'static str,
    },
    /// A declared capacity is zero or exceeds the compiled protocol ceiling
    #[error("{field} must be between 1 and {maximum}, got {actual}")]
    InvalidCapacity {
        /// Invalid capability field
        field: &'static str,
        /// Compiled protocol ceiling in bytes
        maximum: u32,
        /// Declared bytes
        actual: u32,
    },
    /// A capability digest has invalid syntax
    #[error("capability digest must contain 64 lowercase hexadecimal digits")]
    InvalidDigest,
    /// The presented document has another canonical identity
    #[error("capability digest mismatch: queue requires {expected}, worker presented {actual}")]
    DigestMismatch {
        /// Digest bound by the queue
        expected: CapabilityDigest,
        /// Digest computed from the presented document
        actual: CapabilityDigest,
    },
    /// The document does not implement the required transport version
    #[error("worker does not implement worker protocol version {required}")]
    UnsupportedProtocolVersion {
        /// Version required by the queue
        required: u16,
    },
    /// The document declares another workload family
    #[error("queue requires workload family `{required}`, worker declares `{declared}`")]
    WorkloadFamilyMismatch {
        /// Family required by the queue
        required: WorkloadFamily,
        /// Family declared by the worker
        declared: WorkloadFamily,
    },
    /// The document does not declare a required schema version
    #[error("worker {field} do not include required version {required}")]
    UnsupportedSchema {
        /// Capability field missing the version
        field: &'static str,
        /// Version required by the queue
        required: SchemaVersion,
    },
    /// The document accepts smaller payloads than the queue produces
    #[error("queue payloads reach {required} bytes; worker accepts {declared} bytes")]
    PayloadCapacityTooSmall {
        /// Queue payload limit in bytes
        required: u32,
        /// Worker payload capacity in bytes
        declared: u32,
    },
    /// The document produces smaller results than the queue retains
    #[error("queue retains {required} result bytes; worker produces {declared} bytes")]
    ResultCapacityTooSmall {
        /// Queue result limit in bytes
        required: u32,
        /// Worker result capacity in bytes
        declared: u32,
    },
}

impl CapabilityError {
    /// Returns the stable wire code a service reports for this rejection
    #[must_use]
    pub const fn error_code(&self) -> WorkErrorCode {
        match self {
            Self::DigestMismatch { .. } => WorkErrorCode::CapabilityMismatch,
            _ => WorkErrorCode::CapabilityUnsupported,
        }
    }
}

fn validate_label(field: &'static str, value: String) -> Result<String, CapabilityError> {
    let valid_syntax = !value.is_empty()
        && value.len() <= MAX_CAPABILITY_LABEL_BYTES
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-._/".contains(&byte)
        })
        && value
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
    if !valid_syntax {
        return Err(CapabilityError::InvalidLabel { field });
    }
    Ok(value)
}

fn sort_unique<T: Ord>(field: &'static str, values: &mut [T]) -> Result<(), CapabilityError> {
    if values.is_empty() || values.len() > MAX_DECLARED_VERSIONS {
        return Err(CapabilityError::InvalidVersionSet {
            field,
            actual: values.len(),
        });
    }
    values.sort_unstable();
    if values.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(CapabilityError::DuplicateVersion { field });
    }
    Ok(())
}

fn bounded_capacity(
    field: &'static str,
    value: u32,
    maximum: u32,
) -> Result<NonZeroU32, CapabilityError> {
    NonZeroU32::new(value)
        .filter(|bytes| bytes.get() <= maximum)
        .ok_or(CapabilityError::InvalidCapacity {
            field,
            maximum,
            actual: value,
        })
}

fn push_string(encoded: &mut String, value: &str) {
    // label and enumeration syntax exclude every character JSON must escape
    encoded.push('"');
    encoded.push_str(value);
    encoded.push('"');
}

fn push_array<T: fmt::Display>(encoded: &mut String, values: &[T]) {
    encoded.push('[');
    for (position, value) in values.iter().enumerate() {
        if position > 0 {
            encoded.push(',');
        }
        encoded.push_str(&value.to_string());
    }
    encoded.push(']');
}

macro_rules! label_value_impls {
    ($type:ty, $parse:expr) => {
        impl fmt::Display for $type {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl FromStr for $type {
            type Err = CapabilityError;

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

use label_value_impls;

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sha2::{Digest, Sha256};

    use super::{
        CancellationSupport, CapabilityDigest, CapabilityError, ProgressCapability, ProgressKind,
        ProgressUnitName, ProtocolVersions, RequiredCapability, ResumeSupport, SchemaVersion,
        SchemaVersions, WorkloadCapabilities, WorkloadFamily, WorkloadIdentity,
    };
    use crate::protocol::WorkErrorCode;

    const GOLDEN_CANONICAL: &str = concat!(
        r#"{"cancellation":"cooperative","max_payload_bytes":65536,"max_result_bytes":1048576,"#,
        r#""progress":{"kind":"bounded_counter","unit":"candidates"},"proof_schemas":[1],"#,
        r#""protocol_versions":[2],"request_schemas":[2],"result_schemas":[1],"#,
        r#""resume":"unit_boundary","workload_family":"recoverme"}"#
    );
    const GOLDEN_DIGEST: &str = "d8dff1cc4f930ff252676f62f66b879c10f3b3507bd89ae3cde5276730c95db0";

    const GOLDEN_MINIMAL: &str = concat!(
        r#"{"cancellation":"none","max_payload_bytes":1,"max_result_bytes":1,"progress":null,"#,
        r#""proof_schemas":[1],"protocol_versions":[2],"request_schemas":[1],"result_schemas":[1],"#,
        r#""resume":"none","workload_family":"a"}"#
    );

    fn schemas(versions: &[u32]) -> SchemaVersions {
        SchemaVersions::new(
            versions
                .iter()
                .map(|version| SchemaVersion::new(*version).unwrap())
                .collect(),
        )
        .unwrap()
    }

    fn example() -> WorkloadCapabilities {
        WorkloadCapabilities {
            protocol_versions: ProtocolVersions::new(vec![2]).unwrap(),
            workload_family: WorkloadFamily::new("recoverme").unwrap(),
            request_schemas: schemas(&[2]),
            result_schemas: schemas(&[1]),
            proof_schemas: schemas(&[1]),
            max_payload_bytes: 65_536.try_into().unwrap(),
            max_result_bytes: 1_048_576.try_into().unwrap(),
            progress: Some(ProgressCapability {
                kind: ProgressKind::BoundedCounter,
                unit: ProgressUnitName::new("candidates").unwrap(),
            }),
            cancellation: CancellationSupport::Cooperative,
            resume: ResumeSupport::UnitBoundary,
        }
    }

    fn digest(capabilities: &WorkloadCapabilities) -> CapabilityDigest {
        CapabilityDigest::from_sha256(Sha256::digest(capabilities.canonical_bytes()).into())
    }

    #[test]
    fn canonical_bytes_match_the_pinned_golden_vectors() {
        let capabilities = example();
        assert_eq!(
            String::from_utf8(capabilities.canonical_bytes()).unwrap(),
            GOLDEN_CANONICAL
        );
        assert_eq!(digest(&capabilities).as_str(), GOLDEN_DIGEST);

        let minimal = WorkloadCapabilities {
            protocol_versions: ProtocolVersions::new(vec![2]).unwrap(),
            workload_family: WorkloadFamily::new("a").unwrap(),
            request_schemas: schemas(&[1]),
            result_schemas: schemas(&[1]),
            proof_schemas: schemas(&[1]),
            max_payload_bytes: 1.try_into().unwrap(),
            max_result_bytes: 1.try_into().unwrap(),
            progress: None,
            cancellation: CancellationSupport::None,
            resume: ResumeSupport::None,
        };
        assert_eq!(
            String::from_utf8(minimal.canonical_bytes()).unwrap(),
            GOLDEN_MINIMAL
        );
    }

    #[test]
    fn canonical_bytes_are_independent_of_declared_version_order() {
        let mut ascending = example();
        ascending.request_schemas = schemas(&[1, 2, 3]);
        let mut descending = example();
        descending.request_schemas = SchemaVersions::new(vec![
            SchemaVersion::new(3).unwrap(),
            SchemaVersion::new(1).unwrap(),
            SchemaVersion::new(2).unwrap(),
        ])
        .unwrap();

        assert_eq!(ascending.canonical_bytes(), descending.canonical_bytes());
        assert_ne!(ascending.canonical_bytes(), example().canonical_bytes());
    }

    #[test]
    fn required_capability_reports_wire_error_codes() {
        let capabilities = example();
        let identity = capabilities.negotiate(2).unwrap();
        let required = RequiredCapability {
            capability_digest: digest(&capabilities),
            identity: identity.clone(),
        };
        assert!(
            required
                .verify(&digest(&capabilities), &capabilities)
                .is_ok()
        );

        let mut changed = capabilities.clone();
        changed.resume = ResumeSupport::Checkpoint;
        let mismatch = required
            .verify(&digest(&changed), &changed)
            .expect_err("changed capabilities have another canonical identity");
        assert!(matches!(mismatch, CapabilityError::DigestMismatch { .. }));
        assert_eq!(mismatch.error_code(), WorkErrorCode::CapabilityMismatch);

        let unsupported = RequiredCapability {
            capability_digest: digest(&capabilities),
            identity: WorkloadIdentity {
                request_schema: SchemaVersion::new(9).unwrap(),
                ..identity.clone()
            },
        }
        .verify(&digest(&capabilities), &capabilities)
        .expect_err("the document does not declare request schema 9");
        assert!(matches!(
            unsupported,
            CapabilityError::UnsupportedSchema {
                field: "request_schemas",
                ..
            }
        ));
        assert_eq!(
            unsupported.error_code(),
            WorkErrorCode::CapabilityUnsupported
        );

        assert!(matches!(
            WorkloadIdentity {
                workload_family: WorkloadFamily::new("other").unwrap(),
                ..identity.clone()
            }
            .accept(&capabilities),
            Err(CapabilityError::WorkloadFamilyMismatch { .. })
        ));
        assert!(matches!(
            WorkloadIdentity {
                protocol_version: 1,
                ..identity
            }
            .accept(&capabilities),
            Err(CapabilityError::UnsupportedProtocolVersion { required: 1 })
        ));
    }

    #[test]
    fn documents_round_trip_and_reject_unknown_or_unbounded_fields() {
        let capabilities = example();
        let encoded = serde_json::to_string(&capabilities).unwrap();
        assert_eq!(
            serde_json::from_str::<WorkloadCapabilities>(&encoded).unwrap(),
            capabilities
        );

        let published = json!({
            "protocol_versions": [2],
            "workload_family": "recoverme",
            "request_schemas": [2],
            "result_schemas": [1],
            "proof_schemas": [1],
            "max_payload_bytes": 65536,
            "max_result_bytes": 1048576,
            "progress": {"kind": "bounded_counter", "unit": "candidates"},
            "cancellation": "cooperative",
            "resume": "unit_boundary"
        });
        assert_eq!(
            serde_json::from_value::<WorkloadCapabilities>(published).unwrap(),
            capabilities
        );

        let mut surprising = serde_json::to_value(&capabilities).unwrap();
        surprising["surprise"] = json!(true);
        assert!(serde_json::from_value::<WorkloadCapabilities>(surprising).is_err());

        let mut oversized = serde_json::to_value(&capabilities).unwrap();
        oversized["max_result_bytes"] = json!(crate::domain::MAX_RESULT_BYTES + 1);
        assert!(serde_json::from_value::<WorkloadCapabilities>(oversized).is_err());

        let mut empty = serde_json::to_value(&capabilities).unwrap();
        empty["request_schemas"] = json!([]);
        assert!(serde_json::from_value::<WorkloadCapabilities>(empty).is_err());
    }

    #[test]
    fn labels_reject_syntax_that_would_need_json_escaping() {
        assert!(WorkloadFamily::new("recover\"me").is_err());
        assert!(WorkloadFamily::new("recover\\me").is_err());
        assert!(WorkloadFamily::new("RecoverMe").is_err());
        assert!(WorkloadFamily::new("-leading").is_err());
        assert!(WorkloadFamily::new("").is_err());
        assert!(WorkloadFamily::new("x".repeat(65)).is_err());
        assert!(ProgressUnitName::new("candidates").is_ok());
    }

    #[test]
    fn negotiation_selects_the_highest_declared_schema_versions() {
        let mut capabilities = example();
        capabilities.request_schemas = schemas(&[1, 2, 4]);
        capabilities.result_schemas = schemas(&[1, 3]);

        let identity = capabilities.negotiate(2).unwrap();
        assert_eq!(identity.request_schema.get(), 4);
        assert_eq!(identity.result_schema.get(), 3);
        assert!(identity.accept(&capabilities).is_ok());
        assert!(matches!(
            capabilities.negotiate(7),
            Err(CapabilityError::UnsupportedProtocolVersion { required: 7 })
        ));
    }

    #[test]
    fn size_capacities_must_cover_the_queue_bounds() {
        let capabilities = example();
        assert!(capabilities.accepts_sizes(65_536, 1_048_576).is_ok());
        assert!(matches!(
            capabilities.accepts_sizes(65_537, 1_048_576),
            Err(CapabilityError::PayloadCapacityTooSmall { .. })
        ));
        assert!(matches!(
            capabilities.accepts_sizes(65_536, 1_048_577),
            Err(CapabilityError::ResultCapacityTooSmall { .. })
        ));
    }
}
