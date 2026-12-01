//! Lease-scoped artifact access for workload handlers

use std::{
    borrow::Borrow,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use cloudlease_client::{WorkClient, WorkClientError, WorkEndpoint};
use cloudlease_queue::{
    ActiveLeaseIdentity, ArtifactAccessResolution, ArtifactAccessSpec, ArtifactAccessState,
    ArtifactAccessTerminalReason, ArtifactAccessUrl, MutationId, RenewLeaseRequest, WorkProgress,
};
use thiserror::Error;
use tokio::{sync::watch, time::sleep};

use crate::handler::Cancellation;

const ARTIFACT_RETRY_INITIAL: Duration = Duration::from_millis(50);
const ARTIFACT_RETRY_MAX: Duration = Duration::from_secs(2);

/// Terminal or retryable failure while resolving a lease-scoped artifact
#[derive(Debug, Error)]
pub enum ArtifactAccessError {
    /// The requested declaration is not present in the current assignment
    #[error("artifact access declaration is not authorized by this assignment")]
    Undeclared,
    /// The active lease is no longer valid
    #[error("artifact access lease was lost")]
    LeaseLost,
    /// Queue cancellation made the active lease unusable
    #[error("artifact access was cancelled")]
    Cancelled,
    /// The declaration or lease deadline passed before resolution
    #[error("artifact access deadline was exceeded")]
    DeadlineExceeded,
    /// The service returned a grant for another lease or declaration
    #[error("artifact access response identity did not match the request")]
    IdentityMismatch,
    /// The typed service call failed before an artifact outcome was returned
    #[error(transparent)]
    Client(#[from] WorkClientError),
    /// The local clock could not produce a Unix timestamp
    #[error("system clock cannot produce an artifact access timestamp")]
    SystemClock,
    /// A blocking context was used outside a Tokio runtime
    #[error("blocking artifact access needs a Tokio runtime")]
    RuntimeUnavailable,
}

impl ArtifactAccessError {
    /// Returns whether the same active lease may be used for another attempt
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Client(error) => error.is_retryable(),
            Self::Undeclared
            | Self::LeaseLost
            | Self::Cancelled
            | Self::DeadlineExceeded
            | Self::IdentityMismatch
            | Self::SystemClock
            | Self::RuntimeUnavailable => false,
        }
    }

    /// Returns whether this outcome cannot be retried for the current lease
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        !self.is_retryable()
    }

    pub(crate) fn from_terminal(reason: ArtifactAccessTerminalReason) -> Self {
        match reason {
            ArtifactAccessTerminalReason::LeaseLost => Self::LeaseLost,
            ArtifactAccessTerminalReason::Cancelled => Self::Cancelled,
            ArtifactAccessTerminalReason::Undeclared => Self::Undeclared,
            ArtifactAccessTerminalReason::DeadlineExceeded => Self::DeadlineExceeded,
            ArtifactAccessTerminalReason::ContentChanged => Self::IdentityMismatch,
        }
    }
}

/// A lease-scoped broker for exact artifact declarations from one assignment
#[derive(Clone)]
pub struct ArtifactAccessBroker {
    inner: Arc<ArtifactAccessBrokerInner>,
}

pub(crate) struct ArtifactAccessBrokerInput {
    pub(crate) client: WorkClient,
    pub(crate) endpoint: WorkEndpoint,
    pub(crate) lease: ActiveLeaseIdentity,
    pub(crate) state: ArtifactAccessState,
    pub(crate) cancellation: Cancellation,
    pub(crate) expires_at_unix_seconds: Arc<AtomicI64>,
    pub(crate) progress: watch::Receiver<Option<WorkProgress>>,
    pub(crate) renewal_threshold: Duration,
}

struct ArtifactAccessBrokerInner {
    client: WorkClient,
    endpoint: WorkEndpoint,
    lease: ActiveLeaseIdentity,
    state: ArtifactAccessState,
    cancellation: Cancellation,
    expires_at_unix_seconds: Arc<AtomicI64>,
    progress: watch::Receiver<Option<WorkProgress>>,
    renewal_threshold: Duration,
}

