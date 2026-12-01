//! Immutable content-addressed references to out-of-band work artifacts
//!
//! [`ArtifactRef`] carries a content digest, byte length, media type, opaque
//! storage location, and optional compression identity. cloudlease transports
//! and compares the reference without fetching or interpreting its bytes
//!
//! The digest and byte length describe the stored bytes, including compression
//! when present
//!
//! The location is an opaque value that only the workload and its storage
//! backend interpret

use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use thiserror::Error;

use crate::digest::Sha256Digest;

/// The maximum UTF-8 bytes in an artifact media type
pub const MAX_MEDIA_TYPE_BYTES: usize = 255;
/// The maximum UTF-8 bytes in an artifact storage location
pub const MAX_ARTIFACT_LOCATION_BYTES: usize = 2048;
/// The hard ceiling on a referenced artifact's byte length
///
/// The ceiling rejects nonsensical lengths while it permits large artifacts
pub const MAX_ARTIFACT_BYTES: u64 = 1 << 40;
/// The maximum UTF-8 bytes in an artifact issuer identity
pub const MAX_ARTIFACT_ISSUER_ID_BYTES: usize = 128;
/// The maximum number of access specifications in one unit declaration
pub const MAX_ARTIFACT_ACCESS_SPECS: usize = 256;
/// The maximum UTF-8 bytes in a short-lived artifact access URL
pub const MAX_ARTIFACT_ACCESS_URL_BYTES: usize = 4096;

/// A bounded IANA-style media type describing an artifact's byte content
///
/// The value is opaque apart from its bounded `type/subtype` syntax
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MediaType(String);

impl MediaType {
    /// Validates a media type string
    pub fn new(value: impl Into<String>) -> Result<Self, ArtifactError> {
        let value = value.into();
        let valid = !value.is_empty()
            && value.len() <= MAX_MEDIA_TYPE_BYTES
            && value.contains('/')
            && value
                .bytes()
                .all(|byte| byte.is_ascii() && !byte.is_ascii_control());
        if !valid {
            return Err(ArtifactError::InvalidMediaType);
        }
        Ok(Self(value))
    }

    /// Returns the media type string
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

artifact_string_impls!(MediaType, |value: &str| MediaType::new(value));

/// A bounded opaque reference to where an artifact's bytes are stored
///
/// cloudlease does not dereference or interpret this value
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArtifactLocation(String);

impl ArtifactLocation {
    /// Validates an artifact storage location
    pub fn new(value: impl Into<String>) -> Result<Self, ArtifactError> {
        let value = value.into();
        let valid = !value.is_empty()
            && value.len() <= MAX_ARTIFACT_LOCATION_BYTES
            && !value.chars().any(char::is_control);
        if !valid {
            return Err(ArtifactError::InvalidLocation);
        }
        Ok(Self(value))
    }

    /// Returns the location string
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

artifact_string_impls!(ArtifactLocation, |value: &str| ArtifactLocation::new(value));

/// A bounded administrator-configured identity for an artifact issuer
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArtifactIssuerId(String);

impl ArtifactIssuerId {
    /// Validates an artifact issuer identity
    pub fn new(value: impl Into<String>) -> Result<Self, ArtifactError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > MAX_ARTIFACT_ISSUER_ID_BYTES
            || value.chars().any(char::is_control)
        {
            return Err(ArtifactError::InvalidIssuerId);
        }
        Ok(Self(value))
    }

