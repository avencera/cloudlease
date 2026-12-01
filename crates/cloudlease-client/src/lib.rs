//! Authenticated worker and operator client for cloudlease work protocols v2 and v3
//!
//! This crate owns HTTP limits, transient retry policy, one-time managed
//! bootstrap exchange, capability handshake, and typed work actions. Callers
//! retain each mutation request until they receive a final response, so an
//! uncertain delivery replays the same identity instead of creating a second
//! mutation.

#![deny(missing_docs)]
#![forbid(unsafe_code)]

use std::{
    env, fmt,
    net::IpAddr,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use cloudlease_queue::{
    AcceptedCapability, ActiveLeaseIdentity, ArtifactAccessResolution, ArtifactAccessSpec,
    CancelQueueRequest, ClaimOutcome, ClaimWorkRequest, CompleteLeaseRequest, CompletionOutcome,
    ExternalQueueInitializationRequest, FailLeaseRequest, FailureOutcome, HeartbeatRequest,
    MAX_QUEUE_OVERVIEW_PAGE_LIMIT, ManagedPoolId, ManagedPoolStatus,
    ManagedQueueInitializationRequest, MutationId, MutationReceipt, OperatorStatus,
    PublishWorkerObservationRequest, QueueDefinition, QueueIdentity, QueueInitializationResponse,
    QueueOverviewPage, QueueSummary, QueueSummaryRequest, RenewLeaseRequest, RenewalOutcome,
    ResolveArtifactAccessRequest, StoredWorkerProfile, UnitResultPage, UnitResultsRequest,
    WorkAction, WorkErrorCode, WorkHandshakeRequest, WorkHandshakeResponse, WorkHandshakeResult,
    WorkProtocolError, WorkProtocolRequest, WorkProtocolResponse, WorkProtocolValueError,
    WorkProtocolVersion, WorkQueueId, WorkResult, WorkerId, WorkerProfile, WorkerProfileId,
};
use reqwest::{
    Method, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue, RETRY_AFTER},
    redirect,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;
use tokio::time::sleep;
use url::Url;

/// Managed bootstrap endpoint environment variable
pub const BOOTSTRAP_URL_ENV: &str = "CLOUDECK_BOOTSTRAP_URL";
/// Signed one-time bootstrap token environment variable
pub const BOOTSTRAP_TOKEN_ENV: &str = "CLOUDECK_BOOTSTRAP_TOKEN";
/// Queue identity environment variable
pub const WORK_QUEUE_ID_ENV: &str = "CLOUDECK_WORK_QUEUE_ID";
/// Stable worker identity environment variable
pub const WORKER_ID_ENV: &str = "CLOUDECK_WORKER_ID";
/// External worker API base URL environment variable
pub const API_BASE_URL_ENV: &str = "CLOUDECK_API_BASE_URL";
/// External worker queue credential environment variable
pub const WORK_CREDENTIAL_ENV: &str = "CLOUDECK_WORK_CREDENTIAL";

const MIN_CREDENTIAL_BYTES: usize = 32;
const MAX_CREDENTIAL_BYTES: usize = 256;
const MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_ATTEMPTS: u8 = 5;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

/// Validated bearer credential with redacted debug output
#[derive(Clone, PartialEq, Eq)]
pub struct WorkCredential(String);

impl WorkCredential {
    /// Validates visible bounded bearer text
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidWorkCredential> {
        let value = value.into();
        if !(MIN_CREDENTIAL_BYTES..=MAX_CREDENTIAL_BYTES).contains(&value.len())
            || !value.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(InvalidWorkCredential);
        }
        Ok(Self(value))
    }

    fn header(&self) -> Result<HeaderValue, InvalidWorkCredential> {
        let mut value = HeaderValue::from_str(&format!("Bearer {}", self.0))
            .map_err(|_| InvalidWorkCredential)?;
        value.set_sensitive(true);
        Ok(value)
    }
}

impl fmt::Debug for WorkCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("WorkCredential([REDACTED])")
    }
}

/// Bearer credential is outside the supported size or character policy
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("cloudlease credential must contain 32..=256 visible ASCII bytes")]
pub struct InvalidWorkCredential;

/// Exact queue endpoint and authority used by a client
#[derive(Clone)]
pub struct WorkEndpoint {
    api_base_url: Url,
    queue_id: WorkQueueId,
    credential: WorkCredential,
    protocol_version: Arc<OnceLock<WorkProtocolVersion>>,
}

/// Deployment authority selected for one control-plane endpoint
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlAuthority {
    /// May create immutable profiles and queues
    Administrator,
    /// May inspect and cancel existing work
    Operator,
}

/// Validated cloudlease control-plane endpoint and bounded bearer authority
#[derive(Clone)]
pub struct ControlEndpoint {
    api_base_url: Url,
    credential: WorkCredential,
    authority: ControlAuthority,
}

impl ControlEndpoint {
    /// Constructs an HTTPS administrator endpoint
    pub fn administrator(
        api_base_url: Url,
        credential: WorkCredential,
    ) -> Result<Self, WorkClientError> {
        Self::new(api_base_url, credential, ControlAuthority::Administrator)
    }

    /// Constructs an HTTPS operator endpoint
    pub fn operator(
        api_base_url: Url,
        credential: WorkCredential,
    ) -> Result<Self, WorkClientError> {
        Self::new(api_base_url, credential, ControlAuthority::Operator)
    }

    fn new(
        api_base_url: Url,
        credential: WorkCredential,
        authority: ControlAuthority,
    ) -> Result<Self, WorkClientError> {
        validate_base_url(&api_base_url, false)?;
        Ok(Self {
            api_base_url: normalized_base(api_base_url),
            credential,
            authority,
        })
    }

    fn require_administrator(&self) -> Result<(), WorkClientError> {
        if self.authority != ControlAuthority::Administrator {
            return Err(WorkClientError::WrongControlAuthority);
        }
        Ok(())
    }

    fn require_operator(&self) -> Result<(), WorkClientError> {
        if self.authority != ControlAuthority::Operator {
            return Err(WorkClientError::WrongOperatorAuthority);
        }
        Ok(())
    }

    fn url(&self, path: &str) -> Result<Url, WorkClientError> {
        self.api_base_url
            .join(path.trim_start_matches('/'))
            .map_err(WorkClientError::InvalidUrl)
    }
}

impl fmt::Debug for ControlEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ControlEndpoint")
            .field("api_base_url", &self.api_base_url)
            .field("credential", &self.credential)
            .field("authority", &self.authority)
            .finish()
    }
}

impl WorkEndpoint {
    /// Constructs an HTTPS endpoint for one exact queue
    pub fn new(
        api_base_url: Url,
        queue_id: WorkQueueId,
        credential: WorkCredential,
    ) -> Result<Self, WorkClientError> {
        validate_base_url(&api_base_url, false)?;
        Ok(Self {
            api_base_url: normalized_base(api_base_url),
            queue_id,
            credential,
            protocol_version: Arc::new(OnceLock::new()),
        })
    }

    /// Constructs an HTTPS endpoint pinned to an explicit protocol version
    pub fn new_with_protocol_version(
        api_base_url: Url,
        queue_id: WorkQueueId,
        credential: WorkCredential,
        protocol_version: WorkProtocolVersion,
    ) -> Result<Self, WorkClientError> {
        let endpoint = Self::new(api_base_url, queue_id, credential)?;
        endpoint.pin_protocol_version(protocol_version)?;
        Ok(endpoint)
    }

