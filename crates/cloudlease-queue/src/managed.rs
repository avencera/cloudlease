//! Typed contracts for optional cloudlease-managed worker pools

use std::{
    collections::BTreeSet,
    fmt,
    num::{NonZeroU8, NonZeroU16, NonZeroU32, NonZeroU64},
    str::FromStr,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use uuid::{Uuid, Variant, Version};

use crate::{CapabilityDigest, Sha256Digest, WorkQueueId, WorkerId, retired::RetiredService};

const MAX_NAME_BYTES: usize = 128;
const MAX_PROVIDER_ID_BYTES: usize = 256;
const MAX_FAILURE_BYTES: usize = 512;
const MAX_COMMAND_ARGUMENTS: usize = 64;
const MAX_COMMAND_ARGUMENT_BYTES: usize = 4096;
const MIN_SIGNING_KEY_BYTES: usize = 32;
const MAX_SIGNING_KEY_BYTES: usize = 256;
const BOOTSTRAP_TOKEN_PREFIX: &str = "v1";

macro_rules! bounded_string {
    ($name:ident, $field:literal, $maximum:expr) => {
        impl $name {
            /// Validates and constructs this bounded value
            pub fn new(value: impl Into<String>) -> Result<Self, WorkerProfileValidationError> {
                let value = value.into();
                if value.is_empty() || value.len() > $maximum || value.chars().any(char::is_control)
                {
                    return Err(WorkerProfileValidationError::InvalidText {
                        field: $field,
                        maximum: $maximum,
                    });
                }
                Ok(Self(value))
            }

            /// Returns the validated text
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = WorkerProfileValidationError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::new(value)
            }
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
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

macro_rules! serialize_string {
    ($name:ident) => {
        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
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

/// Immutable administrator-owned worker profile name
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkerProfileId(String);

bounded_string!(WorkerProfileId, "worker profile id", MAX_NAME_BYTES);

/// Provider region name
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RegionName(String);

bounded_string!(RegionName, "region", MAX_NAME_BYTES);

/// Provider-native resource identity used for exact inspection and teardown
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderResourceId(String);

bounded_string!(
    ProviderResourceId,
    "provider resource id",
    MAX_PROVIDER_ID_BYTES
);

/// Name of one provider-native secret that a profile permits
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SecretBindingName(String);

bounded_string!(SecretBindingName, "secret binding", MAX_NAME_BYTES);

/// An RFC 9562 UUID version 7 managed-pool identifier
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ManagedPoolId(String);

impl ManagedPoolId {
    /// Generates a new time-ordered pool identity
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7().to_string())
    }

    /// Returns the canonical UUID text
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for ManagedPoolId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for ManagedPoolId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ManagedPoolId {
    type Err = WorkerProfileValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        validate_uuid_v7(value, "managed pool id")?;
        Ok(Self(value.to_owned()))
    }
}

serialize_string!(ManagedPoolId);

/// An RFC 9562 UUID version 7 provider-launch identity
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LaunchId(String);

impl LaunchId {
    /// Generates a new time-ordered launch identity
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7().to_string())
    }

    /// Returns the canonical UUID text
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for LaunchId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for LaunchId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for LaunchId {
    type Err = WorkerProfileValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        validate_uuid_v7(value, "launch id")?;
        Ok(Self(value.to_owned()))
    }
}

serialize_string!(LaunchId);

/// Random one-time bootstrap identity retained after its secret is spent
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BootstrapId(String);

impl BootstrapId {
    /// Generates a random one-time identity
    pub fn new() -> Result<Self, crate::RandomError> {
        let mut bytes = [0_u8; 32];
        crate::random::fill(&mut bytes)?;
        Ok(Self(Sha256Digest::from_bytes(bytes).to_string()))
    }

    /// Constructs an identity from a canonical SHA-256 digest
    #[must_use]
    pub fn from_digest(digest: &Sha256Digest) -> Self {
        Self(digest.as_str().to_owned())
    }

    /// Returns the canonical digest text
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BootstrapId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for BootstrapId {
    type Err = WorkerProfileValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let digest = value
            .parse::<Sha256Digest>()
            .map_err(|_| WorkerProfileValidationError::InvalidDigest("bootstrap id"))?;
        Ok(Self::from_digest(&digest))
    }
}

serialize_string!(BootstrapId);

/// Secret used to sign managed worker bootstrap claims
pub struct BootstrapSigningKey(Vec<u8>);

impl BootstrapSigningKey {
    /// Validates a deployment secret loaded from a secret binding
    pub fn new(value: impl AsRef<[u8]>) -> Result<Self, BootstrapTokenError> {
        let value = value.as_ref();
        if !(MIN_SIGNING_KEY_BYTES..=MAX_SIGNING_KEY_BYTES).contains(&value.len()) {
            return Err(BootstrapTokenError::InvalidSigningKey);
        }
        Ok(Self(value.to_vec()))
    }

    /// Signs exact claims into a redacted wire token
    pub fn sign(&self, claims: &BootstrapClaims) -> Result<BootstrapToken, BootstrapTokenError> {
        let payload = serde_json::to_vec(claims).map_err(BootstrapTokenError::Encode)?;
        let payload = URL_SAFE_NO_PAD.encode(payload);
        let signed = format!("{BOOTSTRAP_TOKEN_PREFIX}.{payload}");
        let signature = self.mac(signed.as_bytes())?.finalize().into_bytes();
        Ok(BootstrapToken(format!(
            "{signed}.{}",
            URL_SAFE_NO_PAD.encode(signature)
        )))
    }

    /// Authenticates and decodes exact claims
    pub fn verify(&self, token: &BootstrapToken) -> Result<BootstrapClaims, BootstrapTokenError> {
        let mut parts = token.0.split('.');
        let Some(prefix) = parts.next() else {
            return Err(BootstrapTokenError::Malformed);
        };
        let Some(payload) = parts.next() else {
            return Err(BootstrapTokenError::Malformed);
        };
        let Some(signature) = parts.next() else {
            return Err(BootstrapTokenError::Malformed);
        };
        if prefix != BOOTSTRAP_TOKEN_PREFIX || parts.next().is_some() {
            return Err(BootstrapTokenError::Malformed);
        }
        let signature = URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| BootstrapTokenError::Malformed)?;
        self.mac(format!("{prefix}.{payload}").as_bytes())?
            .verify_slice(&signature)
            .map_err(|_| BootstrapTokenError::InvalidSignature)?;
        let payload = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| BootstrapTokenError::Malformed)?;
        serde_json::from_slice(&payload).map_err(BootstrapTokenError::Decode)
    }

    fn mac(&self, input: &[u8]) -> Result<Hmac<Sha256>, BootstrapTokenError> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0)
            .map_err(|_| BootstrapTokenError::InvalidSigningKey)?;
        mac.update(input);
        Ok(mac)
    }
}