    /// Returns the issuer identity
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

artifact_string_impls!(ArtifactIssuerId, |value: &str| ArtifactIssuerId::new(value));

/// The closed set of artifact operations authorized by a queue
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ArtifactAccessOperation {
    /// Read the exact immutable object named by an access specification
    Read,
}

/// One exact lease-scoped artifact access declaration
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactAccessSpec {
    /// Exact opaque object location authorized by the queue
    location: ArtifactLocation,
    /// Operation authorized for this location
    operation: ArtifactAccessOperation,
    /// Absolute Unix time after which the declaration is invalid
    not_after_unix_seconds: i64,
}

/// A nonempty validated ordered set of artifact access declarations
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct ArtifactAccessSpecs(Vec<ArtifactAccessSpec>);

impl<'de> Deserialize<'de> for ArtifactAccessSpecs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::new(Vec::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

impl ArtifactAccessSpecs {
    /// Constructs a nonempty validated ordered set of declarations
    pub fn new(specs: Vec<ArtifactAccessSpec>) -> Result<Self, ArtifactError> {
        validate_access_specs(&specs)?;
        Ok(Self(specs))
    }

    /// Returns the declarations in their stable order
    #[must_use]
    pub fn as_slice(&self) -> &[ArtifactAccessSpec] {
        &self.0
    }
}

impl TryFrom<Vec<ArtifactAccessSpec>> for ArtifactAccessSpecs {
    type Error = ArtifactError;

    fn try_from(specs: Vec<ArtifactAccessSpec>) -> Result<Self, Self::Error> {
        Self::new(specs)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactAccessSpecWire {
    location: ArtifactLocation,
    operation: ArtifactAccessOperation,
    not_after_unix_seconds: i64,
}

impl<'de> Deserialize<'de> for ArtifactAccessSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ArtifactAccessSpecWire::deserialize(deserializer)?;
        Self::new(wire.location, wire.operation, wire.not_after_unix_seconds)
            .map_err(de::Error::custom)
    }
}

impl ArtifactAccessSpec {
    /// Constructs an artifact access declaration with an absolute expiry
    pub fn new(
        location: ArtifactLocation,
        operation: ArtifactAccessOperation,
        not_after_unix_seconds: i64,
    ) -> Result<Self, ArtifactError> {
        if not_after_unix_seconds <= 0 {
            return Err(ArtifactError::InvalidAccessExpiry);
        }
        Ok(Self {
            location,
            operation,
            not_after_unix_seconds,
        })
    }

    /// Returns the exact object location
    #[must_use]
    pub fn location(&self) -> &ArtifactLocation {
        &self.location
    }

    /// Returns the authorized operation
    #[must_use]
    pub const fn operation(&self) -> ArtifactAccessOperation {
        self.operation
    }

    /// Returns the absolute declaration expiry
    #[must_use]
    pub const fn not_after_unix_seconds(&self) -> i64 {
        self.not_after_unix_seconds
    }
}

/// Artifact access behavior carried by a leased assignment
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ArtifactAccessState {
    /// The queue does not authorize artifact access
    #[default]
    Disabled,
    /// The queue authorizes these exact declarations through one issuer
    Issuer {
        /// Administrator-configured issuer identity
        issuer_id: ArtifactIssuerId,
        /// Ordered declarations available to the worker
        specs: ArtifactAccessSpecs,
    },
}

#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum ArtifactAccessStateWire {
    Disabled,
    Issuer {
        issuer_id: ArtifactIssuerId,
        specs: ArtifactAccessSpecs,
    },
}

impl<'de> Deserialize<'de> for ArtifactAccessState {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match ArtifactAccessStateWire::deserialize(deserializer)? {
            ArtifactAccessStateWire::Disabled => Ok(Self::Disabled),
            ArtifactAccessStateWire::Issuer { issuer_id, specs } => {
                Self::issuer(issuer_id, specs).map_err(de::Error::custom)
            }
        }
    }
}

impl ArtifactAccessState {
    /// Constructs a disabled artifact access state
    #[must_use]
    pub const fn disabled() -> Self {
        Self::Disabled
    }

    /// Constructs an issuer-backed artifact access state
    pub fn issuer(
        issuer_id: ArtifactIssuerId,
        specs: ArtifactAccessSpecs,
    ) -> Result<Self, ArtifactError> {
        specs.validate()?;
        Ok(Self::Issuer { issuer_id, specs })
    }