impl fmt::Debug for ArtifactAccessBroker {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ArtifactAccessBroker")
            .field("lease", &self.inner.lease)
            .field("artifact_access_enabled", &!self.inner.state.is_disabled())
            .field("declared_spec_count", &self.inner.state.specs().len())
            .field("renewal_threshold", &self.inner.renewal_threshold)
            .finish()
    }
}

impl ArtifactAccessBroker {
    pub(crate) fn new(input: ArtifactAccessBrokerInput) -> Self {
        Self {
            inner: Arc::new(ArtifactAccessBrokerInner {
                client: input.client,
                endpoint: input.endpoint,
                lease: input.lease,
                state: input.state,
                cancellation: input.cancellation,
                expires_at_unix_seconds: input.expires_at_unix_seconds,
                progress: input.progress,
                renewal_threshold: input.renewal_threshold,
            }),
        }
    }

    /// Resolves one exact declaration from the current assignment
    pub async fn resolve<S>(&self, spec: S) -> Result<ArtifactAccessUrl, ArtifactAccessError>
    where
        S: Borrow<ArtifactAccessSpec>,
    {
        let spec = spec.borrow();
        self.authorize(spec)?;
        let mutation_id = MutationId::new();
        let mut attempt = 0_u32;

        loop {
            self.ensure_active(spec)?;
            self.renew_before_resolution().await?;
            self.ensure_active(spec)?;
            let deadline = self.local_deadline()?;
            let request = cloudlease_queue::ResolveArtifactAccessRequest::new(
                self.inner.lease.clone(),
                spec.clone(),
                mutation_id.clone(),
            );
            let outcome = match self
                .inner
                .client
                .resolve_artifact_access_within(&self.inner.endpoint, request, Some(deadline))
                .await
            {
                Ok(outcome) => outcome,
                Err(WorkClientError::LeaseDeadlineReached) => {
                    return Err(ArtifactAccessError::DeadlineExceeded);
                }
                Err(error) if error.is_queue_closed() => {
                    self.inner.cancellation.cancel_with_queue_cancelled();
                    return Err(ArtifactAccessError::Cancelled);
                }
                Err(error) if error.is_lease_loss() => {
                    self.inner.cancellation.cancel_with_lease_loss();
                    return Err(ArtifactAccessError::LeaseLost);
                }
                Err(error) if error.is_retryable() => {
                    self.retry_or_deadline(spec, attempt).await?;
                    attempt = attempt.saturating_add(1);
                    continue;
                }
                Err(error) => return Err(ArtifactAccessError::Client(error)),
            };

            self.ensure_active(spec)?;
            match outcome {
                ArtifactAccessResolution::Granted(grant) => {
                    if grant.mutation_id != mutation_id
                        || grant.lease != self.inner.lease
                        || grant.spec != *spec
                    {
                        return Err(ArtifactAccessError::IdentityMismatch);
                    }
                    if grant.expires_at_unix_seconds <= unix_timestamp_seconds()? {
                        self.retry_or_deadline(spec, attempt).await?;
                        attempt = attempt.saturating_add(1);
                        continue;
                    }
                    self.ensure_active(spec)?;
                    return Ok(grant.url);
                }
                ArtifactAccessResolution::Retryable(retryable) => {
                    if retryable.mutation_id != mutation_id
                        || retryable.lease != self.inner.lease
                        || retryable.spec != *spec
                    {
                        return Err(ArtifactAccessError::IdentityMismatch);
                    }
                    self.retry_or_deadline(spec, attempt).await?;
                    attempt = attempt.saturating_add(1);
                }
                ArtifactAccessResolution::Terminal(terminal) => {
                    if terminal.mutation_id != mutation_id
                        || terminal.lease != self.inner.lease
                        || terminal.spec != *spec
                    {
                        return Err(ArtifactAccessError::IdentityMismatch);
                    }
                    let error = ArtifactAccessError::from_terminal(terminal.reason);
                    match error {
                        ArtifactAccessError::LeaseLost => {
                            self.inner.cancellation.cancel_with_lease_loss();
                        }
                        ArtifactAccessError::Cancelled => {
                            self.inner.cancellation.cancel_with_queue_cancelled();
                        }
                        _ => {}
                    }
                    return Err(error);
                }
            }
        }
    }