impl fmt::Debug for BootstrapSigningKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BootstrapSigningKey([REDACTED])")
    }
}

/// Signed one-time managed worker bootstrap token
pub struct BootstrapToken(String);

impl BootstrapToken {
    /// Parses bounded visible token text without authenticating it
    pub fn parse(value: impl Into<String>) -> Result<Self, BootstrapTokenError> {
        let value = value.into();
        if value.len() > 4096 || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(BootstrapTokenError::Malformed);
        }
        Ok(Self(value))
    }

    /// Exposes the secret only at a provider or HTTP boundary
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for BootstrapToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BootstrapToken([REDACTED])")
    }
}

/// Invalid bootstrap signing material or token
#[derive(Debug, Error)]
pub enum BootstrapTokenError {
    /// Signing key is outside the accepted high-entropy bounds
    #[error("bootstrap signing key must contain 32..=256 bytes")]
    InvalidSigningKey,
    /// Token syntax is invalid
    #[error("bootstrap token is malformed")]
    Malformed,
    /// Token signature does not authenticate the payload
    #[error("bootstrap token signature is invalid")]
    InvalidSignature,
    /// Claims could not be serialized
    #[error("bootstrap claims serialization failed: {0}")]
    Encode(serde_json::Error),
    /// Authenticated claims could not be decoded
    #[error("bootstrap claims decoding failed: {0}")]
    Decode(serde_json::Error),
}

/// Exact immutable profile identity
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProfileDigest(Sha256Digest);

impl ProfileDigest {
    /// Constructs an exact profile identity from a canonical digest
    #[must_use]
    pub const fn from_digest(digest: Sha256Digest) -> Self {
        Self(digest)
    }

    /// Hashes canonical profile JSON
    pub fn for_profile(profile: &WorkerProfile) -> Result<Self, serde_json::Error> {
        Ok(Self(Sha256Digest::from_bytes(
            Sha256::digest(serde_json::to_vec(profile)?).into(),
        )))
    }

    /// Returns the canonical digest
    #[must_use]
    pub const fn digest(&self) -> &Sha256Digest {
        &self.0
    }
}

/// Positive virtual CPU request in millicores
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CpuMillis(NonZeroU32);

impl CpuMillis {
    /// Validates a CPU request in millicores
    pub fn new(value: u32) -> Result<Self, WorkerProfileValidationError> {
        NonZeroU32::new(value)
            .map(Self)
            .ok_or(WorkerProfileValidationError::Zero("CPU millicores"))
    }

    /// Returns the CPU request in millicores
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// Positive worker memory request in mebibytes
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MemoryMib(NonZeroU32);

impl MemoryMib {
    /// Validates a memory request
    pub fn new(value: u32) -> Result<Self, WorkerProfileValidationError> {
        NonZeroU32::new(value)
            .map(Self)
            .ok_or(WorkerProfileValidationError::Zero("memory_mib"))
    }

    /// Returns the memory request
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// Positive bounded worker count for one pool
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PoolCapacity(NonZeroU16);

impl PoolCapacity {
    /// Validates a capacity
    pub fn new(value: u16) -> Result<Self, CapacityError> {
        let value = NonZeroU16::new(value).ok_or(CapacityError::Zero)?;
        Ok(Self(value))
    }

    /// Returns the worker count
    #[must_use]
    pub const fn get(self) -> u16 {
        self.0.get()
    }
}

/// Positive provider timeout for one managed worker
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkerTimeoutSeconds(NonZeroU32);

impl WorkerTimeoutSeconds {
    /// Validates a provider timeout of at most seven days
    pub fn new(value: u32) -> Result<Self, WorkerProfileValidationError> {
        let value =
            NonZeroU32::new(value).ok_or(WorkerProfileValidationError::Zero("worker timeout"))?;
        if value.get() > 7 * 24 * 60 * 60 {
            return Err(WorkerProfileValidationError::TimeoutTooLarge);
        }
        Ok(Self(value))
    }