    /// Constructs an HTTP endpoint restricted to a loopback development host
    pub fn loopback_http(
        api_base_url: Url,
        queue_id: WorkQueueId,
        credential: WorkCredential,
    ) -> Result<Self, WorkClientError> {
        validate_base_url(&api_base_url, true)?;
        Ok(Self {
            api_base_url: normalized_base(api_base_url),
            queue_id,
            credential,
            protocol_version: Arc::new(OnceLock::new()),
        })
    }

    /// Constructs a loopback HTTP endpoint pinned to an explicit protocol
    /// version
    pub fn loopback_http_with_protocol_version(
        api_base_url: Url,
        queue_id: WorkQueueId,
        credential: WorkCredential,
        protocol_version: WorkProtocolVersion,
    ) -> Result<Self, WorkClientError> {
        let endpoint = Self::loopback_http(api_base_url, queue_id, credential)?;
        endpoint.pin_protocol_version(protocol_version)?;
        Ok(endpoint)
    }

    /// Returns the exact queue identity
    #[must_use]
    pub const fn queue_id(&self) -> &WorkQueueId {
        &self.queue_id
    }

    /// Returns the negotiated protocol version, or the v3 default before a
    /// handshake has selected one
    #[must_use]
    pub fn protocol_version(&self) -> WorkProtocolVersion {
        self.protocol_version
            .get()
            .copied()
            .unwrap_or(WorkProtocolVersion::V3)
    }

    /// Returns the protocol version selected by a successful handshake
    #[must_use]
    pub fn negotiated_protocol_version(&self) -> Option<WorkProtocolVersion> {
        self.protocol_version.get().copied()
    }

    fn pin_protocol_version(&self, version: WorkProtocolVersion) -> Result<(), WorkClientError> {
        match self.protocol_version.get() {
            Some(selected) if *selected != version => {
                Err(WorkClientError::ProtocolVersionConflict {
                    expected: *selected,
                    actual: version,
                })
            }
            Some(_) => Ok(()),
            None => self.protocol_version.set(version).map_err(|_| {
                WorkClientError::ProtocolVersionConflict {
                    expected: self.protocol_version(),
                    actual: version,
                }
            }),
        }
    }

    fn url(&self, path: &str) -> Result<Url, WorkClientError> {
        self.api_base_url
            .join(path.trim_start_matches('/'))
            .map_err(WorkClientError::InvalidUrl)
    }
}

impl fmt::Debug for WorkEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WorkEndpoint")
            .field("api_base_url", &self.api_base_url)
            .field("queue_id", &self.queue_id)
            .field("credential", &self.credential)
            .field("protocol_version", &self.protocol_version())
            .finish()
    }
}

/// One authenticated worker session pinned to the protocol selected by its
/// capability handshake
#[derive(Clone)]
pub struct WorkSession {
    client: WorkClient,
    endpoint: WorkEndpoint,
    accepted: AcceptedCapability,
    protocol_version: WorkProtocolVersion,
}

impl WorkSession {
    /// Returns the endpoint bound to this session
    #[must_use]
    pub const fn endpoint(&self) -> &WorkEndpoint {
        &self.endpoint
    }

    /// Returns the accepted capability identity
    #[must_use]
    pub const fn accepted_capability(&self) -> &AcceptedCapability {
        &self.accepted
    }

    /// Returns the one protocol version used by every work request
    #[must_use]
    pub const fn protocol_version(&self) -> WorkProtocolVersion {
        self.protocol_version
    }

    /// Registers or replays one worker registration
    pub async fn register(
        &self,
        request: cloudlease_queue::RegisterWorkerRequest,
    ) -> Result<MutationReceipt, WorkClientError> {
        self.client.register(&self.endpoint, request).await
    }

    /// Claims or replays one exact claim mutation
    pub async fn claim(&self, request: ClaimWorkRequest) -> Result<ClaimOutcome, WorkClientError> {
        self.client.claim(&self.endpoint, request).await
    }

    /// Renews or replays one exact active-lease mutation
    pub async fn renew(
        &self,
        request: RenewLeaseRequest,
    ) -> Result<RenewalOutcome, WorkClientError> {
        self.client.renew(&self.endpoint, request).await
    }

    /// Renews or replays one active-lease mutation without retrying past a
    /// local delivery deadline
    pub async fn renew_within(
        &self,
        request: RenewLeaseRequest,
        deadline: Option<Instant>,
    ) -> Result<RenewalOutcome, WorkClientError> {
        self.client
            .renew_within(&self.endpoint, request, deadline)
            .await
    }

    /// Completes or replays one exact active-lease mutation
    pub async fn complete(
        &self,
        request: CompleteLeaseRequest,
    ) -> Result<CompletionOutcome, WorkClientError> {
        self.client.complete(&self.endpoint, request).await
    }

    /// Fails or replays one exact active-lease mutation
    pub async fn fail(&self, request: FailLeaseRequest) -> Result<FailureOutcome, WorkClientError> {
        self.client.fail(&self.endpoint, request).await
    }

    /// Sends or replays one worker heartbeat
    pub async fn heartbeat(
        &self,
        request: HeartbeatRequest,
    ) -> Result<MutationReceipt, WorkClientError> {
        self.client.heartbeat(&self.endpoint, request).await
    }

    /// Sends or replays one worker telemetry and log observation
    pub async fn publish_observation(
        &self,
        request: PublishWorkerObservationRequest,
    ) -> Result<MutationReceipt, WorkClientError> {
        self.client
            .publish_observation(&self.endpoint, request)
            .await
    }

    /// Reads the aggregate state of the endpoint queue
    pub async fn queue_summary(
        &self,
        request: QueueSummaryRequest,
    ) -> Result<QueueSummary, WorkClientError> {
        self.client.queue_summary(&self.endpoint, request).await
    }

    /// Resolves one exact queue-declared artifact for the active lease
    pub async fn resolve_artifact_access(
        &self,
        request: ResolveArtifactAccessRequest,
    ) -> Result<ArtifactAccessResolution, WorkClientError> {
        self.client
            .resolve_artifact_access(&self.endpoint, request)
            .await
    }

    /// Resolves one artifact using the active lease, declaration, and
    /// caller-owned mutation identity
    pub async fn resolve_artifact_access_for(
        &self,
        lease: ActiveLeaseIdentity,
        spec: ArtifactAccessSpec,
        mutation_id: MutationId,
    ) -> Result<ArtifactAccessResolution, WorkClientError> {
        self.client
            .resolve_artifact_access_for(&self.endpoint, lease, spec, mutation_id)
            .await
    }

    /// Resolves one artifact without retrying transport delivery past a local
    /// lease deadline
    pub async fn resolve_artifact_access_within(
        &self,
        request: ResolveArtifactAccessRequest,
        deadline: Option<Instant>,
    ) -> Result<ArtifactAccessResolution, WorkClientError> {
        self.client
            .resolve_artifact_access_within(&self.endpoint, request, deadline)
            .await
    }

    /// Resolves one artifact with a bounded local delivery deadline
    pub async fn resolve_artifact_access_for_within(
        &self,
        lease: ActiveLeaseIdentity,
        spec: ArtifactAccessSpec,
        mutation_id: MutationId,
        deadline: Option<Instant>,
    ) -> Result<ArtifactAccessResolution, WorkClientError> {
        self.client
            .resolve_artifact_access_for_within(&self.endpoint, lease, spec, mutation_id, deadline)
            .await
    }