    /// Returns whether this state does not authorize artifact access
    #[must_use]
    pub const fn is_disabled(&self) -> bool {
        matches!(self, Self::Disabled)
    }

    /// Returns the issuer identity when access is enabled
    #[must_use]
    pub fn issuer_id(&self) -> Option<&ArtifactIssuerId> {
        match self {
            Self::Disabled => None,
            Self::Issuer { issuer_id, .. } => Some(issuer_id),
        }
    }

    /// Returns the ordered declarations available to the worker
    #[must_use]
    pub fn specs(&self) -> &[ArtifactAccessSpec] {
        match self {
            Self::Disabled => &[],
            Self::Issuer { specs, .. } => specs.as_slice(),
        }
    }

    /// Validates issuer-backed declarations and their bounded cardinality
    pub fn validate(&self) -> Result<(), ArtifactError> {
        if let Self::Issuer { specs, .. } = self {
            specs.validate()?;
        }
        Ok(())
    }
}

/// Queue-level artifact access policy
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ArtifactAccessMode {
    /// No unit in the queue may resolve artifacts
    Disabled,
    /// Units may resolve only their declared specifications through this issuer
    Issuer {
        /// Administrator-configured issuer identity
        issuer_id: ArtifactIssuerId,
    },
}

/// Queue-level artifact policy helpers
impl ArtifactAccessMode {
    /// Constructs a disabled queue policy
    #[must_use]
    pub const fn disabled() -> Self {
        Self::Disabled
    }

    /// Constructs an issuer-backed queue policy
    #[must_use]
    pub const fn issuer(issuer_id: ArtifactIssuerId) -> Self {
        Self::Issuer { issuer_id }
    }

    /// Returns whether this policy disables artifact access
    #[must_use]
    pub const fn is_disabled(&self) -> bool {
        matches!(self, Self::Disabled)
    }

    /// Returns the configured issuer identity, when enabled
    #[must_use]
    pub const fn issuer_id(&self) -> Option<&ArtifactIssuerId> {
        match self {
            Self::Disabled => None,
            Self::Issuer { issuer_id } => Some(issuer_id),
        }
    }
}

fn validate_access_specs(specs: &[ArtifactAccessSpec]) -> Result<(), ArtifactError> {
    if specs.is_empty() {
        return Err(ArtifactError::EmptyAccessSpecs);
    }
    if specs.len() > MAX_ARTIFACT_ACCESS_SPECS {
        return Err(ArtifactError::TooManyAccessSpecs {
            maximum: MAX_ARTIFACT_ACCESS_SPECS,
            actual: specs.len(),
        });
    }
    for (index, spec) in specs.iter().enumerate() {
        if specs[..index].iter().any(|previous| {
            previous.location() == spec.location() && previous.operation() == spec.operation()
        }) {
            return Err(ArtifactError::DuplicateAccessSpec);
        }
    }
    Ok(())
}

impl ArtifactAccessSpecs {
    fn validate(&self) -> Result<(), ArtifactError> {
        validate_access_specs(&self.0)
    }
}

/// A short-lived artifact URL that is safe to display only in redacted form
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct ArtifactAccessUrl(String);

impl<'de> Deserialize<'de> for ArtifactAccessUrl {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::new(String::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

impl ArtifactAccessUrl {
    /// Validates a bounded HTTPS URL
    pub fn new(value: impl Into<String>) -> Result<Self, ArtifactError> {
        let value = value.into();
        let valid_length = !value.is_empty() && value.len() <= MAX_ARTIFACT_ACCESS_URL_BYTES;
        let valid_chars = value
            .chars()
            .all(|character| !character.is_control() && !character.is_whitespace());
        let Some(authority) = value.strip_prefix("https://") else {
            return Err(ArtifactError::InvalidAccessUrl);
        };
        let authority = authority.split(['/', '?', '#']).next().unwrap_or_default();
        if !valid_length || !valid_chars || authority.is_empty() {
            return Err(ArtifactError::InvalidAccessUrl);
        }
        Ok(Self(value))
    }

    /// Returns the URL for an authenticated transfer
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ArtifactAccessUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("ArtifactAccessUrl")
            .field(&"<redacted>")
            .finish()
    }
}

impl fmt::Display for ArtifactAccessUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

impl FromStr for ArtifactAccessUrl {
    type Err = ArtifactError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

/// The compression codec applied to an artifact's stored bytes
///
/// The content digest and byte length describe the compressed bytes when this
/// value is present
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactCompression {
    /// RFC 1952 gzip
    Gzip,
    /// Zstandard
    Zstd,
    /// Brotli
    Brotli,
}

impl ArtifactCompression {
    /// Returns the stable wire label
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gzip => "gzip",
            Self::Zstd => "zstd",
            Self::Brotli => "brotli",
        }
    }
}

/// An immutable content-addressed reference to one out-of-band work artifact
///
/// Two references with the same digest identify the same stored bytes even when
/// their locations differ
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArtifactRef {
    content_digest: Sha256Digest,
    byte_length: u64,
    media_type: MediaType,
    location: ArtifactLocation,
    compression: Option<ArtifactCompression>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactRefWire {
    content_digest: Sha256Digest,
    byte_length: u64,
    media_type: MediaType,
    location: ArtifactLocation,
    #[serde(default)]
    compression: Option<ArtifactCompression>,
}

impl<'de> Deserialize<'de> for ArtifactRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ArtifactRefWire::deserialize(deserializer)?;
        Self::new(
            wire.content_digest,
            wire.byte_length,
            wire.media_type,
            wire.location,
            wire.compression,
        )
        .map_err(de::Error::custom)
    }
}