    /// Returns the timeout in seconds
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// Container image repository and immutable manifest digest
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerImage {
    /// Registry repository without a mutable tag
    pub repository: String,
    /// Exact OCI manifest digest
    pub digest: Sha256Digest,
}

impl ContainerImage {
    /// Validates an immutable image reference
    pub fn new(
        repository: impl Into<String>,
        digest: Sha256Digest,
    ) -> Result<Self, WorkerProfileValidationError> {
        let repository = repository.into();
        if repository.is_empty()
            || repository.len() > MAX_PROVIDER_ID_BYTES
            || repository.chars().any(char::is_control)
            || repository.contains('@')
        {
            return Err(WorkerProfileValidationError::InvalidText {
                field: "image repository",
                maximum: MAX_PROVIDER_ID_BYTES,
            });
        }
        Ok(Self { repository, digest })
    }
}

/// Network access granted to a managed worker
///
/// Every managed worker must reach the queue's bootstrap URL, so public egress is the only
/// policy; the field stays on the wire so profile digests keep their shape
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkPolicy {
    /// Public network egress is available
    Egress,
}

/// Worker isolation mode requested from the provider
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedRuntime {
    /// Provider container sandbox
    Sandbox,
    /// Provider full-kernel VM sandbox
    VmSandbox,
}

/// Modal-specific immutable launch settings
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModalWorkerProfile {
    /// Modal application name
    pub app_name: String,
    /// Sandbox isolation mode
    pub runtime: ManagedRuntime,
    /// Exact region placement
    pub region: RegionName,
}

/// Immutable Vast.ai on-demand offer selection and container settings
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VastAiProviderProfile {
    /// GPU model in Vast.ai search form, such as `RTX_4090`
    pub gpu_name: String,
    /// Exact GPU count per instance
    pub num_gpus: NonZeroU8,
    /// Minimum host reliability in percent
    pub min_reliability_percent: u8,
    /// Maximum on-demand price in USD cents per hour
    pub max_hourly_price_cents: NonZeroU32,
    /// Container disk allocation in GB
    pub disk_gb: NonZeroU16,
    /// Minimum CUDA version the host driver must support, such as `12.8`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_cuda: Option<CudaVersion>,
    /// Allowed host countries as ISO 3166-1 alpha-2 codes; empty means any
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub geolocations: BTreeSet<String>,
    /// Restrict to Vast.ai verified hosts
    pub verified_only: bool,
}

/// Host CUDA driver version as an exact major and single-digit minor pair, such as `12.8`
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CudaVersion {
    major: u8,
    minor: u8,
}

impl CudaVersion {
    /// Returns the major version
    #[must_use]
    pub fn major(self) -> u8 {
        self.major
    }

    /// Returns the minor version
    #[must_use]
    pub fn minor(self) -> u8 {
        self.minor
    }
}

impl fmt::Display for CudaVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}", self.major, self.minor)
    }
}

impl FromStr for CudaVersion {
    type Err = WorkerProfileValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid =
            || WorkerProfileValidationError::InvalidProviderProfile("Vast.ai CUDA version");
        let (major, minor) = value.split_once('.').ok_or_else(invalid)?;
        // `u8::from_str` also accepts a leading `+`, so the digits are checked
        // separately to keep the wire form canonical
        if [major, minor]
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return Err(invalid());
        }
        let version = Self {
            major: major.parse().map_err(|_| invalid())?,
            minor: minor.parse().map_err(|_| invalid())?,
        };
        // Vast.ai compares CUDA versions as one decimal number, so a two-digit
        // minor such as `12.10` cannot be expressed without colliding with `12.1`
        if version.minor >= 10 {
            return Err(invalid());
        }
        Ok(version)
    }
}

impl Serialize for CudaVersion {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for CudaVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

impl VastAiProviderProfile {
    /// Validates the provider-owned offer filters
    pub fn validate(&self) -> Result<(), WorkerProfileValidationError> {
        validate_provider_text(&self.gpu_name, "Vast.ai GPU name")?;
        // the provider adapter owns the offer bounds, such as reliability at most 100
        // percent and uppercase country codes, so the profile defers to it
        crate::vast::check_offer_settings(self)
            .map_err(|_| WorkerProfileValidationError::InvalidProviderProfile("Vast.ai"))
    }
}

fn validate_provider_text(
    value: &str,
    field: &'static str,
) -> Result<(), WorkerProfileValidationError> {
    if value.is_empty() || value.len() > MAX_NAME_BYTES || value.chars().any(char::is_control) {
        return Err(WorkerProfileValidationError::InvalidText {
            field,
            maximum: MAX_NAME_BYTES,
        });
    }
    Ok(())
}

/// Provider settings in an immutable worker profile
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "snake_case", deny_unknown_fields)]
pub enum ManagedProvider {
    /// Modal Sandbox or VM Sandbox
    Modal(ModalWorkerProfile),
    /// Vast.ai on-demand GPU instance
    #[serde(rename = "vast_ai")]
    VastAi(VastAiProviderProfile),
}

impl ManagedProvider {
    /// Validates provider-specific launch settings
    pub fn validate(&self) -> Result<(), WorkerProfileValidationError> {
        match self {
            Self::Modal(profile) => {
                validate_provider_text(&profile.app_name, "provider application name")
            }
            Self::VastAi(profile) => profile.validate(),
        }
    }

    /// Constructs a Vast.ai provider selection
    #[must_use]
    pub fn vast_ai(profile: VastAiProviderProfile) -> Self {
        Self::VastAi(profile)
    }
}

/// Immutable administrator-owned worker launch profile
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerProfile {
    /// Stable profile name
    pub profile_id: WorkerProfileId,
    /// Provider-specific launch settings
    pub provider: ManagedProvider,
    /// Exact worker image
    pub image: ContainerImage,
    /// Exact worker image command and arguments
    pub command: Vec<String>,
    /// Requested virtual CPUs
    pub cpu_millis: CpuMillis,
    /// Requested memory
    pub memory_mib: MemoryMib,
    /// Provider-enforced worker lifetime
    pub timeout_seconds: WorkerTimeoutSeconds,
    /// Worker network policy
    pub network: NetworkPolicy,
    /// Provider secret used only to authenticate the image registry
    #[serde(default)]
    pub registry_auth_secret: Option<SecretBindingName>,
    /// Provider secret names that may be attached
    pub allowed_secrets: BTreeSet<SecretBindingName>,
    /// Maximum worker count for any pool using this profile
    pub capacity_limit: PoolCapacity,
    /// Capability document the worker image must prove
    pub capability_digest: CapabilityDigest,
}