    /// Executes one typed action using this session's pinned version
    pub async fn execute(&self, action: WorkAction) -> Result<WorkResult, WorkClientError> {
        self.client.execute(&self.endpoint, action).await
    }
}

impl fmt::Debug for WorkSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WorkSession")
            .field("endpoint", &self.endpoint)
            .field("accepted", &self.accepted)
            .finish()
    }
}

/// Environment input for one managed bootstrap exchange
///
/// Debug output is redacted because this value contains the signed token.
pub struct ManagedBootstrap {
    /// Public bootstrap endpoint
    pub bootstrap_url: Url,
    /// Queue bound into the signed token
    pub queue_id: WorkQueueId,
    /// Worker bound into the signed token
    pub worker_id: WorkerId,
    token: String,
}

impl ManagedBootstrap {
    /// Loads the four provider-injected bootstrap variables
    pub fn from_env() -> Result<Self, WorkClientError> {
        let bootstrap_url = required_env(BOOTSTRAP_URL_ENV)?
            .parse::<Url>()
            .map_err(WorkClientError::InvalidUrl)?;
        validate_absolute_https(&bootstrap_url)?;
        let queue_id = required_env(WORK_QUEUE_ID_ENV)?
            .parse()
            .map_err(|_| WorkClientError::InvalidEnvironment(WORK_QUEUE_ID_ENV))?;
        let worker_id = WorkerId::new(required_env(WORKER_ID_ENV)?)
            .map_err(|_| WorkClientError::InvalidEnvironment(WORKER_ID_ENV))?;
        let token = required_env(BOOTSTRAP_TOKEN_ENV)?;
        if token.len() > 4096 || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(WorkClientError::InvalidEnvironment(BOOTSTRAP_TOKEN_ENV));
        }
        Ok(Self {
            bootstrap_url,
            queue_id,
            worker_id,
            token,
        })
    }
}

impl fmt::Debug for ManagedBootstrap {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ManagedBootstrap")
            .field("bootstrap_url", &self.bootstrap_url)
            .field("queue_id", &self.queue_id)
            .field("worker_id", &self.worker_id)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// Result of a one-time bootstrap exchange
pub struct BootstrappedWorker {
    /// Exact worker identity accepted by cloudlease
    pub worker_id: WorkerId,
    /// Queue endpoint holding the worker-specific runtime credential
    pub endpoint: WorkEndpoint,
}

/// External worker identity and queue authority loaded from its deployment environment
pub struct ExternalWorker {
    /// Stable queue-scoped worker identity
    pub worker_id: WorkerId,
    /// Exact queue endpoint and credential
    pub endpoint: WorkEndpoint,
}

impl ExternalWorker {
    /// Loads and validates the four external-worker environment variables
    pub fn from_env() -> Result<Self, WorkClientError> {
        let api_base_url = required_env(API_BASE_URL_ENV)?
            .parse::<Url>()
            .map_err(WorkClientError::InvalidUrl)?;
        let queue_id = required_env(WORK_QUEUE_ID_ENV)?
            .parse::<WorkQueueId>()
            .map_err(|_| WorkClientError::InvalidEnvironment(WORK_QUEUE_ID_ENV))?;
        let worker_id = WorkerId::new(required_env(WORKER_ID_ENV)?)
            .map_err(|_| WorkClientError::InvalidEnvironment(WORKER_ID_ENV))?;
        let credential = WorkCredential::new(required_env(WORK_CREDENTIAL_ENV)?)
            .map_err(WorkClientError::InvalidCredential)?;
        let endpoint = WorkEndpoint::new(api_base_url, queue_id, credential)?;

        Ok(Self {
            worker_id,
            endpoint,
        })
    }
}

/// Bounded HTTP client for cloudlease worker and operator operations
#[derive(Clone)]
pub struct WorkClient {
    http: reqwest::Client,
}

impl WorkClient {
    /// Constructs a client with bounded time and no redirects
    pub fn new() -> Result<Self, WorkClientError> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(redirect::Policy::none())
            .build()
            .map_err(WorkClientError::Build)?;
        Ok(Self { http })
    }

    /// Exchanges a signed one-time token for worker-specific runtime authority
    pub async fn bootstrap(
        &self,
        bootstrap: ManagedBootstrap,
    ) -> Result<BootstrappedWorker, WorkClientError> {
        #[derive(Serialize)]
        struct Request<'a> {
            queue_id: &'a WorkQueueId,
            bootstrap_token: &'a str,
        }
        #[derive(Deserialize)]
        struct Response {
            queue_id: WorkQueueId,
            worker_id: WorkerId,
            worker_token: String,
        }