impl ArtifactRef {
    /// Constructs a validated artifact reference
    ///
    /// The byte length must not exceed [`MAX_ARTIFACT_BYTES`]
    pub fn new(
        content_digest: Sha256Digest,
        byte_length: u64,
        media_type: MediaType,
        location: ArtifactLocation,
        compression: Option<ArtifactCompression>,
    ) -> Result<Self, ArtifactError> {
        if byte_length > MAX_ARTIFACT_BYTES {
            return Err(ArtifactError::ByteLengthTooLarge {
                maximum: MAX_ARTIFACT_BYTES,
                actual: byte_length,
            });
        }
        Ok(Self {
            content_digest,
            byte_length,
            media_type,
            location,
            compression,
        })
    }

    /// Returns the SHA-256 digest of the stored bytes
    #[must_use]
    pub fn content_digest(&self) -> &Sha256Digest {
        &self.content_digest
    }

    /// Returns the exact stored byte length
    #[must_use]
    pub const fn byte_length(&self) -> u64 {
        self.byte_length
    }

    /// Returns the artifact media type
    #[must_use]
    pub fn media_type(&self) -> &MediaType {
        &self.media_type
    }

    /// Returns the opaque storage location
    #[must_use]
    pub fn location(&self) -> &ArtifactLocation {
        &self.location
    }

    /// Returns the compression codec, when the bytes are stored compressed
    #[must_use]
    pub const fn compression(&self) -> Option<ArtifactCompression> {
        self.compression
    }
}