impl WorkerProfile {
    /// Validates profile fields and returns its exact digest
    pub fn validate(&self) -> Result<ProfileDigest, WorkerProfileValidationError> {
        self.provider.validate()?;
        if self.command.is_empty()
            || self.command.len() > MAX_COMMAND_ARGUMENTS
            || self.command.iter().any(|argument| {
                argument.is_empty()
                    || argument.len() > MAX_COMMAND_ARGUMENT_BYTES
                    || argument.contains('\0')
            })
        {
            return Err(WorkerProfileValidationError::InvalidCommand);
        }
        if self
            .registry_auth_secret
            .as_ref()
            .is_some_and(|secret| self.allowed_secrets.contains(secret))
        {
            return Err(WorkerProfileValidationError::RegistrySecretExposed);
        }
        if let ManagedProvider::VastAi(vast) = &self.provider {
            crate::vast::check_profile(self, vast)?;
        }
        ProfileDigest::for_profile(self).map_err(WorkerProfileValidationError::Serialization)
    }
}

/// Worker reuse policy for one managed pool
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedReusePolicy {
    /// Terminate the worker after its first lease outcome
    SingleLease,
    /// Reuse the worker until its queue becomes terminal
    QueueLifetime,
}

/// Immutable request for one managed worker pool
///
/// The wire form still carries `"service": null` after the retired service workers, so a
/// request without a spend cap serializes, and digests, exactly as it always has
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "ManagedPoolRequestWire", from = "ManagedPoolRequestWire")]
pub struct ManagedPoolRequest {
    /// Caller-owned pool identity
    pub pool_id: ManagedPoolId,
    /// Queue served by this pool
    pub queue_id: WorkQueueId,
    /// Immutable profile name
    pub profile_id: WorkerProfileId,
    /// Exact profile revision accepted by the caller
    pub profile_digest: ProfileDigest,
    /// Explicit worker count
    pub capacity: PoolCapacity,
    /// Worker reuse behavior
    pub reuse: ManagedReusePolicy,
    /// The most this pool may spend over its lifetime, in US cents
    ///
    /// Absent means the deployment's default cap applies. Only Vast.ai pools are metered, so
    /// a Modal pool that sets it is refused
    pub spend_cap_cents: Option<NonZeroU64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagedPoolRequestWire {
    pool_id: ManagedPoolId,
    queue_id: WorkQueueId,
    profile_id: WorkerProfileId,
    profile_digest: ProfileDigest,
    capacity: PoolCapacity,
    reuse: ManagedReusePolicy,
    #[serde(default)]
    service: RetiredService,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spend_cap_cents: Option<NonZeroU64>,
}

impl From<ManagedPoolRequest> for ManagedPoolRequestWire {
    fn from(request: ManagedPoolRequest) -> Self {
        Self {
            pool_id: request.pool_id,
            queue_id: request.queue_id,
            profile_id: request.profile_id,
            profile_digest: request.profile_digest,
            capacity: request.capacity,
            reuse: request.reuse,
            service: RetiredService,
            spend_cap_cents: request.spend_cap_cents,
        }
    }
}

impl From<ManagedPoolRequestWire> for ManagedPoolRequest {
    fn from(wire: ManagedPoolRequestWire) -> Self {
        let RetiredService = wire.service;
        Self {
            pool_id: wire.pool_id,
            queue_id: wire.queue_id,
            profile_id: wire.profile_id,
            profile_digest: wire.profile_digest,
            capacity: wire.capacity,
            reuse: wire.reuse,
            spend_cap_cents: wire.spend_cap_cents,
        }
    }
}

impl ManagedPoolRequest {
    /// Checks that this request is bound to the supplied profile and its limit
    pub fn validate_for(&self, profile: &WorkerProfile) -> Result<(), CapacityError> {
        if self.profile_id != profile.profile_id {
            return Err(CapacityError::WrongProfile);
        }
        let digest = profile
            .validate()
            .map_err(|_| CapacityError::InvalidProfile)?;
        if self.profile_digest != digest {
            return Err(CapacityError::ProfileChanged);
        }
        if self.capacity.get() > profile.capacity_limit.get() {
            return Err(CapacityError::AboveProfileLimit {
                requested: self.capacity.get(),
                maximum: profile.capacity_limit.get(),
            });
        }
        // a cap the pool cannot enforce must not pose as a limit
        if self.spend_cap_cents.is_some() && !matches!(profile.provider, ManagedProvider::VastAi(_))
        {
            return Err(CapacityError::SpendCapUnsupported);
        }
        Ok(())
    }
}

/// Claims carried by one signed and expiring bootstrap token
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapClaims {
    /// Queue the worker may join
    pub queue_id: WorkQueueId,
    /// Pool that requested the worker
    pub pool_id: ManagedPoolId,
    /// Exact worker identity
    pub worker_id: WorkerId,
    /// Provider launch identity
    pub launch_id: LaunchId,
    /// Exact profile revision
    pub profile_digest: ProfileDigest,
    /// Time after which the token is rejected
    pub expires_at_unix_seconds: i64,
    /// One-time identity used to reject replay
    pub bootstrap_id: BootstrapId,
}

impl BootstrapClaims {
    /// Returns whether this token is live at the supplied time
    #[must_use]
    pub const fn is_live_at(&self, now_unix_seconds: i64) -> bool {
        now_unix_seconds < self.expires_at_unix_seconds
    }
}

/// Exact provider absence evidence
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbsenceProof {
    /// Stable launch identity whose deterministic provider name was checked
    pub launch_id: LaunchId,
    /// Accepted provider identity when one was ever observed
    pub provider_resource_id: Option<ProviderResourceId>,
    /// Provider observation time
    pub observed_at_unix_seconds: i64,
    /// Provider response digest retained with bounded diagnostics
    pub evidence_digest: Sha256Digest,
}

/// Sanitized terminal launch or runtime failure
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedWorkerFailure {
    /// Stable machine-readable provider or controller code
    pub code: String,
    /// Bounded reader-visible failure detail
    pub message: String,
    /// Whether reconciliation may retry the failed operation
    pub retryable: bool,
}

impl ManagedWorkerFailure {
    /// Validates bounded failure data
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
    ) -> Result<Self, WorkerProfileValidationError> {
        let code = code.into();
        let message = message.into();
        if code.is_empty() || code.len() > MAX_NAME_BYTES || code.chars().any(char::is_control) {
            return Err(WorkerProfileValidationError::InvalidText {
                field: "failure code",
                maximum: MAX_NAME_BYTES,
            });
        }
        if message.is_empty()
            || message.len() > MAX_FAILURE_BYTES
            || message.chars().any(char::is_control)
        {
            return Err(WorkerProfileValidationError::InvalidText {
                field: "failure message",
                maximum: MAX_FAILURE_BYTES,
            });
        }
        Ok(Self {
            code,
            message,
            retryable,
        })
    }
}