        let api_base_url = bootstrap_api_base(&bootstrap.bootstrap_url)?;
        let response: Response = self
            .post_json(
                bootstrap.bootstrap_url,
                None,
                &Request {
                    queue_id: &bootstrap.queue_id,
                    bootstrap_token: &bootstrap.token,
                },
            )
            .await?;
        if response.queue_id != bootstrap.queue_id || response.worker_id != bootstrap.worker_id {
            return Err(WorkClientError::IdentityMismatch);
        }
        let credential = WorkCredential::new(response.worker_token)
            .map_err(WorkClientError::InvalidCredential)?;
        let endpoint = WorkEndpoint::new(api_base_url, response.queue_id, credential)?;
        Ok(BootstrappedWorker {
            worker_id: response.worker_id,
            endpoint,
        })
    }

    /// Creates or confirms one immutable worker profile
    pub async fn put_worker_profile(
        &self,
        endpoint: &ControlEndpoint,
        profile: &WorkerProfile,
    ) -> Result<StoredWorkerProfile, WorkClientError> {
        endpoint.require_administrator()?;
        self.send_json(
            Method::POST,
            endpoint.url("v1/worker-profiles")?,
            Some(&endpoint.credential),
            Some(profile),
        )
        .await
    }

    /// Gets one exact immutable worker profile
    pub async fn worker_profile(
        &self,
        endpoint: &ControlEndpoint,
        profile_id: &WorkerProfileId,
    ) -> Result<StoredWorkerProfile, WorkClientError> {
        self.send_json::<(), _>(
            Method::GET,
            endpoint.url(&format!("v1/worker-profiles/{profile_id}"))?,
            Some(&endpoint.credential),
            None,
        )
        .await
    }

    /// Atomically creates or confirms one managed queue and its explicit pool
    pub async fn create_managed_queue(
        &self,
        endpoint: &ControlEndpoint,
        request: &ManagedQueueInitializationRequest,
    ) -> Result<QueueInitializationResponse, WorkClientError> {
        endpoint.require_administrator()?;
        self.send_json(
            Method::POST,
            endpoint.url("v1/managed-queues")?,
            Some(&endpoint.credential),
            Some(request),
        )
        .await
    }

    /// Atomically creates or confirms one external-worker queue
    pub async fn create_external_queue(
        &self,
        endpoint: &ControlEndpoint,
        request: &ExternalQueueInitializationRequest,
    ) -> Result<QueueInitializationResponse, WorkClientError> {
        endpoint.require_administrator()?;
        self.send_json(
            Method::POST,
            endpoint.url("v1/queues")?,
            Some(&endpoint.credential),
            Some(request),
        )
        .await
    }

    /// Gets the authoritative status of one queue
    pub async fn queue_status(
        &self,
        endpoint: &ControlEndpoint,
        queue_id: &WorkQueueId,
    ) -> Result<OperatorStatus, WorkClientError> {
        let mut url = endpoint.url("v1/status")?;
        url.query_pairs_mut()
            .append_pair("queue_id", queue_id.as_str());
        self.send_json::<(), _>(Method::GET, url, Some(&endpoint.credential), None)
            .await
    }

    /// Gets one bounded page of compact queue statuses in catalog order
    pub async fn queue_overviews(
        &self,
        endpoint: &ControlEndpoint,
        limit: u16,
        before_queue_id: Option<&WorkQueueId>,
    ) -> Result<QueueOverviewPage, WorkClientError> {
        endpoint.require_operator()?;
        validate_queue_overview_limit(limit)?;
        let mut url = endpoint.url("v1/queue-overviews")?;
        url.query_pairs_mut()
            .append_pair("limit", &limit.to_string());
        if let Some(before_queue_id) = before_queue_id {
            url.query_pairs_mut()
                .append_pair("before_queue_id", before_queue_id.as_str());
        }
        self.send_json::<(), _>(Method::GET, url, Some(&endpoint.credential), None)
            .await
    }

    /// Gets the immutable request identity of one durable queue
    pub async fn queue_identity(
        &self,
        endpoint: &ControlEndpoint,
        queue_id: &WorkQueueId,
    ) -> Result<QueueIdentity, WorkClientError> {
        self.send_json::<(), _>(
            Method::GET,
            endpoint.url(&format!("v1/queues/{queue_id}/identity"))?,
            Some(&endpoint.credential),
            None,
        )
        .await
    }

    /// Gets the exact non-secret request stored for one durable queue
    pub async fn queue_definition(
        &self,
        endpoint: &ControlEndpoint,
        queue_id: &WorkQueueId,
    ) -> Result<QueueDefinition, WorkClientError> {
        self.send_json::<(), _>(
            Method::GET,
            endpoint.url(&format!("v1/queues/{queue_id}/definition"))?,
            Some(&endpoint.credential),
            None,
        )
        .await
    }

    /// Registers one existing queue in the catalog and sets its optional operator label
    pub async fn set_queue_label(
        &self,
        endpoint: &ControlEndpoint,
        queue_id: &WorkQueueId,
        label: Option<&str>,
    ) -> Result<(), WorkClientError> {
        endpoint.require_operator()?;
        if let Some(label) = label {
            validate_queue_label(label)?;
        }
        let response: QueueLabelResponse = self
            .send_json(
                Method::PUT,
                endpoint.url(&format!("v1/queues/{queue_id}"))?,
                Some(&endpoint.credential),
                Some(&QueueLabelRequest { label }),
            )
            .await?;
        if response.queue_id != *queue_id || response.label.as_deref() != label {
            return Err(WorkClientError::QueueLabelMismatch);
        }
        Ok(())
    }

    /// Gets the authoritative status and exact-absence state of one managed pool
    pub async fn managed_pool_status(
        &self,
        endpoint: &ControlEndpoint,
        pool_id: &ManagedPoolId,
    ) -> Result<ManagedPoolStatus, WorkClientError> {
        self.send_json::<(), _>(
            Method::GET,
            endpoint.url(&format!("v1/managed-pools/{pool_id}"))?,
            Some(&endpoint.credential),
            None,
        )
        .await
    }

    /// Starts idempotent terminal drain for one managed pool
    pub async fn cancel_managed_pool(
        &self,
        endpoint: &ControlEndpoint,
        pool_id: &ManagedPoolId,
    ) -> Result<ManagedPoolStatus, WorkClientError> {
        self.send_json::<(), _>(
            Method::POST,
            endpoint.url(&format!("v1/managed-pools/{pool_id}/cancel"))?,
            Some(&endpoint.credential),
            None,
        )
        .await
    }

    /// Returns one bounded page of exact retained unit results
    pub async fn unit_results(
        &self,
        endpoint: &ControlEndpoint,
        request: UnitResultsRequest,
    ) -> Result<UnitResultPage, WorkClientError> {
        match self
            .execute_control(endpoint, WorkAction::UnitResults(request))
            .await?
        {
            WorkResult::UnitResults(value) => Ok(value),
            _ => Err(WorkClientError::UnexpectedResult("unit_results")),
        }
    }

    /// Returns one bounded page of unit summaries in manifest order
    pub async fn unit_summaries(
        &self,
        endpoint: &ControlEndpoint,
        request: cloudlease_queue::UnitSummariesRequest,
    ) -> Result<cloudlease_queue::UnitSummaryPage, WorkClientError> {
        match self
            .execute_control(endpoint, WorkAction::UnitSummaries(request))
            .await?
        {
            WorkResult::UnitSummaries(value) => Ok(value),
            _ => Err(WorkClientError::UnexpectedResult("unit_summaries")),
        }
    }

    /// Returns one bounded ascending page of a worker's retained log tail
    pub async fn worker_logs(
        &self,
        endpoint: &ControlEndpoint,
        request: cloudlease_queue::WorkerLogsRequest,
    ) -> Result<cloudlease_queue::WorkerLogPage, WorkClientError> {
        match self
            .execute_control(endpoint, WorkAction::WorkerLogs(request))
            .await?
        {
            WorkResult::WorkerLogs(value) => Ok(value),
            _ => Err(WorkClientError::UnexpectedResult("worker_logs")),
        }
    }

    /// Records monotonic cancellation intent for one queue
    pub async fn cancel_queue(
        &self,
        endpoint: &ControlEndpoint,
        request: CancelQueueRequest,
    ) -> Result<MutationReceipt, WorkClientError> {
        match self
            .execute_control(endpoint, WorkAction::Cancel(request))
            .await?
        {
            WorkResult::Cancelled(value) => Ok(value),
            _ => Err(WorkClientError::UnexpectedResult("cancel")),
        }
    }

    /// Negotiates the exact worker capability document before registration or claim
    pub async fn handshake(
        &self,
        endpoint: &WorkEndpoint,
        request: WorkHandshakeRequest,
    ) -> Result<AcceptedCapability, WorkClientError> {
        if request.queue_id != endpoint.queue_id {
            return Err(WorkClientError::IdentityMismatch);
        }
        if let Some(selected) = endpoint.negotiated_protocol_version()
            && selected != request.version
        {
            return Err(WorkClientError::ProtocolVersionConflict {
                expected: selected,
                actual: request.version,
            });
        }
        let response: WorkHandshakeResponse = self
            .post_json_expected(
                endpoint.url("v1/work/handshake")?,
                Some(&endpoint.credential),
                &request,
                request.version,
            )
            .await?;
        if response.version != request.version {
            return Err(WorkClientError::ProtocolVersionMismatch {
                expected: request.version,
                actual: response.version,
            });
        }
        match response.result {
            WorkHandshakeResult::Accepted(accepted) => {
                let accepted_version = WorkProtocolVersion::try_from(accepted.protocol_version)
                    .map_err(WorkClientError::Protocol)?;
                if accepted_version != request.version {
                    return Err(WorkClientError::ProtocolVersionMismatch {
                        expected: request.version,
                        actual: accepted_version,
                    });
                }
                endpoint.pin_protocol_version(accepted_version)?;
                Ok(accepted)
            }
            WorkHandshakeResult::Error(error) => Err(WorkClientError::Remote(error)),
        }
    }

    /// Performs a capability handshake and returns a version-pinned session
    pub async fn handshake_session(
        &self,
        endpoint: &WorkEndpoint,
        request: WorkHandshakeRequest,
    ) -> Result<WorkSession, WorkClientError> {
        let accepted = self.handshake(endpoint, request).await?;
        Ok(WorkSession {
            client: self.clone(),
            endpoint: endpoint.clone(),
            accepted,
            protocol_version: endpoint.protocol_version(),
        })
    }

    /// Alias for [`Self::handshake_session`]
    pub async fn connect(
        &self,
        endpoint: &WorkEndpoint,
        request: WorkHandshakeRequest,
    ) -> Result<WorkSession, WorkClientError> {
        self.handshake_session(endpoint, request).await
    }

    /// Alias for [`Self::handshake_session`]
    pub async fn session(
        &self,
        endpoint: &WorkEndpoint,
        request: WorkHandshakeRequest,
    ) -> Result<WorkSession, WorkClientError> {
        self.handshake_session(endpoint, request).await
    }

    /// Executes any typed protocol action with bounded transient retries
    pub async fn execute(
        &self,
        endpoint: &WorkEndpoint,
        action: WorkAction,
    ) -> Result<WorkResult, WorkClientError> {
        self.execute_within(endpoint, action, None).await
    }

    /// Executes one typed action without allowing transport retries past `deadline`
    pub async fn execute_within(
        &self,
        endpoint: &WorkEndpoint,
        action: WorkAction,
        deadline: Option<Instant>,
    ) -> Result<WorkResult, WorkClientError> {
        let version = endpoint.protocol_version();
        let request =
            WorkProtocolRequest::for_version(version, action).map_err(WorkClientError::Protocol)?;
        let response: WorkProtocolResponse = self
            .post_json_expected_within(
                endpoint.url("v1/work")?,
                Some(&endpoint.credential),
                &request,
                deadline,
                version,
            )
            .await?;
        if response.version != version {
            return Err(WorkClientError::ProtocolVersionMismatch {
                expected: version,
                actual: response.version,
            });
        }
        match response.result {
            WorkResult::Error(error) => Err(WorkClientError::Remote(error)),
            result => Ok(result),
        }
    }

    async fn execute_control(
        &self,
        endpoint: &ControlEndpoint,
        action: WorkAction,
    ) -> Result<WorkResult, WorkClientError> {
        let version = WorkProtocolVersion::V3;
        let request =
            WorkProtocolRequest::for_version(version, action).map_err(WorkClientError::Protocol)?;
        let response: WorkProtocolResponse = self
            .post_json_expected(
                endpoint.url("v1/work")?,
                Some(&endpoint.credential),
                &request,
                version,
            )
            .await?;
        if response.version != version {
            return Err(WorkClientError::ProtocolVersionMismatch {
                expected: version,
                actual: response.version,
            });
        }
        match response.result {
            WorkResult::Error(error) => Err(WorkClientError::Remote(error)),
            result => Ok(result),
        }
    }

    /// Registers or replays one worker registration
    pub async fn register(
        &self,
        endpoint: &WorkEndpoint,
        request: cloudlease_queue::RegisterWorkerRequest,
    ) -> Result<MutationReceipt, WorkClientError> {
        match self
            .execute(endpoint, WorkAction::Register(request))
            .await?
        {
            WorkResult::Registered(value) => Ok(value),
            _ => Err(WorkClientError::UnexpectedResult("register")),
        }
    }

    /// Claims or replays one exact claim mutation
    pub async fn claim(
        &self,
        endpoint: &WorkEndpoint,
        request: ClaimWorkRequest,
    ) -> Result<ClaimOutcome, WorkClientError> {
        match self.execute(endpoint, WorkAction::Claim(request)).await? {
            WorkResult::Claimed(value) => Ok(value),
            _ => Err(WorkClientError::UnexpectedResult("claim")),
        }
    }

    /// Renews or replays one exact active-lease mutation
    pub async fn renew(
        &self,
        endpoint: &WorkEndpoint,
        request: RenewLeaseRequest,
    ) -> Result<RenewalOutcome, WorkClientError> {
        self.renew_within(endpoint, request, None).await
    }

    /// Renews or replays one active-lease mutation without retrying past a
    /// local delivery deadline
    pub async fn renew_within(
        &self,
        endpoint: &WorkEndpoint,
        request: RenewLeaseRequest,
        deadline: Option<Instant>,
    ) -> Result<RenewalOutcome, WorkClientError> {
        match self
            .execute_within(endpoint, WorkAction::Renew(request), deadline)
            .await?
        {
            WorkResult::Renewed(value) => Ok(value),
            _ => Err(WorkClientError::UnexpectedResult("renew")),
        }
    }

    /// Resolves one exact queue-declared artifact for an active lease
    pub async fn resolve_artifact_access(
        &self,
        endpoint: &WorkEndpoint,
        request: ResolveArtifactAccessRequest,
    ) -> Result<ArtifactAccessResolution, WorkClientError> {
        self.resolve_artifact_access_within(endpoint, request, None)
            .await
    }

    /// Resolves one exact artifact using the active lease, declaration, and
    /// caller-owned mutation identity
    pub async fn resolve_artifact_access_for(
        &self,
        endpoint: &WorkEndpoint,
        lease: ActiveLeaseIdentity,
        spec: ArtifactAccessSpec,
        mutation_id: MutationId,
    ) -> Result<ArtifactAccessResolution, WorkClientError> {
        self.resolve_artifact_access(
            endpoint,
            ResolveArtifactAccessRequest::new(lease, spec, mutation_id),
        )
        .await
    }

    /// Resolves one exact artifact with a bounded local delivery deadline
    pub async fn resolve_artifact_access_for_within(
        &self,
        endpoint: &WorkEndpoint,
        lease: ActiveLeaseIdentity,
        spec: ArtifactAccessSpec,
        mutation_id: MutationId,
        deadline: Option<Instant>,
    ) -> Result<ArtifactAccessResolution, WorkClientError> {
        self.resolve_artifact_access_within(
            endpoint,
            ResolveArtifactAccessRequest::new(lease, spec, mutation_id),
            deadline,
        )
        .await
    }

    /// Resolves one artifact without retrying transport delivery past a local
    /// lease deadline
    pub async fn resolve_artifact_access_within(
        &self,
        endpoint: &WorkEndpoint,
        request: ResolveArtifactAccessRequest,
        deadline: Option<Instant>,
    ) -> Result<ArtifactAccessResolution, WorkClientError> {
        match self
            .execute_within(
                endpoint,
                WorkAction::ResolveArtifactAccess(request),
                deadline,
            )
            .await?
        {
            WorkResult::ArtifactAccessResolved(value) => Ok(value),
            _ => Err(WorkClientError::UnexpectedResult("resolve_artifact_access")),
        }
    }

    /// Completes or replays one exact active-lease mutation
    pub async fn complete(
        &self,
        endpoint: &WorkEndpoint,
        request: CompleteLeaseRequest,
    ) -> Result<CompletionOutcome, WorkClientError> {
        self.complete_within(endpoint, request, None).await
    }

    /// Completes or replays one lease without retrying past `deadline`
    pub async fn complete_within(
        &self,
        endpoint: &WorkEndpoint,
        request: CompleteLeaseRequest,
        deadline: Option<Instant>,
    ) -> Result<CompletionOutcome, WorkClientError> {
        match self
            .execute_within(endpoint, WorkAction::Complete(request), deadline)
            .await?
        {
            WorkResult::Completed(value) => Ok(value),
            _ => Err(WorkClientError::UnexpectedResult("complete")),
        }
    }

    /// Fails or replays one exact active-lease mutation
    pub async fn fail(
        &self,
        endpoint: &WorkEndpoint,
        request: FailLeaseRequest,
    ) -> Result<FailureOutcome, WorkClientError> {
        self.fail_within(endpoint, request, None).await
    }

    /// Fails or replays one lease without retrying past `deadline`
    pub async fn fail_within(
        &self,
        endpoint: &WorkEndpoint,
        request: FailLeaseRequest,
        deadline: Option<Instant>,
    ) -> Result<FailureOutcome, WorkClientError> {
        match self
            .execute_within(endpoint, WorkAction::Fail(request), deadline)
            .await?
        {
            WorkResult::Failed(value) => Ok(value),
            _ => Err(WorkClientError::UnexpectedResult("fail")),
        }
    }

    /// Reads the aggregate state of the endpoint queue
    pub async fn queue_summary(
        &self,
        endpoint: &WorkEndpoint,
        request: QueueSummaryRequest,
    ) -> Result<QueueSummary, WorkClientError> {
        match self
            .execute(endpoint, WorkAction::QueueSummary(request))
            .await?
        {
            WorkResult::QueueSummary(value) => Ok(value),
            _ => Err(WorkClientError::UnexpectedResult("queue_summary")),
        }
    }

    /// Sends or replays one worker heartbeat
    pub async fn heartbeat(
        &self,
        endpoint: &WorkEndpoint,
        request: HeartbeatRequest,
    ) -> Result<MutationReceipt, WorkClientError> {
        match self
            .execute(endpoint, WorkAction::Heartbeat(request))
            .await?
        {
            WorkResult::Heartbeat(value) => Ok(value),
            _ => Err(WorkClientError::UnexpectedResult("heartbeat")),
        }
    }

    /// Sends or replays one worker telemetry and log observation
    pub async fn publish_observation(
        &self,
        endpoint: &WorkEndpoint,
        request: PublishWorkerObservationRequest,
    ) -> Result<MutationReceipt, WorkClientError> {
        match self
            .execute(endpoint, WorkAction::PublishWorkerObservation(request))
            .await?
        {
            WorkResult::WorkerObservationPublished(value) => Ok(value),
            _ => Err(WorkClientError::UnexpectedResult(
                "publish_worker_observation",
            )),
        }
    }

    /// Cancels or replays one exact queue cancellation using operator authority
    pub async fn cancel(
        &self,
        endpoint: &WorkEndpoint,
        request: CancelQueueRequest,
    ) -> Result<MutationReceipt, WorkClientError> {
        match self.execute(endpoint, WorkAction::Cancel(request)).await? {
            WorkResult::Cancelled(value) => Ok(value),
            _ => Err(WorkClientError::UnexpectedResult("cancel")),
        }
    }

    async fn post_json<T: Serialize, R: DeserializeOwned>(
        &self,
        url: Url,
        credential: Option<&WorkCredential>,
        request: &T,
    ) -> Result<R, WorkClientError> {
        self.post_json_within(url, credential, request, None).await
    }

    async fn post_json_expected<T: Serialize, R: DeserializeOwned>(
        &self,
        url: Url,
        credential: Option<&WorkCredential>,
        request: &T,
        expected_version: WorkProtocolVersion,
    ) -> Result<R, WorkClientError> {
        self.post_json_expected_within(url, credential, request, None, expected_version)
            .await
    }

    async fn post_json_within<T: Serialize, R: DeserializeOwned>(
        &self,
        url: Url,
        credential: Option<&WorkCredential>,
        request: &T,
        deadline: Option<Instant>,
    ) -> Result<R, WorkClientError> {
        self.send_json_within(Method::POST, url, credential, Some(request), deadline)
            .await
    }

    async fn post_json_expected_within<T: Serialize, R: DeserializeOwned>(
        &self,
        url: Url,
        credential: Option<&WorkCredential>,
        request: &T,
        deadline: Option<Instant>,
        expected_version: WorkProtocolVersion,
    ) -> Result<R, WorkClientError> {
        self.send_json_expected_within(
            Method::POST,
            url,
            credential,
            Some(request),
            deadline,
            expected_version,
        )
        .await
    }

    async fn send_json<T: Serialize, R: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        credential: Option<&WorkCredential>,
        request: Option<&T>,
    ) -> Result<R, WorkClientError> {
        self.send_json_within(method, url, credential, request, None)
            .await
    }

    async fn send_json_within<T: Serialize, R: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        credential: Option<&WorkCredential>,
        request: Option<&T>,
        deadline: Option<Instant>,
    ) -> Result<R, WorkClientError> {
        self.send_json_within_inner(method, url, credential, request, deadline, None)
            .await
    }

    async fn send_json_expected_within<T: Serialize, R: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        credential: Option<&WorkCredential>,
        request: Option<&T>,
        deadline: Option<Instant>,
        expected_version: WorkProtocolVersion,
    ) -> Result<R, WorkClientError> {
        self.send_json_within_inner(
            method,
            url,
            credential,
            request,
            deadline,
            Some(expected_version),
        )
        .await
    }

    async fn send_json_within_inner<T: Serialize, R: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        credential: Option<&WorkCredential>,
        request: Option<&T>,
        deadline: Option<Instant>,
        expected_version: Option<WorkProtocolVersion>,
    ) -> Result<R, WorkClientError> {
        let body = request
            .map(serde_json::to_vec)
            .transpose()
            .map_err(WorkClientError::Encode)?
            .unwrap_or_default();
        if body.len() > MAX_REQUEST_BYTES {
            return Err(WorkClientError::RequestTooLarge(body.len()));
        }
        let authorization = credential
            .map(WorkCredential::header)
            .transpose()
            .map_err(WorkClientError::InvalidCredential)?;
        let mut last = None;
        for attempt in 0..MAX_ATTEMPTS {
            let request_timeout = match remaining_before(deadline) {
                Some(remaining) if remaining.is_zero() => {
                    return Err(WorkClientError::LeaseDeadlineReached);
                }
                Some(remaining) => remaining.min(REQUEST_TIMEOUT),
                None => REQUEST_TIMEOUT,
            };
            let mut request = self
                .http
                .request(method.clone(), url.clone())
                .header(CONTENT_TYPE, "application/json")
                .timeout(request_timeout)
                .body(body.clone());
            if let Some(authorization) = &authorization {
                request = request.header(AUTHORIZATION, authorization.clone());
            }
            match request.send().await {
                Ok(response) => {
                    let status = response.status();
                    let retry_after = retry_after(response.headers().get(RETRY_AFTER));
                    let bytes = response.bytes().await.map_err(WorkClientError::Transport)?;
                    if bytes.len() > MAX_RESPONSE_BYTES {
                        return Err(WorkClientError::ResponseTooLarge(bytes.len()));
                    }
                    if status.is_success() {
                        let decoded =
                            serde_json::from_slice::<R>(&bytes).map_err(WorkClientError::Decode)?;
                        return Ok(decoded);
                    }
                    let error = match decode_remote_error(&bytes, expected_version)? {
                        Some(error) => error,
                        None => WorkClientError::HttpStatus(status.as_u16()),
                    };
                    if retryable_status(status) && attempt + 1 < MAX_ATTEMPTS {
                        let delay = retry_after.unwrap_or_else(|| retry_delay(attempt));
                        if remaining_before(deadline).is_some_and(|remaining| delay >= remaining) {
                            return Err(WorkClientError::LeaseDeadlineReached);
                        }
                        last = Some(error);
                        sleep(delay).await;
                        continue;
                    }
                    return Err(error);
                }
                Err(error) if error.is_timeout() || error.is_connect() => {
                    if attempt + 1 == MAX_ATTEMPTS {
                        return Err(WorkClientError::Transport(error));
                    }
                    last = Some(WorkClientError::Transport(error));
                    let delay = retry_delay(attempt);
                    if remaining_before(deadline).is_some_and(|remaining| delay >= remaining) {
                        return Err(WorkClientError::LeaseDeadlineReached);
                    }
                    sleep(delay).await;
                }
                Err(error) => return Err(WorkClientError::Transport(error)),
            }
        }
        Err(last.unwrap_or(WorkClientError::RetryExhausted))
    }
}