/// An artifact reference value violates its contract
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ArtifactError {
    /// A media type is empty, too long, or not `type/subtype` ASCII syntax
    #[error(
        "artifact media type must be 1 to {MAX_MEDIA_TYPE_BYTES} ASCII bytes containing `type/subtype`"
    )]
    InvalidMediaType,
    /// A storage location is empty, too long, or contains control characters
    #[error(
        "artifact location must contain 1 to {MAX_ARTIFACT_LOCATION_BYTES} bytes without control characters"
    )]
    InvalidLocation,
    /// An issuer identity is empty, too long, or contains control characters
    #[error(
        "artifact issuer id must contain 1 to {MAX_ARTIFACT_ISSUER_ID_BYTES} bytes without control characters"
    )]
    InvalidIssuerId,
    /// An access declaration has no positive absolute expiry
    #[error("artifact access expiry must be a positive Unix timestamp")]
    InvalidAccessExpiry,
    /// A unit declares more access specifications than the compiled bound
    #[error("artifact access declarations contain {actual} entries; maximum is {maximum}")]
    TooManyAccessSpecs {
        /// Maximum declarations in one unit
        maximum: usize,
        /// Supplied declaration count
        actual: usize,
    },
    /// A unit repeats one location and operation pair
    #[error("artifact access declarations contain a duplicate location and operation")]
    DuplicateAccessSpec,
    /// An issuer-backed assignment does not contain any access specification
    #[error("artifact access issuer state must contain at least one specification")]
    EmptyAccessSpecs,
    /// A URL is not a bounded HTTPS URL
    #[error("artifact access URL must be a nonempty bounded HTTPS URL")]
    InvalidAccessUrl,
    /// A byte length exceeds the compiled artifact ceiling
    #[error("artifact byte length must not exceed {maximum}, got {actual}")]
    ByteLengthTooLarge {
        /// Compiled artifact byte ceiling
        maximum: u64,
        /// Supplied byte length
        actual: u64,
    },
}