/// Durable lifecycle of one managed worker
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ManagedWorkerLifecycle {
    /// Durable intent exists but no provider call has started
    Requested,
    /// The exact provider launch is being reconciled
    Launching {
        /// Exact provider identity after create or recovery succeeds
        provider_resource_id: Option<ProviderResourceId>,
    },
    /// The provider resource exists and the worker authenticated
    Active {
        /// Exact provider resource identity
        provider_resource_id: ProviderResourceId,
        /// Authentication observation time
        authenticated_at_unix_seconds: i64,
    },
    /// No new lease may be claimed
    Draining {
        /// Exact provider resource identity
        provider_resource_id: ProviderResourceId,
    },
    /// Provider termination has been requested
    Terminating {
        /// Exact provider resource identity
        provider_resource_id: ProviderResourceId,
    },
    /// Provider absence has been proved
    Absent {
        /// Exact absence evidence
        proof: AbsenceProof,
    },
    /// Reconciliation stopped on a classified failure
    Failed {
        /// Classified failure
        failure: ManagedWorkerFailure,
        /// Exact provider identity when launch crossed provider acceptance
        provider_resource_id: Option<ProviderResourceId>,
    },
}

/// Durable identity and lifecycle for one managed worker slot
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "ManagedWorkerWire", from = "ManagedWorkerWire")]
pub struct ManagedWorker {
    /// Worker identity presented to the work protocol
    pub worker_id: WorkerId,
    /// Stable provider launch identity used for ambiguous-submit recovery
    pub launch_id: LaunchId,
    /// Current lifecycle
    pub lifecycle: ManagedWorkerLifecycle,
    /// Most recent classified provider failure
    pub last_failure: Option<ManagedWorkerFailure>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagedWorkerWire {
    worker_id: WorkerId,
    launch_id: LaunchId,
    lifecycle: ManagedWorkerLifecycle,
    #[serde(default)]
    service_endpoint: RetiredService,
    last_failure: Option<ManagedWorkerFailure>,
}

impl From<ManagedWorker> for ManagedWorkerWire {
    fn from(worker: ManagedWorker) -> Self {
        Self {
            worker_id: worker.worker_id,
            launch_id: worker.launch_id,
            lifecycle: worker.lifecycle,
            service_endpoint: RetiredService,
            last_failure: worker.last_failure,
        }
    }
}

impl From<ManagedWorkerWire> for ManagedWorker {
    fn from(wire: ManagedWorkerWire) -> Self {
        let RetiredService = wire.service_endpoint;
        Self {
            worker_id: wire.worker_id,
            launch_id: wire.launch_id,
            lifecycle: wire.lifecycle,
            last_failure: wire.last_failure,
        }
    }
}

/// Invalid managed-pool capacity or profile binding
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CapacityError {
    /// Capacity must be positive
    #[error("managed pool capacity must be positive")]
    Zero,
    /// The request names another profile
    #[error("managed pool request names another worker profile")]
    WrongProfile,
    /// The profile failed its own validation
    #[error("managed worker profile is invalid")]
    InvalidProfile,
    /// The profile content no longer matches the requested revision
    #[error("managed worker profile digest changed")]
    ProfileChanged,
    /// The requested count exceeds the administrator-owned profile limit
    #[error("managed pool capacity {requested} exceeds profile limit {maximum}")]
    AboveProfileLimit {
        /// Requested workers
        requested: u16,
        /// Profile maximum
        maximum: u16,
    },
    /// The request sets a spend cap on a provider whose spend the pool does not meter
    #[error("managed pool spend caps apply only to Vast.ai pools")]
    SpendCapUnsupported,
}

/// Invalid managed worker profile or identity
#[derive(Debug, Error)]
pub enum WorkerProfileValidationError {
    /// Text is empty, too large, or contains a control character
    #[error("{field} must contain 1..={maximum} non-control bytes")]
    InvalidText {
        /// Field name
        field: &'static str,
        /// Maximum byte count
        maximum: usize,
    },
    /// A required count is zero
    #[error("{0} must be positive")]
    Zero(&'static str),
    /// A UUID is not canonical version 7
    #[error("{0} must be a canonical UUIDv7")]
    InvalidUuid(&'static str),
    /// A digest is not canonical SHA-256 text
    #[error("{0} must be a canonical SHA-256 digest")]
    InvalidDigest(&'static str),
    /// Canonical profile serialization failed
    #[error("worker profile serialization failed: {0}")]
    Serialization(serde_json::Error),
    /// Worker command is empty or outside its argument bounds
    #[error("worker command must contain 1..=64 nonempty bounded arguments")]
    InvalidCommand,
    /// Registry credentials would be injected into the worker process
    #[error("registry authentication secret must not be an allowed worker secret")]
    RegistrySecretExposed,
    /// An untrusted provider's host could read the worker secrets the profile names
    #[error("a Vast.ai worker profile cannot attach worker secrets, since its host can read them")]
    UntrustedSecrets,
    /// Worker timeout is above the seven-day safety bound
    #[error("worker timeout must not exceed seven days")]
    TimeoutTooLarge,
    /// Provider-specific launch settings are incomplete or outside their bounds
    #[error("{0} provider profile is invalid")]
    InvalidProviderProfile(&'static str),
}

fn validate_uuid_v7(value: &str, field: &'static str) -> Result<(), WorkerProfileValidationError> {
    let uuid =
        Uuid::parse_str(value).map_err(|_| WorkerProfileValidationError::InvalidUuid(field))?;
    if uuid.to_string() != value
        || uuid.get_variant() != Variant::RFC4122
        || uuid.get_version() != Some(Version::SortRand)
    {
        return Err(WorkerProfileValidationError::InvalidUuid(field));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{
        BootstrapClaims, BootstrapId, BootstrapSigningKey, BootstrapToken, CapacityError,
        ContainerImage, CpuMillis, LaunchId, ManagedPoolId, ManagedPoolRequest, ManagedProvider,
        ManagedReusePolicy, ManagedRuntime, ManagedWorker, ManagedWorkerLifecycle, MemoryMib,
        ModalWorkerProfile, NetworkPolicy, PoolCapacity, ProfileDigest, RegionName,
        SecretBindingName, VastAiProviderProfile, WorkerProfile, WorkerProfileId,
        WorkerProfileValidationError, WorkerTimeoutSeconds,
    };
    use super::{CudaVersion, NonZeroU8, NonZeroU16, NonZeroU32, NonZeroU64};
    use crate::{CapabilityDigest, Sha256Digest, WorkQueueId, WorkerId};
    use serde_json::json;

    fn profile(limit: u16) -> WorkerProfile {
        WorkerProfile {
            profile_id: WorkerProfileId::new("modal-cpu").unwrap(),
            provider: ManagedProvider::Modal(ModalWorkerProfile {
                app_name: "cloudeck-workers".to_owned(),
                runtime: ManagedRuntime::Sandbox,
                region: RegionName::new("us-east").unwrap(),
            }),
            image: ContainerImage::new(
                "registry.example/worker",
                "1".repeat(64).parse::<Sha256Digest>().unwrap(),
            )
            .unwrap(),
            command: vec!["/usr/local/bin/worker".to_owned()],
            cpu_millis: CpuMillis::new(2_000).unwrap(),
            memory_mib: MemoryMib::new(4096).unwrap(),
            timeout_seconds: WorkerTimeoutSeconds::new(3600).unwrap(),
            network: NetworkPolicy::Egress,
            registry_auth_secret: None,
            allowed_secrets: BTreeSet::new(),
            capacity_limit: PoolCapacity::new(limit).unwrap(),
            capability_digest: CapabilityDigest::from_sha256([7; 32]),
        }
    }

    #[test]
    fn pool_capacity_is_explicit_and_bounded_by_the_profile() {
        let profile = profile(4);
        let request = ManagedPoolRequest {
            pool_id: ManagedPoolId::new(),
            queue_id: "01912345-6789-7abc-8def-0123456789ab"
                .parse::<WorkQueueId>()
                .unwrap(),
            profile_id: profile.profile_id.clone(),
            profile_digest: profile.validate().unwrap(),
            capacity: PoolCapacity::new(5).unwrap(),
            reuse: ManagedReusePolicy::QueueLifetime,
            spend_cap_cents: None,
        };

        assert!(matches!(
            request.validate_for(&profile),
            Err(CapacityError::AboveProfileLimit {
                requested: 5,
                maximum: 4
            })
        ));

        // the helper profile is Modal, whose spend no pool meters
        let capped = ManagedPoolRequest {
            capacity: PoolCapacity::new(4).unwrap(),
            spend_cap_cents: NonZeroU64::new(500),
            ..request.clone()
        };
        assert!(matches!(
            capped.validate_for(&profile),
            Err(CapacityError::SpendCapUnsupported)
        ));
        let uncapped = ManagedPoolRequest {
            spend_cap_cents: None,
            ..capped
        };
        assert!(uncapped.validate_for(&profile).is_ok());
    }

    #[test]
    fn profile_digest_changes_with_launch_policy() {
        let sandbox = profile(4);
        let mut vm = sandbox.clone();
        let ManagedProvider::Modal(modal) = &mut vm.provider else {
            unreachable!("profile helper always creates a Modal profile");
        };
        modal.runtime = ManagedRuntime::VmSandbox;

        assert_ne!(
            ProfileDigest::for_profile(&sandbox).unwrap(),
            ProfileDigest::for_profile(&vm).unwrap()
        );
    }

    #[test]
    fn registry_authentication_is_digest_bound_and_not_worker_visible() {
        let public = profile(4);
        let mut private = public.clone();
        private.registry_auth_secret = Some(super::SecretBindingName::new("registry").unwrap());

        assert_ne!(
            ProfileDigest::for_profile(&public).unwrap(),
            ProfileDigest::for_profile(&private).unwrap()
        );
        assert!(private.validate().is_ok());

        private.allowed_secrets.insert(
            private
                .registry_auth_secret
                .clone()
                .expect("private profile has registry authentication"),
        );
        assert!(matches!(
            private.validate(),
            Err(super::WorkerProfileValidationError::RegistrySecretExposed)
        ));
    }

    #[test]
    fn managed_id_parsers_reject_non_v7_uuids() {
        assert!(
            "00000000-0000-0000-0000-000000000000"
                .parse::<ManagedPoolId>()
                .is_err()
        );
    }

    #[test]
    fn bootstrap_signature_binds_every_claim_and_debug_is_redacted() {
        let profile = profile(1);
        let claims = BootstrapClaims {
            queue_id: "01912345-6789-7abc-8def-0123456789ab".parse().unwrap(),
            pool_id: ManagedPoolId::new(),
            worker_id: WorkerId::new("worker-0").unwrap(),
            launch_id: LaunchId::new(),
            profile_digest: profile.validate().unwrap(),
            expires_at_unix_seconds: 1234,
            bootstrap_id: BootstrapId::new().unwrap(),
        };
        let key = BootstrapSigningKey::new([7_u8; 32]).unwrap();
        let token = key.sign(&claims).unwrap();

        assert_eq!(key.verify(&token).unwrap(), claims);
        assert_eq!(format!("{token:?}"), "BootstrapToken([REDACTED])");

        let mut changed = token.expose().as_bytes().to_vec();
        let index = changed.len() / 2;
        changed[index] = if changed[index] == b'a' { b'b' } else { b'a' };
        let changed = BootstrapToken::parse(String::from_utf8(changed).unwrap()).unwrap();
        assert!(key.verify(&changed).is_err());
    }

    #[test]
    fn modal_profile_wire_and_digest_match_the_legacy_golden_values() {
        let profile = profile(4);
        let wire = serde_json::to_string(&profile).unwrap();

        assert_eq!(
            wire,
            concat!(
                r#"{"profile_id":"modal-cpu","provider":{"provider":"modal","app_name":"cloudeck-workers","runtime":"sandbox","region":"us-east"},"#,
                r#""image":{"repository":"registry.example/worker","digest":"1111111111111111111111111111111111111111111111111111111111111111"},"#,
                r#""command":["/usr/local/bin/worker"],"cpu_millis":2000,"memory_mib":4096,"#,
                r#""timeout_seconds":3600,"network":"egress","registry_auth_secret":null,"#,
                r#""allowed_secrets":[],"capacity_limit":4,"capability_digest":"0707070707070707070707070707070707070707070707070707070707070707"}"#
            )
        );
        assert_eq!(
            profile.validate().unwrap().digest().to_string(),
            "a39d1508708bb62b05b7465963feeafcb274a4b3434489d462d0432c04157ca0"
        );

        let decoded: WorkerProfile = serde_json::from_str(&wire).unwrap();
        assert_eq!(serde_json::to_string(&decoded).unwrap(), wire);
    }

    fn vast_profile() -> WorkerProfile {
        let mut vast = profile(4);
        // the shared helper already selects public egress, which is the only
        // policy a Vast.ai profile accepts
        vast.provider = ManagedProvider::vast_ai(VastAiProviderProfile {
            gpu_name: "RTX_4090".to_owned(),
            num_gpus: NonZeroU8::new(2).unwrap(),
            min_reliability_percent: 98,
            max_hourly_price_cents: NonZeroU32::new(75).unwrap(),
            disk_gb: NonZeroU16::new(64).unwrap(),
            min_cuda: Some("12.8".parse().unwrap()),
            geolocations: BTreeSet::from(["US".to_owned(), "DE".to_owned()]),
            verified_only: true,
        });
        vast
    }

    #[test]
    fn vast_profiles_use_a_typed_wire_shape_and_require_public_egress() {
        let vast = vast_profile();
        assert!(vast.validate().is_ok());

        let wire = serde_json::to_string(&vast).unwrap();
        assert!(wire.contains(r#""provider":{"provider":"vast_ai","#));
        assert_eq!(
            serde_json::to_value(&vast.provider).unwrap(),
            json!({
                "provider": "vast_ai",
                "gpu_name": "RTX_4090",
                "num_gpus": 2,
                "min_reliability_percent": 98,
                "max_hourly_price_cents": 75,
                "disk_gb": 64,
                "min_cuda": "12.8",
                "geolocations": ["DE", "US"],
                "verified_only": true
            })
        );
        let decoded: WorkerProfile = serde_json::from_str(&wire).unwrap();
        assert_eq!(serde_json::to_string(&decoded).unwrap(), wire);

        // an isolated worker could never reach its bootstrap URL, so no profile may ask for one
        let isolated = wire.replace("\"network\":\"egress\"", "\"network\":\"isolated\"");
        assert_ne!(isolated, wire);
        assert!(serde_json::from_str::<WorkerProfile>(&isolated).is_err());
    }

    #[test]
    fn cuda_versions_accept_only_a_major_and_minor_pair() {
        let cuda = "12.8".parse::<CudaVersion>().unwrap();
        assert_eq!((cuda.major(), cuda.minor()), (12, 8));
        assert_eq!(serde_json::to_value(cuda).unwrap(), json!("12.8"));
        assert_eq!(
            serde_json::from_value::<CudaVersion>(json!("12.8")).unwrap(),
            cuda
        );

        for invalid in ["12", "12.8.1", "12.10", "a.b"] {
            assert!(invalid.parse::<CudaVersion>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn vast_offer_filters_reject_unmatchable_bounds() {
        let mut vast = vast_profile();
        let ManagedProvider::VastAi(settings) = &mut vast.provider else {
            unreachable!("helper always creates a Vast.ai profile");
        };
        settings.geolocations = BTreeSet::from(["usa".to_owned()]);
        assert!(matches!(
            vast.validate(),
            Err(WorkerProfileValidationError::InvalidProviderProfile(
                "Vast.ai"
            ))
        ));

        let mut vast = vast_profile();
        let ManagedProvider::VastAi(settings) = &mut vast.provider else {
            unreachable!("helper always creates a Vast.ai profile");
        };
        settings.min_reliability_percent = 101;
        assert!(matches!(
            vast.validate(),
            Err(WorkerProfileValidationError::InvalidProviderProfile(
                "Vast.ai"
            ))
        ));
    }

    const QUEUE_ID: &str = "01912345-6789-7abc-8def-0123456789ab";
    const POOL_ID: &str = "01912345-6789-7abc-8def-0123456789ac";
    const LAUNCH_ID: &str = "01912345-6789-7abc-8def-0123456789ad";

    fn pool_request(spend_cap_cents: Option<u64>) -> ManagedPoolRequest {
        let profile = profile(4);
        ManagedPoolRequest {
            pool_id: POOL_ID.parse().unwrap(),
            queue_id: QUEUE_ID.parse().unwrap(),
            profile_id: profile.profile_id.clone(),
            profile_digest: profile.validate().unwrap(),
            capacity: PoolCapacity::new(2).unwrap(),
            reuse: ManagedReusePolicy::SingleLease,
            spend_cap_cents: spend_cap_cents.map(|cents| NonZeroU64::new(cents).unwrap()),
        }
    }

    const LEGACY_POOL_REQUEST: &str = concat!(
        r#"{"pool_id":"01912345-6789-7abc-8def-0123456789ac","#,
        r#""queue_id":"01912345-6789-7abc-8def-0123456789ab","profile_id":"modal-cpu","#,
        r#""profile_digest":"a39d1508708bb62b05b7465963feeafcb274a4b3434489d462d0432c04157ca0","#,
        r#""capacity":2,"reuse":"single_lease","service":null}"#
    );

    #[test]
    fn pool_requests_without_a_spend_cap_keep_their_legacy_bytes() {
        let request = pool_request(None);

        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            LEGACY_POOL_REQUEST
        );
        assert_eq!(
            serde_json::from_str::<ManagedPoolRequest>(LEGACY_POOL_REQUEST).unwrap(),
            request
        );
        let omitted = LEGACY_POOL_REQUEST.replace(r#","service":null"#, "");
        assert_eq!(
            serde_json::from_str::<ManagedPoolRequest>(&omitted).unwrap(),
            request
        );
    }

    #[test]
    fn pool_requests_carry_an_optional_spend_cap() {
        let request = pool_request(Some(2_500));
        let wire = serde_json::to_string(&request).unwrap();

        assert_eq!(
            wire,
            LEGACY_POOL_REQUEST.replace(
                r#""service":null}"#,
                r#""service":null,"spend_cap_cents":2500}"#
            )
        );
        assert_eq!(
            serde_json::from_str::<ManagedPoolRequest>(&wire).unwrap(),
            request
        );
        let zero = LEGACY_POOL_REQUEST.replace(r#""service":null}"#, r#""spend_cap_cents":0}"#);
        assert!(serde_json::from_str::<ManagedPoolRequest>(&zero).is_err());
    }

    #[test]
    fn pool_requests_refuse_service_workers_and_unknown_fields() {
        let service = LEGACY_POOL_REQUEST.replace(
            r#""service":null"#,
            r#""service":{"protocol":"tcp","port":8080,"readiness":{"kind":"tcp","deadline_seconds":60}}"#,
        );
        let error = serde_json::from_str::<ManagedPoolRequest>(&service).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("managed service workers are not supported"),
            "{error}"
        );

        let unknown = LEGACY_POOL_REQUEST.replace(r#""service":null"#, r#""burst":true"#);
        assert!(serde_json::from_str::<ManagedPoolRequest>(&unknown).is_err());
    }

    #[test]
    fn managed_workers_keep_a_null_service_endpoint_on_the_wire() {
        let worker = ManagedWorker {
            worker_id: WorkerId::new("worker-0").unwrap(),
            launch_id: LAUNCH_ID.parse::<LaunchId>().unwrap(),
            lifecycle: ManagedWorkerLifecycle::Requested,
            last_failure: None,
        };
        let legacy = json!({
            "worker_id": "worker-0",
            "launch_id": LAUNCH_ID,
            "lifecycle": {"state": "requested"},
            "service_endpoint": null,
            "last_failure": null
        });

        assert_eq!(serde_json::to_value(&worker).unwrap(), legacy);
        assert_eq!(
            serde_json::from_value::<ManagedWorker>(legacy.clone()).unwrap(),
            worker
        );
        let mut endpoint = legacy;
        endpoint["service_endpoint"] = json!({
            "protocol": "http",
            "host": "fd00::5",
            "port": 8080,
            "ready_at_unix_seconds": 1786406400
        });
        assert!(serde_json::from_value::<ManagedWorker>(endpoint).is_err());
    }

    #[test]
    fn retired_private_ipv6_profiles_no_longer_parse() {
        let wire = serde_json::to_string(&profile(4)).unwrap().replace(
            r#""network":"egress""#,
            r#""network":"egress_private_ipv6""#,
        );

        assert!(serde_json::from_str::<WorkerProfile>(&wire).is_err());
    }

    #[test]
    fn vast_profiles_refuse_worker_secrets_but_allow_a_registry_login() {
        let mut vast = vast_profile();
        vast.allowed_secrets
            .insert(SecretBindingName::new("HF_TOKEN").unwrap());
        assert!(matches!(
            vast.validate(),
            Err(WorkerProfileValidationError::UntrustedSecrets)
        ));

        let mut private = vast_profile();
        private.registry_auth_secret = Some(SecretBindingName::new("REGISTRY").unwrap());
        assert!(private.validate().is_ok());

        // the same names stay legal on Modal, which resolves them on its own side
        let mut modal = profile(4);
        modal
            .allowed_secrets
            .insert(SecretBindingName::new("HF_TOKEN").unwrap());
        assert!(modal.validate().is_ok());
    }

    #[test]
    fn vast_profiles_refuse_images_the_untrusted_boot_cannot_pin() {
        let mut vast = vast_profile();
        vast.image.repository = "Registry.Example/Worker".to_owned();

        assert!(matches!(
            vast.validate(),
            Err(WorkerProfileValidationError::InvalidProviderProfile(
                "Vast.ai"
            ))
        ));
    }
}