impl Default for WorkClient {
    fn default() -> Self {
        Self::new().expect("fixed cloudlease HTTP client policy is valid")
    }
}

/// cloudlease client construction, transport, or protocol failure
#[derive(Debug, Error)]
pub enum WorkClientError {
    /// HTTP client construction failed
    #[error("cloudlease HTTP client construction failed: {0}")]
    Build(reqwest::Error),
    /// Request transport failed
    #[error("cloudlease request transport failed: {0}")]
    Transport(reqwest::Error),
    /// URL is not valid
    #[error("cloudlease URL is not valid: {0}")]
    InvalidUrl(url::ParseError),
    /// URL does not meet the HTTPS or loopback policy
    #[error("cloudlease URL must use HTTPS without userinfo, query, or fragment")]
    UnsafeUrl,
    /// Provider did not supply one required bootstrap variable
    #[error("managed bootstrap environment variable {0} is missing or invalid")]
    InvalidEnvironment(&'static str),
    /// Bearer credential is invalid
    #[error(transparent)]
    InvalidCredential(InvalidWorkCredential),
    /// Operation needs administrator authority but endpoint is operator-only
    #[error("cloudlease operation needs an administrator endpoint")]
    WrongControlAuthority,
    /// Operation needs operator authority but endpoint is administrator-only
    #[error("cloudlease operation needs an operator endpoint")]
    WrongOperatorAuthority,
    /// Queue label does not meet the catalog text policy
    #[error(
        "cloudlease queue label must contain 1 to 80 trimmed UTF-8 bytes without control characters"
    )]
    InvalidQueueLabel,
    /// Request JSON could not be encoded
    #[error("cloudlease request encoding failed: {0}")]
    Encode(serde_json::Error),
    /// Response JSON could not be decoded
    #[error("cloudlease response decoding failed: {0}")]
    Decode(serde_json::Error),
    /// A typed protocol value could not be constructed
    #[error("cloudlease protocol value is invalid: {0}")]
    Protocol(WorkProtocolValueError),
    /// Request body exceeded the client bound
    #[error("cloudlease request has {0} bytes and exceeds its bound")]
    RequestTooLarge(usize),
    /// Response body exceeded the client bound
    #[error("cloudlease response has {0} bytes and exceeds its bound")]
    ResponseTooLarge(usize),
    /// Remote service returned an undecodable failure status
    #[error("cloudlease returned HTTP status {0}")]
    HttpStatus(u16),
    /// Remote service returned a typed protocol error
    #[error(
        "cloudlease rejected the operation with code {code:?}: {message}",
        code = .0.code,
        message = .0.message
    )]
    Remote(WorkProtocolError),
    /// A typed method received another operation result
    #[error("cloudlease returned an unexpected result for {0}")]
    UnexpectedResult(&'static str),
    /// Bootstrap response did not match signed identities
    #[error("cloudlease bootstrap response changed queue or worker identity")]
    IdentityMismatch,
    /// A response used a protocol version other than the pinned session
    #[error("cloudlease response used protocol version {actual}; expected {expected}")]
    ProtocolVersionMismatch {
        /// Session protocol version
        expected: WorkProtocolVersion,
        /// Version carried by the response
        actual: WorkProtocolVersion,
    },
    /// One endpoint was asked to use a second protocol version
    #[error("cloudlease endpoint is pinned to protocol version {expected}; got {actual}")]
    ProtocolVersionConflict {
        /// Version selected by the endpoint
        expected: WorkProtocolVersion,
        /// Version requested by the caller
        actual: WorkProtocolVersion,
    },
    /// Queue catalog response did not match the requested queue and label
    #[error("cloudlease queue catalog changed the requested queue or label")]
    QueueLabelMismatch,
    /// Queue overview page size is outside the supported 1 to 100 bound
    #[error(
        "cloudlease queue overview limit must be an integer from 1 to {MAX_QUEUE_OVERVIEW_PAGE_LIMIT}"
    )]
    InvalidQueueOverviewLimit,
    /// Managed bootstrap URL does not identify the protocol bootstrap route
    #[error("cloudlease managed bootstrap URL does not end with /v1/work/bootstrap")]
    InvalidBootstrapUrl,
    /// Transient retry budget was exhausted
    #[error("cloudlease retry budget was exhausted")]
    RetryExhausted,
    /// A lease-bound request reached its local delivery fence
    #[error("cloudlease request reached the lease deadline")]
    LeaseDeadlineReached,
}