    fn authorize(&self, spec: &ArtifactAccessSpec) -> Result<(), ArtifactAccessError> {
        if self
            .inner
            .state
            .specs()
            .iter()
            .any(|declared| declared == spec)
        {
            Ok(())
        } else {
            Err(ArtifactAccessError::Undeclared)
        }
    }

    fn ensure_active(&self, spec: &ArtifactAccessSpec) -> Result<(), ArtifactAccessError> {
        if self.inner.cancellation.is_cancelled() {
            return match self.inner.cancellation.reason() {
                Some(crate::handler::CancellationReason::LeaseLost) => {
                    Err(ArtifactAccessError::LeaseLost)
                }
                Some(crate::handler::CancellationReason::QueueCancelled) => {
                    Err(ArtifactAccessError::Cancelled)
                }
                _ => Err(ArtifactAccessError::Cancelled),
            };
        }
        let now = unix_timestamp_seconds()?;
        if now >= spec.not_after_unix_seconds() {
            return Err(ArtifactAccessError::DeadlineExceeded);
        }
        if now >= self.inner.expires_at_unix_seconds.load(Ordering::Acquire) {
            self.inner.cancellation.cancel_with_lease_loss();
            return Err(ArtifactAccessError::LeaseLost);
        }
        Ok(())
    }

    async fn renew_before_resolution(&self) -> Result<(), ArtifactAccessError> {
        let mut attempt = 0_u32;
        loop {
            let now = unix_timestamp_seconds()?;
            let expires_at = self.inner.expires_at_unix_seconds.load(Ordering::Acquire);
            let remaining = Duration::from_secs(
                u64::try_from(expires_at.saturating_sub(now)).unwrap_or_default(),
            );
            if remaining > self.inner.renewal_threshold {
                return Ok(());
            }
            if self.inner.cancellation.is_cancelled() {
                return Err(self.cancellation_error());
            }
            let deadline = self.local_deadline()?;
            let request = RenewLeaseRequest {
                lease: self.inner.lease.clone(),
                mutation_id: MutationId::new(),
                progress: *self.inner.progress.borrow(),
            };
            match self
                .inner
                .client
                .renew_within(&self.inner.endpoint, request, Some(deadline))
                .await
            {
                Ok(outcome) if outcome.queue_cancelled => {
                    self.inner.cancellation.cancel_with_queue_cancelled();
                    return Err(ArtifactAccessError::Cancelled);
                }
                Ok(outcome) => {
                    update_expiry(
                        &self.inner.expires_at_unix_seconds,
                        outcome.expires_at_unix_seconds,
                    );
                    return Ok(());
                }
                Err(WorkClientError::LeaseDeadlineReached) => {
                    return Err(ArtifactAccessError::DeadlineExceeded);
                }
                Err(error) if error.is_queue_closed() => {
                    self.inner.cancellation.cancel_with_queue_cancelled();
                    return Err(ArtifactAccessError::Cancelled);
                }
                Err(error) if error.is_lease_loss() => {
                    self.inner.cancellation.cancel_with_lease_loss();
                    return Err(ArtifactAccessError::LeaseLost);
                }
                Err(error) if error.is_retryable() => {
                    self.wait_for_retry(attempt, remaining).await?;
                    attempt = attempt.saturating_add(1);
                }
                Err(error) => return Err(ArtifactAccessError::Client(error)),
            }
        }
    }