macro_rules! artifact_string_impls {
    ($type:ty, $parse:expr) => {
        impl fmt::Display for $type {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl FromStr for $type {
            type Err = ArtifactError;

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

use artifact_string_impls;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        ArtifactAccessOperation, ArtifactAccessSpec, ArtifactAccessSpecs, ArtifactAccessState,
        ArtifactAccessUrl, ArtifactCompression, ArtifactError, ArtifactIssuerId, ArtifactLocation,
        ArtifactRef, MAX_ARTIFACT_BYTES, MediaType,
    };
    use crate::digest::Sha256Digest;

    fn example() -> ArtifactRef {
        ArtifactRef::new(
            Sha256Digest::from_bytes([0xab; 32]),
            1_048_576,
            MediaType::new("application/octet-stream").unwrap(),
            ArtifactLocation::new("s3://cloudeck-artifacts/run-42/output.bin").unwrap(),
            Some(ArtifactCompression::Zstd),
        )
        .unwrap()
    }

    #[test]
    fn artifact_references_round_trip_through_serde() {
        let artifact = example();
        let encoded = serde_json::to_string(&artifact).unwrap();
        assert_eq!(
            serde_json::from_str::<ArtifactRef>(&encoded).unwrap(),
            artifact
        );
    }

    #[test]
    fn absent_compression_defaults_to_uncompressed() {
        let uncompressed = json!({
            "content_digest": example().content_digest().as_str(),
            "byte_length": 0,
            "media_type": "text/plain",
            "location": "file:///tmp/empty"
        });
        let artifact = serde_json::from_value::<ArtifactRef>(uncompressed).unwrap();
        assert_eq!(artifact.compression(), None);
        assert_eq!(artifact.byte_length(), 0);
    }

    #[test]
    fn artifact_references_reject_unknown_fields() {
        let mut surprising = serde_json::to_value(example()).unwrap();
        surprising["surprise"] = json!(true);
        assert!(serde_json::from_value::<ArtifactRef>(surprising).is_err());
    }

    #[test]
    fn byte_length_is_bounded_by_the_compiled_ceiling() {
        assert!(matches!(
            ArtifactRef::new(
                example().content_digest().clone(),
                MAX_ARTIFACT_BYTES + 1,
                MediaType::new("application/octet-stream").unwrap(),
                ArtifactLocation::new("s3://bucket/key").unwrap(),
                None,
            ),
            Err(ArtifactError::ByteLengthTooLarge { .. })
        ));

        let mut oversized = serde_json::to_value(example()).unwrap();
        oversized["byte_length"] = json!(MAX_ARTIFACT_BYTES + 1);
        assert!(serde_json::from_value::<ArtifactRef>(oversized).is_err());
    }

    #[test]
    fn media_types_and_locations_enforce_their_syntax() {
        assert!(MediaType::new("application/json").is_ok());
        assert!(MediaType::new("no-slash").is_err());
        assert!(MediaType::new("").is_err());
        assert!(MediaType::new(format!("text/{}", "x".repeat(255))).is_err());
        assert!(MediaType::new("text/plain\n").is_err());

        assert!(ArtifactLocation::new("https://host/path?query=1").is_ok());
        assert!(ArtifactLocation::new("").is_err());
        assert!(ArtifactLocation::new("bad\u{7f}control").is_err());
        assert!(ArtifactLocation::new("x".repeat(2049)).is_err());
    }

    #[test]
    fn compression_labels_use_stable_snake_case_wire_values() {
        assert_eq!(
            serde_json::to_value(ArtifactCompression::Gzip).unwrap(),
            json!("gzip")
        );
        assert_eq!(ArtifactCompression::Brotli.as_str(), "brotli");
    }

    #[test]
    fn access_specs_and_grants_are_bounded_and_redacted() {
        let issuer = ArtifactIssuerId::new("validation-artifacts").unwrap();
        let location = ArtifactLocation::new("s3://bucket/model.bin").unwrap();
        let spec = ArtifactAccessSpec::new(location, ArtifactAccessOperation::Read, 1_789_000_000)
            .unwrap();
        let state = ArtifactAccessState::issuer(
            issuer,
            ArtifactAccessSpecs::new(vec![spec.clone()]).unwrap(),
        )
        .unwrap();
        let encoded = serde_json::to_string(&state).unwrap();
        assert_eq!(
            encoded,
            r#"{"mode":"issuer","issuer_id":"validation-artifacts","specs":[{"location":"s3://bucket/model.bin","operation":"read","not_after_unix_seconds":1789000000}]}"#
        );
        assert_eq!(
            serde_json::from_str::<ArtifactAccessState>(&encoded).unwrap(),
            state
        );
        assert!(ArtifactAccessSpecs::new(vec![]).is_err());
        assert!(
            serde_json::from_str::<ArtifactAccessState>(
                r#"{"mode":"issuer","issuer_id":"issuer","specs":[]}"#
            )
            .is_err()
        );

        let url =
            ArtifactAccessUrl::new("https://objects.example/model.bin?signature=secret").unwrap();
        assert!(!format!("{url:?}").contains("signature=secret"));
        assert!(!format!("{url}").contains("signature=secret"));
        assert!(ArtifactAccessUrl::new("http://127.0.0.1:8787/model.bin").is_err());
    }

    #[test]
    fn access_specs_reject_duplicate_expiry_and_unknown_fields() {
        let location = ArtifactLocation::new("s3://bucket/model.bin").unwrap();
        assert!(
            ArtifactAccessSpec::new(location.clone(), ArtifactAccessOperation::Read, 0).is_err()
        );
        let spec = ArtifactAccessSpec::new(location, ArtifactAccessOperation::Read, 1).unwrap();
        assert!(ArtifactAccessSpecs::new(vec![spec.clone(), spec]).is_err());
        let same_location_different_expiry = vec![
            ArtifactAccessSpec::new(
                ArtifactLocation::new("s3://bucket/model.bin").unwrap(),
                ArtifactAccessOperation::Read,
                1,
            )
            .unwrap(),
            ArtifactAccessSpec::new(
                ArtifactLocation::new("s3://bucket/model.bin").unwrap(),
                ArtifactAccessOperation::Read,
                2,
            )
            .unwrap(),
        ];
        assert!(ArtifactAccessSpecs::new(same_location_different_expiry).is_err());
        assert!(serde_json::from_str::<ArtifactAccessSpec>(
            r#"{"location":"s3://bucket/model.bin","operation":"read","not_after_unix_seconds":1,"surprise":true}"#
        )
        .is_err());
    }
}