impl WorkClientError {
    /// Returns whether the caller can retry the same exact request identity
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Transport(error) => error.is_timeout() || error.is_connect(),
            Self::HttpStatus(status) => {
                *status == 408 || *status == 429 || (500..=599).contains(status)
            }
            Self::Remote(error) => error.retryable,
            Self::RetryExhausted => true,
            _ => false,
        }
    }

    /// Returns whether the queue no longer accepts claims or heartbeats
    #[must_use]
    pub fn is_queue_closed(&self) -> bool {
        matches!(
            self,
            Self::Remote(WorkProtocolError {
                code: WorkErrorCode::QueueClosed,
                ..
            })
        )
    }

    /// Returns whether the caller no longer owns the addressed lease
    #[must_use]
    pub fn is_lease_loss(&self) -> bool {
        matches!(
            self,
            Self::LeaseDeadlineReached
                | Self::Remote(WorkProtocolError {
                    code: WorkErrorCode::LeaseExpired | WorkErrorCode::LeaseMismatch,
                    ..
                })
        )
    }
}

#[derive(Serialize)]
struct QueueLabelRequest<'a> {
    label: Option<&'a str>,
}

#[derive(Deserialize)]
struct QueueLabelResponse {
    queue_id: WorkQueueId,
    label: Option<String>,
}