    async fn retry_or_deadline(
        &self,
        spec: &ArtifactAccessSpec,
        attempt: u32,
    ) -> Result<(), ArtifactAccessError> {
        self.ensure_active(spec)?;
        let now = unix_timestamp_seconds()?;
        let expires_at = self.inner.expires_at_unix_seconds.load(Ordering::Acquire);
        if now >= expires_at {
            self.inner.cancellation.cancel_with_lease_loss();
            return Err(ArtifactAccessError::LeaseLost);
        }
        let remaining =
            Duration::from_secs(u64::try_from(expires_at.saturating_sub(now)).unwrap_or_default());
        self.wait_for_retry(attempt, remaining).await?;
        self.ensure_active(spec)
    }

    async fn wait_for_retry(
        &self,
        attempt: u32,
        remaining: Duration,
    ) -> Result<(), ArtifactAccessError> {
        let delay = artifact_retry_delay(attempt).min(remaining);
        if delay.is_zero() {
            self.inner.cancellation.cancel_with_lease_loss();
            return Err(ArtifactAccessError::LeaseLost);
        }

        tokio::select! {
            () = sleep(delay) => Ok(()),
            () = self.inner.cancellation.cancelled() => Err(self.cancellation_error()),
        }
    }

    fn local_deadline(&self) -> Result<Instant, ArtifactAccessError> {
        let now = unix_timestamp_seconds()?;
        let expires_at = self.inner.expires_at_unix_seconds.load(Ordering::Acquire);
        let remaining = expires_at.saturating_sub(now);
        if remaining <= 0 {
            return Err(ArtifactAccessError::DeadlineExceeded);
        }
        Ok(Instant::now() + Duration::from_secs(u64::try_from(remaining).unwrap_or_default()))
    }

    fn cancellation_error(&self) -> ArtifactAccessError {
        match self.inner.cancellation.reason() {
            Some(crate::handler::CancellationReason::LeaseLost) => ArtifactAccessError::LeaseLost,
            Some(crate::handler::CancellationReason::QueueCancelled) => {
                ArtifactAccessError::Cancelled
            }
            _ => ArtifactAccessError::Cancelled,
        }
    }
}

fn update_expiry(expiry: &AtomicI64, candidate: i64) {
    let mut current = expiry.load(Ordering::Acquire);
    while candidate > current {
        match expiry.compare_exchange(current, candidate, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(actual) => current = actual,
        }
    }
}

fn artifact_retry_delay(attempt: u32) -> Duration {
    let factor = 1_u32.checked_shl(attempt.min(6)).unwrap_or(u32::MAX);
    ARTIFACT_RETRY_INITIAL
        .saturating_mul(factor)
        .min(ARTIFACT_RETRY_MAX)
}

fn unix_timestamp_seconds() -> Result<i64, ArtifactAccessError> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ArtifactAccessError::SystemClock)?
        .as_secs();
    i64::try_from(seconds).map_err(|_| ArtifactAccessError::SystemClock)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        sync::{
            Arc,
            atomic::{AtomicI64, Ordering},
        },
        thread::JoinHandle,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use cloudlease_client::{WorkClient, WorkCredential, WorkEndpoint};
    use cloudlease_queue::{
        ActiveLeaseIdentity, ArtifactAccessGrant, ArtifactAccessOperation,
        ArtifactAccessResolution, ArtifactAccessRetryReason, ArtifactAccessRetryable,
        ArtifactAccessSpec, ArtifactAccessSpecs, ArtifactAccessState, ArtifactAccessUrl,
        ArtifactIssuerId, ArtifactLocation, LeaseId, RenewalOutcome, WorkAction,
        WorkProtocolRequest, WorkProtocolResponse, WorkProtocolVersion, WorkQueueId, WorkResult,
        WorkUnitId, WorkerId,
    };

    use super::{ArtifactAccessBroker, ArtifactAccessBrokerInput, ArtifactAccessError};
    use crate::handler::lease_channels;

    fn queue_id() -> WorkQueueId {
        "01912345-6789-7abc-8def-0123456789ab".parse().unwrap()
    }

    fn spec(expiry: i64) -> ArtifactAccessSpec {
        ArtifactAccessSpec::new(
            ArtifactLocation::new("s3://bucket/model.bin").unwrap(),
            ArtifactAccessOperation::Read,
            expiry,
        )
        .unwrap()
    }

    fn broker(state: ArtifactAccessState) -> (ArtifactAccessBroker, crate::handler::Cancellation) {
        let credential = WorkCredential::new("x".repeat(32)).unwrap();
        let endpoint = WorkEndpoint::loopback_http_with_protocol_version(
            "http://127.0.0.1:9".parse().unwrap(),
            queue_id(),
            credential,
            WorkProtocolVersion::V3,
        )
        .unwrap();
        let lease = ActiveLeaseIdentity {
            queue_id: queue_id(),
            unit_id: WorkUnitId::new("unit-0").unwrap(),
            worker_id: WorkerId::new("worker-0").unwrap(),
            lease_id: LeaseId::from_bytes([7; 16]),
        };
        let (cancellation, _context, progress) = lease_channels();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let broker = ArtifactAccessBroker::new(ArtifactAccessBrokerInput {
            client: WorkClient::new().unwrap(),
            endpoint,
            lease,
            state,
            cancellation: cancellation.clone(),
            expires_at_unix_seconds: Arc::new(AtomicI64::new(now + 60)),
            progress: progress.clone_receiver(),
            renewal_threshold: Duration::from_secs(5),
        });
        (broker, cancellation)
    }

    fn broker_at(
        endpoint: WorkEndpoint,
        state: ArtifactAccessState,
        expires_at_unix_seconds: i64,
        renewal_threshold: Duration,
    ) -> (ArtifactAccessBroker, crate::handler::Cancellation) {
        let (cancellation, _context, progress) = lease_channels();
        let lease = ActiveLeaseIdentity {
            queue_id: queue_id(),
            unit_id: WorkUnitId::new("unit-0").unwrap(),
            worker_id: WorkerId::new("worker-0").unwrap(),
            lease_id: LeaseId::from_bytes([7; 16]),
        };
        let broker = ArtifactAccessBroker::new(ArtifactAccessBrokerInput {
            client: WorkClient::new().unwrap(),
            endpoint,
            lease,
            state,
            cancellation: cancellation.clone(),
            expires_at_unix_seconds: Arc::new(AtomicI64::new(expires_at_unix_seconds)),
            progress: progress.clone_receiver(),
            renewal_threshold,
        });
        (broker, cancellation)
    }

    fn read_request(stream: &mut TcpStream) -> Vec<u8> {
        let mut headers = Vec::new();
        loop {
            let mut byte = [0_u8; 1];
            stream.read_exact(&mut byte).unwrap();
            headers.push(byte[0]);
            if headers.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let headers = String::from_utf8(headers).unwrap();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then_some(value.trim())
            })
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let mut body = vec![0_u8; content_length];
        stream.read_exact(&mut body).unwrap();
        body
    }

    fn write_response(stream: &mut TcpStream, response: WorkProtocolResponse) {
        let body = serde_json::to_vec(&response).unwrap();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&body).unwrap();
        stream.flush().unwrap();
    }

    fn artifact_flow_server(
        listener: TcpListener,
        expected_lease: ActiveLeaseIdentity,
        expected_spec: ArtifactAccessSpec,
        granted_url: ArtifactAccessUrl,
    ) -> JoinHandle<()> {
        std::thread::spawn(move || {
            for (index, incoming) in listener.incoming().take(3).enumerate() {
                let mut stream = incoming.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let request: WorkProtocolRequest =
                    serde_json::from_slice(&read_request(&mut stream)).unwrap();
                let response = match (index, request.action) {
                    (0, WorkAction::Renew(request)) => {
                        assert_eq!(request.lease, expected_lease);
                        WorkProtocolResponse::for_version(
                            WorkProtocolVersion::V3,
                            WorkResult::Renewed(RenewalOutcome {
                                mutation_id: request.mutation_id,
                                expires_at_unix_seconds: unix_now() + 60,
                                queue_cancelled: false,
                            }),
                        )
                        .unwrap()
                    }
                    (1, WorkAction::ResolveArtifactAccess(request)) => {
                        assert_eq!(request.lease, expected_lease);
                        assert_eq!(request.spec, expected_spec);
                        WorkProtocolResponse::for_version(
                            WorkProtocolVersion::V3,
                            WorkResult::ArtifactAccessResolved(
                                ArtifactAccessResolution::Retryable(ArtifactAccessRetryable {
                                    mutation_id: request.mutation_id,
                                    lease: request.lease,
                                    spec: request.spec,
                                    reason: ArtifactAccessRetryReason::UrlExpired,
                                }),
                            ),
                        )
                        .unwrap()
                    }
                    (2, WorkAction::ResolveArtifactAccess(request)) => {
                        assert_eq!(request.lease, expected_lease);
                        assert_eq!(request.spec, expected_spec);
                        WorkProtocolResponse::for_version(
                            WorkProtocolVersion::V3,
                            WorkResult::ArtifactAccessResolved(ArtifactAccessResolution::Granted(
                                ArtifactAccessGrant {
                                    mutation_id: request.mutation_id,
                                    lease: request.lease,
                                    spec: request.spec,
                                    url: granted_url.clone(),
                                    expires_at_unix_seconds: unix_now() + 60,
                                },
                            )),
                        )
                        .unwrap()
                    }
                    _ => panic!("unexpected typed artifact request"),
                };
                write_response(&mut stream, response);
            }
        })
    }

    fn unix_now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    #[tokio::test]
    async fn only_exact_assignment_declarations_can_resolve() {
        let declared = spec(4_000_000_000);
        let undeclared = spec(4_000_000_001);
        let state = ArtifactAccessState::issuer(
            ArtifactIssuerId::new("issuer").unwrap(),
            ArtifactAccessSpecs::new(vec![declared]).unwrap(),
        )
        .unwrap();
        let (broker, _cancellation) = broker(state);

        assert!(matches!(
            broker.resolve(undeclared).await,
            Err(ArtifactAccessError::Undeclared)
        ));
    }

    #[tokio::test]
    async fn cancellation_and_lease_loss_are_terminal_before_network_access() {
        let declared = spec(4_000_000_000);
        let state = ArtifactAccessState::issuer(
            ArtifactIssuerId::new("issuer").unwrap(),
            ArtifactAccessSpecs::new(vec![declared.clone()]).unwrap(),
        )
        .unwrap();
        let (broker, cancellation) = broker(state);
        cancellation.cancel_with_lease_loss();

        assert!(matches!(
            broker.resolve(declared).await,
            Err(ArtifactAccessError::LeaseLost)
        ));
    }

    #[tokio::test]
    async fn renewal_precedes_retryable_url_refresh() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint_url = format!("http://{}", listener.local_addr().unwrap());
        let declared = spec(unix_now() + 600);
        let state = ArtifactAccessState::issuer(
            ArtifactIssuerId::new("issuer").unwrap(),
            ArtifactAccessSpecs::new(vec![declared.clone()]).unwrap(),
        )
        .unwrap();
        let lease = ActiveLeaseIdentity {
            queue_id: queue_id(),
            unit_id: WorkUnitId::new("unit-0").unwrap(),
            worker_id: WorkerId::new("worker-0").unwrap(),
            lease_id: LeaseId::from_bytes([7; 16]),
        };
        let granted_url = ArtifactAccessUrl::new(format!(
            "{}{}",
            "https://", "issuer.invalid/object?sig=secret"
        ))
        .unwrap();
        let server = artifact_flow_server(listener, lease, declared.clone(), granted_url.clone());
        let endpoint = WorkEndpoint::loopback_http_with_protocol_version(
            endpoint_url.parse().unwrap(),
            queue_id(),
            WorkCredential::new("x".repeat(32)).unwrap(),
            WorkProtocolVersion::V3,
        )
        .unwrap();
        let (broker, _cancellation) =
            broker_at(endpoint, state, unix_now() + 5, Duration::from_secs(5));

        let resolved = broker.resolve(declared).await.unwrap();

        assert_eq!(resolved, granted_url);
        assert_eq!(resolved.to_string(), "<redacted>");
        server.join().unwrap();
    }

    #[test]
    fn expiry_updates_only_forward() {
        let expiry = AtomicI64::new(10);
        super::update_expiry(&expiry, 5);
        assert_eq!(expiry.load(Ordering::Acquire), 10);
        super::update_expiry(&expiry, 20);
        assert_eq!(expiry.load(Ordering::Acquire), 20);
    }

    #[test]
    fn access_urls_are_redacted_from_display_and_debug() {
        let secret = format!("{}{}", "https://", "issuer.invalid/object?signature=secret");
        let url = ArtifactAccessUrl::new(secret.clone()).unwrap();
        let state = ArtifactAccessState::issuer(
            ArtifactIssuerId::new("issuer").unwrap(),
            ArtifactAccessSpecs::new(vec![spec(unix_now() + 600)]).unwrap(),
        )
        .unwrap();
        let (broker, _cancellation) = broker(state);

        assert_eq!(url.to_string(), "<redacted>");
        assert_eq!(format!("{url:?}"), "ArtifactAccessUrl(\"<redacted>\")");
        assert!(!format!("{url:?}").contains(&secret));
        assert!(!format!("{broker:?}").contains("s3://"));
    }

    #[test]
    fn retry_backoff_doubles_until_the_two_second_cap() {
        assert_eq!(super::artifact_retry_delay(0), Duration::from_millis(50));
        assert_eq!(super::artifact_retry_delay(1), Duration::from_millis(100));
        assert_eq!(super::artifact_retry_delay(2), Duration::from_millis(200));
        assert_eq!(super::artifact_retry_delay(5), Duration::from_millis(1_600));
        assert_eq!(super::artifact_retry_delay(6), Duration::from_secs(2));
        assert_eq!(super::artifact_retry_delay(20), Duration::from_secs(2));
    }

    #[tokio::test]
    async fn retry_wait_wakes_on_cancellation_before_backoff_elapses() {
        let declared = spec(4_000_000_000);
        let state = ArtifactAccessState::issuer(
            ArtifactIssuerId::new("issuer").unwrap(),
            ArtifactAccessSpecs::new(vec![declared.clone()]).unwrap(),
        )
        .unwrap();
        let (broker, cancellation) = broker(state);
        let started = std::time::Instant::now();
        let wait = tokio::spawn(async move { broker.retry_or_deadline(&declared, 6).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancellation.cancel();
        let result = wait.await.unwrap();

        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(matches!(result, Err(ArtifactAccessError::Cancelled)));
    }

    #[tokio::test]
    async fn retry_wait_is_terminal_once_the_lease_deadline_has_passed() {
        let declared = spec(4_000_000_000);
        let state = ArtifactAccessState::issuer(
            ArtifactIssuerId::new("issuer").unwrap(),
            ArtifactAccessSpecs::new(vec![declared.clone()]).unwrap(),
        )
        .unwrap();
        let (broker, _cancellation) = broker(state);
        broker
            .inner
            .expires_at_unix_seconds
            .store(unix_now() - 1, Ordering::Release);

        assert!(matches!(
            broker.retry_or_deadline(&declared, 0).await,
            Err(ArtifactAccessError::LeaseLost)
        ));
    }
}