fn validate_queue_label(label: &str) -> Result<(), WorkClientError> {
    if label.is_empty()
        || label.len() > 80
        || label.trim() != label
        || label.chars().any(char::is_control)
    {
        return Err(WorkClientError::InvalidQueueLabel);
    }
    Ok(())
}

fn validate_queue_overview_limit(limit: u16) -> Result<(), WorkClientError> {
    if (1..=MAX_QUEUE_OVERVIEW_PAGE_LIMIT).contains(&limit) {
        return Ok(());
    }
    Err(WorkClientError::InvalidQueueOverviewLimit)
}

fn validate_base_url(url: &Url, allow_loopback_http: bool) -> Result<(), WorkClientError> {
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.host_str().is_none()
    {
        return Err(WorkClientError::UnsafeUrl);
    }
    if url.scheme() == "https" {
        return Ok(());
    }
    if allow_loopback_http && url.scheme() == "http" && url.host_str().is_some_and(is_loopback) {
        return Ok(());
    }
    Err(WorkClientError::UnsafeUrl)
}

fn validate_absolute_https(url: &Url) -> Result<(), WorkClientError> {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(WorkClientError::UnsafeUrl);
    }
    Ok(())
}

fn bootstrap_api_base(url: &Url) -> Result<Url, WorkClientError> {
    const BOOTSTRAP_PATH: &str = "/v1/work/bootstrap";
    let path = url.path();
    let prefix = path
        .strip_suffix(BOOTSTRAP_PATH)
        .ok_or(WorkClientError::InvalidBootstrapUrl)?;
    let mut base = url.clone();
    base.set_path(if prefix.is_empty() { "/" } else { prefix });
    Ok(normalized_base(base))
}

fn normalized_base(mut url: Url) -> Url {
    let path = format!("{}/", url.path().trim_end_matches('/'));
    url.set_path(&path);
    url
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn required_env(name: &'static str) -> Result<String, WorkClientError> {
    env::var(name).map_err(|_| WorkClientError::InvalidEnvironment(name))
}

fn remaining_before(deadline: Option<Instant>) -> Option<Duration> {
    deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()))
}

fn retryable_status(status: StatusCode) -> bool {
    status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

fn retry_after(value: Option<&HeaderValue>) -> Option<Duration> {
    let seconds = value?.to_str().ok()?.parse::<u64>().ok()?;
    Some(Duration::from_secs(seconds).min(MAX_RETRY_AFTER))
}

fn retry_delay(attempt: u8) -> Duration {
    INITIAL_RETRY_DELAY.saturating_mul(1_u32 << attempt.min(4))
}

fn decode_remote_error(
    body: &[u8],
    expected_version: Option<WorkProtocolVersion>,
) -> Result<Option<WorkClientError>, WorkClientError> {
    let Ok(response) = serde_json::from_slice::<WorkProtocolResponse>(body) else {
        return Ok(None);
    };
    if let Some(expected) = expected_version
        && response.version != expected
    {
        return Err(WorkClientError::ProtocolVersionMismatch {
            expected,
            actual: response.version,
        });
    }
    match response.result {
        WorkResult::Error(error) => Ok(Some(WorkClientError::Remote(error))),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InvalidWorkCredential, WorkClientError, WorkCredential, WorkEndpoint, decode_remote_error,
        validate_queue_label, validate_queue_overview_limit,
    };
    use cloudlease_queue::{
        HeartbeatRequest, MutationId, WorkAction, WorkProtocolError, WorkProtocolRequest,
        WorkProtocolResponse, WorkProtocolVersion, WorkQueueId, WorkResult,
    };
    use url::Url;

    fn queue_id() -> WorkQueueId {
        "01912345-6789-7abc-8def-0123456789ab".parse().unwrap()
    }

    #[test]
    fn credentials_and_endpoint_debug_never_expose_authority() {
        let token = "secret-token-value-secret-token-value";
        let credential = WorkCredential::new(token).unwrap();
        let endpoint = WorkEndpoint::new(
            Url::parse("https://cloudlease.example").unwrap(),
            queue_id(),
            credential,
        )
        .unwrap();

        assert!(!format!("{endpoint:?}").contains(token));
        assert!(matches!(
            WorkCredential::new("short"),
            Err(InvalidWorkCredential)
        ));
    }

    #[test]
    fn public_http_is_rejected_and_loopback_needs_explicit_construction() {
        let credential = || WorkCredential::new("x".repeat(32)).unwrap();

        assert!(
            WorkEndpoint::new(
                Url::parse("http://example.com").unwrap(),
                queue_id(),
                credential()
            )
            .is_err()
        );
        assert!(
            WorkEndpoint::loopback_http(
                Url::parse("http://127.0.0.1:8787").unwrap(),
                queue_id(),
                credential()
            )
            .is_ok()
        );
    }

    #[test]
    fn queue_labels_are_bounded_trimmed_display_text() {
        assert!(validate_queue_label("Valibench · phase-control-smoke · server").is_ok());
        for invalid in ["", " leading", "trailing ", "line\nbreak"] {
            assert!(matches!(
                validate_queue_label(invalid),
                Err(WorkClientError::InvalidQueueLabel)
            ));
        }
        assert!(matches!(
            validate_queue_label(&"x".repeat(81)),
            Err(WorkClientError::InvalidQueueLabel)
        ));
    }

    #[test]
    fn queue_overview_limits_are_bounded() {
        assert!(validate_queue_overview_limit(1).is_ok());
        assert!(validate_queue_overview_limit(100).is_ok());
        assert!(matches!(
            validate_queue_overview_limit(0),
            Err(WorkClientError::InvalidQueueOverviewLimit)
        ));
        assert!(matches!(
            validate_queue_overview_limit(101),
            Err(WorkClientError::InvalidQueueOverviewLimit)
        ));
    }

    #[test]
    fn endpoint_defaults_to_v3_and_explicit_v2_is_pinned() {
        let credential = WorkCredential::new("x".repeat(32)).unwrap();
        let default = WorkEndpoint::new(
            Url::parse("https://cloudlease.example").unwrap(),
            queue_id(),
            credential.clone(),
        )
        .unwrap();
        assert_eq!(default.protocol_version(), WorkProtocolVersion::V3);
        assert!(default.negotiated_protocol_version().is_none());

        let legacy = WorkEndpoint::new_with_protocol_version(
            Url::parse("https://cloudlease.example").unwrap(),
            queue_id(),
            credential,
            WorkProtocolVersion::LegacyV2,
        )
        .unwrap();
        assert_eq!(
            legacy.negotiated_protocol_version(),
            Some(WorkProtocolVersion::LegacyV2)
        );
        assert_eq!(
            legacy.clone().protocol_version(),
            WorkProtocolVersion::LegacyV2
        );
    }

    #[test]
    fn work_envelopes_pin_v2_and_v3_versions() {
        let heartbeat = HeartbeatRequest {
            queue_id: queue_id(),
            worker_id: "worker-0".parse().unwrap(),
            mutation_id: MutationId::new(),
        };
        let v2 = WorkProtocolRequest::for_version(
            WorkProtocolVersion::LegacyV2,
            WorkAction::Heartbeat(heartbeat.clone()),
        )
        .unwrap();
        let v3 = WorkProtocolRequest::for_version(
            WorkProtocolVersion::V3,
            WorkAction::Heartbeat(heartbeat),
        )
        .unwrap();

        let v2_decoded: WorkProtocolRequest =
            serde_json::from_str(&serde_json::to_string(&v2).unwrap()).unwrap();
        let v3_decoded: WorkProtocolRequest =
            serde_json::from_str(&serde_json::to_string(&v3).unwrap()).unwrap();
        assert_eq!(v2_decoded.version, WorkProtocolVersion::LegacyV2);
        assert_eq!(v3_decoded.version, WorkProtocolVersion::V3);
    }

    #[test]
    fn mismatched_typed_error_response_is_rejected() {
        let response = WorkProtocolResponse::for_version(
            WorkProtocolVersion::V3,
            WorkResult::Error(WorkProtocolError {
                code: cloudlease_queue::WorkErrorCode::Internal,
                message: "temporary service failure".to_owned(),
                retryable: true,
            }),
        )
        .unwrap();
        let body = serde_json::to_vec(&response).unwrap();

        assert!(matches!(
            decode_remote_error(&body, Some(WorkProtocolVersion::LegacyV2)),
            Err(WorkClientError::ProtocolVersionMismatch {
                expected: WorkProtocolVersion::LegacyV2,
                actual: WorkProtocolVersion::V3,
            })
        ));
    }
}
