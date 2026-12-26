//! The Durable Object that owns one queue's durable state
//!
//! The `durable_object` attribute macro generates the JavaScript-facing
//! constructor and handlers, which carry no documentation of their own, so the
//! documentation lint is relaxed for this module alone.

#![allow(missing_docs)]

use cloudlease_queue::{
    ArtifactAccessGrant, ArtifactAccessOperation, ArtifactAccessResolution,
    ArtifactAccessRetryReason, ArtifactAccessRetryable, ArtifactAccessUrl, ArtifactIssuerId,
    ArtifactLocation, BootstrapSigningKey, ManagedQueueInitializationRequest, OperatorStatus,
    QueueDefinition, QueueIdentity, QueueInitializationResponse, QueueProtocolVersion, QueueState,
    ResolveArtifactAccessRequest, WorkAction, WorkErrorCode, WorkHandshakeRequest,
    WorkHandshakeResponse, WorkHandshakeResult, WorkProtocolRequest, WorkProtocolResponse,
    WorkProtocolVersion, WorkResult, WorkerCredential,
};
use worker::{
    DurableObject, Env, Headers, Method, Request, RequestInit, Response, Result, State,
    console_error, durable::ScheduledTime, durable_object, js_sys, wasm_bindgen::JsValue,
};

use crate::{
    authority::{
        AUTHORITY_HEADER, BOOTSTRAP_SIGNING_KEY_BINDING, GatewayAuthority, QueueAuthority,
        bearer_credential,
    },
    gateway::{action_queue_id, handshake_error, route_error},
    service::{
        ArtifactAccessAuthorization, QueueService, ServiceError,
        init::{QueueInitialization, QueueReservation},
    },
    store::{
        QueueRow, QueueStore,
        sqlite::{QueueSchema, SqliteQueueStore},
    },
    unix_seconds,
    wire::{
        BootstrapExchangeRequest, BootstrapExchangeResponse, ManagedPoolReconcileRequest,
        ManagedWorkerRegistrationRequest, ManagedWorkerRevocationRequest,
        QueueInitializationRequest, WorkerStatus,
    },
};

/// Delay before a retry when an alarm handler fails for a recoverable reason
///
/// Cloudflare retries a failing alarm a limited number of times, so the handler
/// schedules its own later alarm instead of relying on that budget.
const ALARM_RETRY_SECONDS: i64 = 30;

/// Fixed private service binding whose worker owns the issuer registry
const ARTIFACT_ISSUER_BINDING: &str = "ARTIFACT_ISSUER";

/// The durable owner of one queue's state
///
/// Cloudflare gives each object single-threaded execution, so one request runs
/// its whole read and write phase without interleaving. That is what lets the
/// transitions use plain reads and writes instead of compare-and-set, and what
/// makes the writes of one transition commit atomically.
#[durable_object(alarm)]
pub struct QueueDurableObject {
    state: State,
    env: Env,
    schema: QueueSchema,
}

impl DurableObject for QueueDurableObject {
    fn new(state: State, env: Env) -> Self {
        Self {
            state,
            env,
            schema: QueueSchema::default(),
        }
    }

    async fn fetch(&self, request: Request) -> Result<Response> {
        let mut request = request;
        let authority = gateway_authority(&request);
        let now = unix_seconds();
        match request.path().as_str() {
            "/init" => self.initialize(&mut request, authority, now).await,
            "/init-managed" => self.initialize_managed(&mut request, authority, now).await,
            "/status" => self.status(&mut request, authority, now).await,
            "/overview" => self.overview(&mut request, authority, now).await,
            "/identity" => self.identity(authority),
            "/definition" => self.definition(authority),
            "/protocol-version" => self.protocol_version(authority),
            "/requeue-eligibility" => self.requeue_eligibility(authority, now),
            "/work" => self.work(&mut request, authority, now).await,
            "/handshake" => self.handshake(&mut request, authority, now).await,
            "/managed-worker/register" => {
                self.register_managed_worker(&mut request, authority, now)
                    .await
            }
            "/managed-pool/reconcile" => {
                self.reconcile_managed_pool(&mut request, authority, now)
                    .await
            }
            "/managed-worker/revoke" => {
                self.revoke_managed_worker(&mut request, authority, now)
                    .await
            }
            "/bootstrap" => self.bootstrap(&mut request, now).await,
            _ => route_error(404, "not_found", "unknown durable object route"),
        }
    }

    /// Reaps every due lease, applies deadline policy, and reschedules itself
    ///
    /// Alarms are at-least-once, and reaping is driven by durable conditions
    /// rather than by the alarm itself, so a repeated delivery changes nothing.
    async fn alarm(&self) -> Result<Response> {
        let now = unix_seconds();
        let target = match self.reap(now) {
            Ok(target) => target,
            Err(error) => {
                console_error!("cloudlease queue: lease reaping failed: {error}");
                Some(now.saturating_add(ALARM_RETRY_SECONDS))
            }
        };
        self.reconcile_alarm(target, AlarmUpdate::Exact).await?;
        Response::empty()
    }
}

impl QueueDurableObject {
    /// Returns the queue definition digest without exposing its request
    fn identity(&self, authority: GatewayAuthority) -> Result<Response> {
        if !matches!(
            authority,
            GatewayAuthority::Admin | GatewayAuthority::Operator
        ) {
            return route_error(
                401,
                "unauthorized",
                "queue identity needs operator authority",
            );
        }
        let store = match self.open_existing() {
            Ok(store) => store,
            Err(error) => return route_failure(&error),
        };
        let queue = match store.queue() {
            Ok(Some(queue)) => queue,
            Ok(None) => return route_error(404, "queue_not_found", "queue does not exist"),
            Err(error) => return route_failure(&ServiceError::Store(error)),
        };
        Response::from_json(&QueueIdentity {
            queue_id: queue.queue_id,
            request_digest: queue.request_digest,
        })
    }

    /// Returns the work protocol version the queue was created with
    ///
    /// This is the compact answer for callers that only need to address
    /// `/v1/work`, instead of the full definition of up to 1 MiB.
    fn protocol_version(&self, authority: GatewayAuthority) -> Result<Response> {
        if !matches!(
            authority,
            GatewayAuthority::Admin | GatewayAuthority::Operator
        ) {
            return route_error(
                401,
                "unauthorized",
                "queue protocol version needs operator authority",
            );
        }
        let store = match self.open_existing() {
            Ok(store) => store,
            Err(error) => return route_failure(&error),
        };
        match store.queue() {
            Ok(Some(queue)) => Response::from_json(&QueueProtocolVersion {
                queue_id: queue.queue_id,
                version: queue.policy.protocol.version,
            }),
            Ok(None) => route_error(404, "queue_not_found", "queue does not exist"),
            Err(error) => route_failure(&ServiceError::Store(error)),
        }
    }

    /// Returns whether a requeue would pass the queue-level checks right now
    fn requeue_eligibility(&self, authority: GatewayAuthority, now: i64) -> Result<Response> {
        if !matches!(
            authority,
            GatewayAuthority::Admin | GatewayAuthority::Operator
        ) {
            return route_error(
                401,
                "unauthorized",
                "queue requeue eligibility needs operator authority",
            );
        }
        let mut store = match self.open_existing() {
            Ok(store) => store,
            Err(error) => return route_failure(&error),
        };
        match QueueService::new(&mut store, now).queue_requeue_eligibility() {
            Ok(eligibility) => Response::from_json(&eligibility),
            Err(error) => route_failure(&error),
        }
    }

    /// Returns the exact non-secret queue request for offline evidence checks
    fn definition(&self, authority: GatewayAuthority) -> Result<Response> {
        if !matches!(
            authority,
            GatewayAuthority::Admin | GatewayAuthority::Operator
        ) {
            return route_error(
                401,
                "unauthorized",
                "queue definition needs operator authority",
            );
        }
        let store = match self.open_existing() {
            Ok(store) => store,
            Err(error) => return route_failure(&error),
        };
        let queue = match store.queue() {
            Ok(Some(queue)) => queue,
            Ok(None) => return route_error(404, "queue_not_found", "queue does not exist"),
            Err(error) => return route_failure(&ServiceError::Store(error)),
        };
        let request = match store.queue_request(&queue) {
            Ok(request) => request,
            Err(error) => return route_failure(&ServiceError::Store(error)),
        };
        let request_digest_matches = request
            .request_digest()
            .is_ok_and(|digest| digest == queue.request_digest);
        if request.validate().is_err() || !request_digest_matches {
            return route_failure(&ServiceError::Corrupt(
                "stored queue request identity is invalid",
            ));
        }
        Response::from_json(&QueueDefinition {
            request,
            request_digest: queue.request_digest,
        })
    }

    /// Reconciles queue-owned worker activity for one managed pool
    async fn reconcile_managed_pool(
        &self,
        request: &mut Request,
        authority: GatewayAuthority,
        now: i64,
    ) -> Result<Response> {
        if authority != GatewayAuthority::Admin {
            return route_error(
                401,
                "unauthorized",
                "managed pool reconciliation needs internal authority",
            );
        }
        let Ok(body) = request.text().await else {
            return route_error(
                400,
                "invalid_request",
                "managed pool reconciliation is not valid",
            );
        };
        let Ok(request) = serde_json::from_str::<ManagedPoolReconcileRequest>(&body) else {
            return route_error(
                400,
                "invalid_request",
                "managed pool reconciliation is not valid",
            );
        };
        let mut store = match self.open_existing() {
            Ok(store) => store,
            Err(error) => return route_failure(&error),
        };
        match QueueService::new(&mut store, now)
            .reconcile_managed_pool(&request.pool_id, request.close_idle_claims)
        {
            Ok(status) => Response::from_json(&status),
            Err(error) => route_failure(&error),
        }
    }

    /// Creates a queue whose only worker authority comes from one managed pool
    async fn initialize_managed(
        &self,
        request: &mut Request,
        authority: GatewayAuthority,
        now: i64,
    ) -> Result<Response> {
        if authority != GatewayAuthority::Admin {
            return route_error(
                401,
                "unauthorized",
                "managed queue initialization needs the admin token",
            );
        }
        let Ok(body) = request.text().await else {
            return route_error(400, "invalid_request", "managed queue body is not valid");
        };
        let Ok(request) = serde_json::from_str::<ManagedQueueInitializationRequest>(&body) else {
            return route_error(400, "invalid_request", "managed queue body is not valid");
        };
        if request.request.queue_id != request.pool.queue_id {
            return route_error(
                400,
                "invalid_request",
                "managed queue and pool identities differ",
            );
        }
        let initialization = QueueInitialization {
            request: request.request,
            units: request.units,
            worker_source: crate::store::QueueWorkerSource::Managed {
                pool_id: request.pool.pool_id,
                reuse: request.pool.reuse,
            },
        };
        let mut store = self.open();
        if let Err(error) = store.create_schema() {
            return route_failure(&ServiceError::Store(error));
        }
        let (reservation, state) = match create_queue(&mut store, &initialization, now) {
            Ok(outcome) => outcome,
            Err(error) => return route_failure(&error),
        };
        self.reconcile_alarm(
            Some(initialization.request.deadline_unix_seconds),
            AlarmUpdate::OnlyEarlier,
        )
        .await?;
        Response::from_json(&QueueInitializationResponse {
            queue_id: initialization.request.queue_id,
            created: reservation == QueueReservation::Created,
            state,
        })
    }

    /// Registers one expected managed worker before a provider launch
    async fn register_managed_worker(
        &self,
        request: &mut Request,
        authority: GatewayAuthority,
        now: i64,
    ) -> Result<Response> {
        if authority != GatewayAuthority::Admin {
            return route_error(
                401,
                "unauthorized",
                "managed worker registration needs the admin token",
            );
        }
        let Ok(body) = request.text().await else {
            return route_error(400, "invalid_request", "managed worker body is not valid");
        };
        let Ok(registration) = serde_json::from_str::<ManagedWorkerRegistrationRequest>(&body)
        else {
            return route_error(400, "invalid_request", "managed worker body is not valid");
        };
        let mut store = match self.open_existing() {
            Ok(store) => store,
            Err(error) => return route_failure(&error),
        };
        match QueueService::new(&mut store, now).register_managed_worker(&registration.claims) {
            Ok(()) => Response::empty().map(|response| response.with_status(204)),
            Err(error) => route_failure(&error),
        }
    }

    /// Revokes one managed worker only after its pool proves provider absence
    async fn revoke_managed_worker(
        &self,
        request: &mut Request,
        authority: GatewayAuthority,
        now: i64,
    ) -> Result<Response> {
        if authority != GatewayAuthority::Admin {
            return route_error(
                401,
                "unauthorized",
                "managed worker revocation needs internal authority",
            );
        }
        let Ok(body) = request.text().await else {
            return route_error(400, "invalid_request", "managed worker body is not valid");
        };
        let Ok(revocation) = serde_json::from_str::<ManagedWorkerRevocationRequest>(&body) else {
            return route_error(400, "invalid_request", "managed worker body is not valid");
        };
        let mut store = match self.open_existing() {
            Ok(store) => store,
            Err(error) => return route_failure(&error),
        };
        match QueueService::new(&mut store, now)
            .revoke_managed_worker(&revocation.worker_id, &revocation.launch_id)
        {
            Ok(()) => Response::empty().map(|response| response.with_status(204)),
            Err(error) => route_failure(&error),
        }
    }

    /// Exchanges one signed and unspent bootstrap for worker-specific authority
    async fn bootstrap(&self, request: &mut Request, now: i64) -> Result<Response> {
        let Ok(body) = request.text().await else {
            return route_error(400, "invalid_request", "bootstrap body is not valid");
        };
        let Ok(exchange) = serde_json::from_str::<BootstrapExchangeRequest>(&body) else {
            return route_error(400, "invalid_request", "bootstrap body is not valid");
        };
        let Some(token) = exchange.token() else {
            return route_error(401, "unauthorized", "bootstrap token is not valid");
        };
        let key = match self.bootstrap_signing_key() {
            Ok(key) => key,
            Err(response) => return response,
        };
        let Ok(claims) = key.verify(&token) else {
            return route_error(401, "unauthorized", "bootstrap token is not valid");
        };
        if claims.queue_id != exchange.queue_id || !claims.is_live_at(now) {
            return route_error(401, "unauthorized", "bootstrap token is not valid");
        }
        let credential = match WorkerCredential::generate() {
            Ok(credential) => credential,
            Err(_) => {
                return route_error(
                    503,
                    "state_unavailable",
                    "worker authority could not be generated",
                );
            }
        };
        let mut store = match self.open_existing() {
            Ok(store) => store,
            Err(error) => return route_failure(&error),
        };
        if let Err(error) =
            QueueService::new(&mut store, now).consume_managed_bootstrap(&claims, &credential)
        {
            return route_failure(&error);
        }
        Response::from_json(&BootstrapExchangeResponse {
            queue_id: claims.queue_id,
            worker_id: claims.worker_id,
            worker_token: credential.expose().to_owned(),
        })
    }

    fn bootstrap_signing_key(&self) -> std::result::Result<BootstrapSigningKey, Result<Response>> {
        let value = BOOTSTRAP_SIGNING_KEY_BINDING
            .read(&self.env)
            .ok_or_else(|| {
                route_error(
                    503,
                    "not_configured",
                    "managed worker bootstrap is not configured",
                )
            })?;
        BootstrapSigningKey::new(value).map_err(|_| {
            route_error(
                503,
                "not_configured",
                "managed worker bootstrap is not configured",
            )
        })
    }

    /// Creates the queue this object owns, or confirms an identical one exists
    async fn initialize(
        &self,
        request: &mut Request,
        authority: GatewayAuthority,
        now: i64,
    ) -> Result<Response> {
        if authority != GatewayAuthority::Admin {
            return route_error(
                401,
                "unauthorized",
                "queue initialization needs the admin token",
            );
        }
        let Some(initialization) = read_initialization(request).await else {
            return route_error(
                400,
                "invalid_request",
                "queue initialization body is not valid",
            );
        };

        let mut store = self.open();
        // this is the only path that may create durable storage, and it runs
        // after the admin check, so naming an unknown queue identity cannot
        // leave a materialized object behind
        if let Err(error) = store.create_schema() {
            return route_failure(&ServiceError::Store(error));
        }
        // the alarm is armed only after validation accepted the deadline, either
        // for this request or for the identical one that created the queue,
        // whose digest covers the deadline. A retry of a failed reconcile heals
        // through idempotent re-initialization
        let (reservation, state) = match create_queue(&mut store, &initialization, now) {
            Ok(outcome) => outcome,
            Err(error) => return route_failure(&error),
        };
        self.reconcile_alarm(
            Some(initialization.request.deadline_unix_seconds),
            AlarmUpdate::OnlyEarlier,
        )
        .await?;

        Response::from_json(&QueueInitializationResponse {
            queue_id: initialization.request.queue_id,
            created: reservation == QueueReservation::Created,
            state,
        })
    }

    /// Returns queue status in operator or worker detail
    async fn status(
        &self,
        request: &mut Request,
        authority: GatewayAuthority,
        now: i64,
    ) -> Result<Response> {
        let mut store = match self.open_existing() {
            Ok(store) => store,
            Err(error) => return route_failure(&error),
        };
        let queue_authority = match resolve_authority(&mut store, request, authority, now) {
            Ok(authority) => authority,
            Err(error) => return route_failure(&error),
        };
        let service = QueueService::new(&mut store, now);
        let summary = match service.queue_summary() {
            Ok(summary) => summary,
            Err(error) => return route_failure(&error),
        };
        if !queue_authority.is_operator() {
            return Response::from_json(&WorkerStatus::from(summary));
        }
        match service.worker_summaries() {
            Ok(workers) => Response::from_json(&OperatorStatus { summary, workers }),
            Err(error) => route_failure(&error),
        }
    }

    /// Returns the compact operator status used by the dashboard overview page
    async fn overview(
        &self,
        _request: &mut Request,
        authority: GatewayAuthority,
        now: i64,
    ) -> Result<Response> {
        if authority != GatewayAuthority::Operator {
            return route_error(
                401,
                "unauthorized",
                "queue overview needs operator authority",
            );
        }
        let mut store = match self.open_existing() {
            Ok(store) => store,
            Err(error) => return route_failure(&error),
        };
        let status = match QueueService::new(&mut store, now).queue_overview_status() {
            Ok(status) => status,
            Err(error) => return route_failure(&error),
        };
        Response::from_json(&status)
    }

    /// Serves one versioned work-protocol action
    async fn work(
        &self,
        request: &mut Request,
        authority: GatewayAuthority,
        now: i64,
    ) -> Result<Response> {
        let Ok(body) = request.text().await else {
            return protocol_error_for_version(None, 400, WorkErrorCode::InvalidRequest, false);
        };
        let Ok(protocol_request) = serde_json::from_str::<WorkProtocolRequest>(&body) else {
            return protocol_error_for_version(
                request_protocol_version(&body),
                400,
                WorkErrorCode::InvalidRequest,
                false,
            );
        };

        let mut store = match self.open_existing() {
            Ok(store) => store,
            Err(error) => {
                return protocol_failure_for_version(Some(protocol_request.version), &error);
            }
        };
        let queue_authority = match resolve_authority(&mut store, request, authority, now) {
            Ok(authority) => authority,
            Err(error) => {
                return protocol_failure_for_version(Some(protocol_request.version), &error);
            }
        };
        let request_version = protocol_request.version;
        let action = protocol_request.action;
        let queue = match store.queue() {
            Ok(queue) => queue,
            Err(error) => {
                return protocol_failure_for_version(Some(request_version), &error.into());
            }
        };
        // the gateway routes by the action's queue id, so a mismatch here means
        // a routing fault rather than a caller error
        let Some(queue) = queue.filter(|queue| queue.queue_id == *action_queue_id(&action)) else {
            return protocol_error_for_version(
                Some(request_version),
                404,
                WorkErrorCode::QueueNotFound,
                false,
            );
        };
        if request_version != queue.policy.protocol.version {
            return protocol_error_for_version(
                Some(request_version),
                400,
                WorkErrorCode::UnsupportedVersion,
                false,
            );
        };

        if action.is_mutating() {
            // the alarm is armed before the apply rather than after: a failure
            // between the durable commit and a later reconcile would leave a
            // live lease with nothing scheduled to reap it
            self.reconcile_alarm(Some(predicted_alarm(&queue, now)), AlarmUpdate::OnlyEarlier)
                .await?;
            // cancellation or a control change can commit while the alarm is armed
            store = self.open();
        }
        if let WorkAction::ResolveArtifactAccess(resolve) = action {
            return self
                .resolve_artifact_access(
                    &mut store,
                    resolve,
                    queue_authority,
                    queue.policy.protocol.version,
                    now,
                )
                .await;
        }
        let result = match QueueService::new(&mut store, now).execute(action, queue_authority) {
            Ok(result) => result,
            Err(error) => {
                return protocol_failure_for_version(Some(queue.policy.protocol.version), &error);
            }
        };
        let response = WorkProtocolResponse::for_version(queue.policy.protocol.version, result)
            .map_err(|error| worker::Error::RustError(error.to_string()))?;
        Response::from_json(&response)
    }

    /// Authorizes and resolves one lease-scoped artifact through the configured issuer
    async fn resolve_artifact_access(
        &self,
        store: &mut SqliteQueueStore,
        request: ResolveArtifactAccessRequest,
        authority: QueueAuthority,
        protocol_version: WorkProtocolVersion,
        now: i64,
    ) -> Result<Response> {
        if !matches!(
            authority,
            QueueAuthority::Worker(_) | QueueAuthority::ManagedWorker { .. }
        ) {
            return protocol_error_for_version(
                Some(protocol_version),
                401,
                WorkErrorCode::Unauthorized,
                false,
            );
        }
        if let Some(expected) = authority.managed_worker_id()
            && expected != &request.lease.worker_id
        {
            return protocol_error_for_version(
                Some(protocol_version),
                401,
                WorkErrorCode::Unauthorized,
                false,
            );
        }
        let authorization = match QueueService::new(store, now).authorize_artifact_access(&request)
        {
            Ok(authorization) => authorization,
            Err(error) => return protocol_failure_for_version(Some(protocol_version), &error),
        };
        let plan = match authorization {
            ArtifactAccessAuthorization::Authorized(plan) => plan,
            ArtifactAccessAuthorization::Terminal(outcome) => {
                return artifact_access_response(
                    protocol_version,
                    WorkResult::ArtifactAccessResolved(ArtifactAccessResolution::Terminal(outcome)),
                );
            }
        };

        let issuer_result = self.call_artifact_issuer(&plan).await;
        let recheck_now = unix_seconds();
        let mut fresh_store = self.open_existing().map_err(|error| {
            worker::Error::RustError(format!("artifact authorization recheck failed: {error}"))
        })?;
        let fresh_authorization = match QueueService::new(&mut fresh_store, recheck_now)
            .authorize_artifact_access(&request)
        {
            Ok(authorization) => authorization,
            Err(error) => return protocol_failure_for_version(Some(protocol_version), &error),
        };
        let fresh_plan = match fresh_authorization {
            ArtifactAccessAuthorization::Authorized(plan) => plan,
            ArtifactAccessAuthorization::Terminal(outcome) => {
                return artifact_access_response(
                    protocol_version,
                    WorkResult::ArtifactAccessResolved(ArtifactAccessResolution::Terminal(outcome)),
                );
            }
        };

        let outcome = match issuer_result {
            IssuerResult::Granted {
                url,
                expires_at_unix_seconds,
            } if valid_issuer_expiry(
                expires_at_unix_seconds,
                recheck_now,
                plan.expires_at_unix_seconds,
                fresh_plan.expires_at_unix_seconds,
            ) =>
            {
                WorkResult::ArtifactAccessResolved(ArtifactAccessResolution::Granted(
                    ArtifactAccessGrant {
                        mutation_id: request.mutation_id.clone(),
                        lease: request.lease.clone(),
                        spec: request.spec.clone(),
                        url,
                        expires_at_unix_seconds,
                    },
                ))
            }
            IssuerResult::Granted { .. } => WorkResult::ArtifactAccessResolved(
                ArtifactAccessResolution::Retryable(ArtifactAccessRetryable {
                    mutation_id: request.mutation_id.clone(),
                    lease: request.lease.clone(),
                    spec: request.spec.clone(),
                    reason: ArtifactAccessRetryReason::IssuerUnavailable,
                }),
            ),
            IssuerResult::Retryable(reason) => WorkResult::ArtifactAccessResolved(
                ArtifactAccessResolution::Retryable(ArtifactAccessRetryable {
                    mutation_id: request.mutation_id.clone(),
                    lease: request.lease.clone(),
                    spec: request.spec.clone(),
                    reason,
                }),
            ),
        };
        artifact_access_response(protocol_version, outcome)
    }

    async fn call_artifact_issuer(
        &self,
        plan: &crate::service::ArtifactAccessAuthorizationPlan,
    ) -> IssuerResult {
        let Ok(issuer) = self.env.service(ARTIFACT_ISSUER_BINDING) else {
            return IssuerResult::Retryable(ArtifactAccessRetryReason::IssuerUnavailable);
        };
        let body = ArtifactIssuerRequest {
            issuer_id: plan.issuer_id.clone(),
            location: plan.spec.location().clone(),
            operation: plan.spec.operation(),
            expires_at_unix_seconds: plan.expires_at_unix_seconds,
        };
        let Ok(body) = serde_json::to_string(&body) else {
            return IssuerResult::Retryable(ArtifactAccessRetryReason::IssuerUnavailable);
        };
        let headers = Headers::new();
        if headers.set("content-type", "application/json").is_err() {
            return IssuerResult::Retryable(ArtifactAccessRetryReason::IssuerUnavailable);
        }
        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_body(Some(JsValue::from_str(&body)));
        let mut response = match issuer.fetch("/resolve", Some(init)).await {
            Ok(response) => response,
            Err(_) => return IssuerResult::Retryable(ArtifactAccessRetryReason::IssuerUnavailable),
        };
        if response.status_code() == 404 {
            return IssuerResult::Retryable(ArtifactAccessRetryReason::ArtifactNotPublished);
        }
        if !(200..300).contains(&response.status_code()) {
            return IssuerResult::Retryable(ArtifactAccessRetryReason::IssuerUnavailable);
        }
        match response.json::<ArtifactIssuerResponse>().await {
            Ok(response)
                if valid_issuer_expiry(
                    response.expires_at_unix_seconds,
                    unix_seconds(),
                    plan.expires_at_unix_seconds,
                    plan.expires_at_unix_seconds,
                ) =>
            {
                IssuerResult::Granted {
                    url: response.url,
                    expires_at_unix_seconds: response.expires_at_unix_seconds,
                }
            }
            Err(_) => IssuerResult::Retryable(ArtifactAccessRetryReason::IssuerUnavailable),
            Ok(_) => IssuerResult::Retryable(ArtifactAccessRetryReason::IssuerUnavailable),
        }
    }

    /// Verifies a worker capability document and records durable admission
    async fn handshake(
        &self,
        request: &mut Request,
        authority: GatewayAuthority,
        now: i64,
    ) -> Result<Response> {
        let Ok(body) = request.text().await else {
            return handshake_error(400, WorkErrorCode::InvalidRequest, false);
        };
        let Ok(handshake) = serde_json::from_str::<WorkHandshakeRequest>(&body) else {
            return handshake_error(400, WorkErrorCode::InvalidRequest, false);
        };

        let mut store = match self.open_existing() {
            Ok(store) => store,
            Err(error) => return handshake_failure(&error),
        };
        let queue = match store.queue() {
            Ok(Some(queue)) => queue,
            Ok(None) => {
                return handshake_error_for_version(
                    handshake.version,
                    404,
                    WorkErrorCode::QueueNotFound,
                    false,
                );
            }
            Err(error) => return handshake_failure_for_version(handshake.version, &error.into()),
        };
        if handshake.version != queue.policy.protocol.version {
            return handshake_error_for_version(
                handshake.version,
                400,
                WorkErrorCode::UnsupportedVersion,
                false,
            );
        }
        let queue_authority = match resolve_authority(&mut store, request, authority, now) {
            Ok(authority) => authority,
            Err(error) => return handshake_failure_for_version(handshake.version, &error),
        };
        if let Some(expected) = queue_authority.managed_worker_id()
            && expected != &handshake.worker_id
        {
            return handshake_error_for_version(
                handshake.version,
                401,
                WorkErrorCode::Unauthorized,
                false,
            );
        }
        let Some(credential_hash) = queue_authority.worker_credential_hash() else {
            return handshake_error_for_version(
                handshake.version,
                401,
                WorkErrorCode::Unauthorized,
                false,
            );
        };
        // every admission lives for at least 60 seconds, so this early alarm
        // cannot miss the durable expiry that the synchronous transition writes
        self.reconcile_alarm(Some(now.saturating_add(60)), AlarmUpdate::OnlyEarlier)
            .await?;
        let accepted =
            match QueueService::new(&mut self.open(), now).handshake(&handshake, credential_hash) {
                Ok(accepted) => accepted,
                Err(error) => return handshake_failure_for_version(handshake.version, &error),
            };
        Response::from_json(&WorkHandshakeResponse::for_version(
            handshake.version,
            WorkHandshakeResult::Accepted(accepted),
        ))
    }

    /// Applies expiry and deadline policy, returning the next alarm instant
    fn reap(&self, now: i64) -> std::result::Result<Option<i64>, ServiceError> {
        let mut store = self.open_existing()?;
        // an object whose schema was never created holds no queue and no lease,
        // so the alarm has nothing to reap and nothing to reschedule
        if store.queue()?.is_none() {
            return Ok(None);
        }
        let mut service = QueueService::new(&mut store, now);
        service.reap_expired()?;
        service.alarm_target()
    }

    /// Binds this object's storage without creating anything in it
    fn open(&self) -> SqliteQueueStore {
        self.schema.open(self.state.storage().sql())
    }

    /// Opens storage and adds current tables only when the object already owns a queue
    fn open_existing(&self) -> std::result::Result<SqliteQueueStore, ServiceError> {
        let mut store = self.open();
        store.migrate_existing_schema()?;
        Ok(store)
    }

    /// Keeps the object's single alarm aligned with the next durable deadline
    async fn reconcile_alarm(&self, target: Option<i64>, update: AlarmUpdate) -> Result<()> {
        let storage = self.state.storage();
        let current = storage.get_alarm().await?;
        let Some(target) = target else {
            if current.is_some() {
                storage.delete_alarm().await?;
            }
            return Ok(());
        };
        let target_millis = target.saturating_mul(1_000);
        let stale = match update {
            AlarmUpdate::Exact => current != Some(target_millis),
            AlarmUpdate::OnlyEarlier => current.is_none_or(|current| current > target_millis),
        };
        if stale {
            storage.set_alarm(absolute_time(target_millis)).await?;
        }
        Ok(())
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct ArtifactIssuerRequest {
    issuer_id: ArtifactIssuerId,
    location: ArtifactLocation,
    operation: ArtifactAccessOperation,
    expires_at_unix_seconds: i64,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactIssuerResponse {
    url: ArtifactAccessUrl,
    expires_at_unix_seconds: i64,
}

enum IssuerResult {
    Granted {
        url: ArtifactAccessUrl,
        expires_at_unix_seconds: i64,
    },
    Retryable(ArtifactAccessRetryReason),
}

fn artifact_access_response(version: WorkProtocolVersion, result: WorkResult) -> Result<Response> {
    let response = WorkProtocolResponse::for_version(version, result)
        .map_err(|error| worker::Error::RustError(error.to_string()))?;
    Response::from_json(&response)
}

fn valid_issuer_expiry(
    expires_at_unix_seconds: i64,
    now: i64,
    original_cap: i64,
    fresh_cap: i64,
) -> bool {
    expires_at_unix_seconds > now
        && expires_at_unix_seconds <= original_cap
        && expires_at_unix_seconds <= fresh_cap
}

/// How an alarm update relates to the alarm already scheduled
enum AlarmUpdate {
    /// Set the alarm to exactly this instant
    Exact,
    /// Set the alarm only when it would fire earlier than the current one
    OnlyEarlier,
}

fn create_queue(
    store: &mut SqliteQueueStore,
    initialization: &QueueInitialization,
    now: i64,
) -> std::result::Result<(QueueReservation, QueueState), ServiceError> {
    let mut service = QueueService::new(store, now);
    let reservation = service.initialize(initialization)?;
    let state = service.queue_state()?;
    Ok((reservation, state))
}

/// Returns the earliest instant a mutating action can make durable state due
///
/// A claim or a renewal issues a lease expiring at
/// `min(queue deadline, now + lease duration)`, and nothing a mutation does
/// needs attention before then, so arming this ahead of the apply can only be
/// early. Firing early is harmless: the alarm handler reconciles the exact
/// target afterwards and reaping is driven by durable conditions.
fn predicted_alarm(queue: &QueueRow, now: i64) -> i64 {
    now.saturating_add(i64::from(queue.policy.lease_duration_seconds.get()))
        .min(queue.policy.deadline_unix_seconds)
}

/// Turns the gateway's classification into a proven queue authority
///
/// Only this object holds the queue's credential verifier, so an unproven
/// credential is checked here rather than at the gateway.
fn resolve_authority(
    store: &mut SqliteQueueStore,
    request: &Request,
    authority: GatewayAuthority,
    now: i64,
) -> std::result::Result<QueueAuthority, ServiceError> {
    match authority {
        GatewayAuthority::Admin => Ok(QueueAuthority::Admin),
        GatewayAuthority::Operator => Ok(QueueAuthority::Operator),
        GatewayAuthority::Anonymous => Err(ServiceError::Unauthorized),
        GatewayAuthority::Unproven => {
            let header = request.headers().get("authorization").ok().flatten();
            let credential =
                bearer_credential(header.as_deref()).ok_or(ServiceError::Unauthorized)?;
            let service = QueueService::new(store, now);
            if let Some((credential_hash, worker_id)) =
                service.managed_worker_for_credential(&credential)?
            {
                return Ok(QueueAuthority::ManagedWorker {
                    credential_hash,
                    worker_id,
                });
            }
            service
                .worker_credential_hash(&credential)?
                .map(QueueAuthority::Worker)
                .ok_or(ServiceError::Unauthorized)
        }
    }
}

async fn read_initialization(request: &mut Request) -> Option<QueueInitialization> {
    let body = request.text().await.ok()?;
    serde_json::from_str::<QueueInitializationRequest>(&body)
        .ok()?
        .into_initialization()
}

fn gateway_authority(request: &Request) -> GatewayAuthority {
    request
        .headers()
        .get(AUTHORITY_HEADER)
        .ok()
        .flatten()
        .map_or(GatewayAuthority::Anonymous, |value| {
            GatewayAuthority::parse(&value)
        })
}

fn route_failure(error: &ServiceError) -> Result<Response> {
    let (status, code, _) = error.response();
    if status >= 500 {
        console_error!("cloudlease queue: durable route failed: {error}");
    }
    route_error(status, code.as_str(), &error.public_message())
}

fn protocol_failure_for_version(
    version: Option<WorkProtocolVersion>,
    error: &ServiceError,
) -> Result<Response> {
    let (status, code, retryable) = error.response();
    if status >= 500 {
        console_error!("cloudlease queue: durable transition failed: {error}");
    }
    // the sanitized message names which bound the request broke, which the wire
    // code alone cannot: a rejected result may be too large, may not match its
    // digest, or may not be retained by this queue at all
    protocol_error_with_version(version, status, code, &error.public_message(), retryable)
}

fn protocol_error_for_version(
    version: Option<WorkProtocolVersion>,
    status: u16,
    code: WorkErrorCode,
    retryable: bool,
) -> Result<Response> {
    let message = code.as_str().replace('_', " ");
    protocol_error_with_version(version, status, code, &message, retryable)
}

fn protocol_error_with_version(
    version: Option<WorkProtocolVersion>,
    status: u16,
    code: WorkErrorCode,
    message: &str,
    retryable: bool,
) -> Result<Response> {
    let response = WorkProtocolResponse::for_version(
        version.unwrap_or(WorkProtocolVersion::V3),
        WorkResult::Error(cloudlease_queue::WorkProtocolError {
            code,
            message: message.to_owned(),
            retryable,
        }),
    )
    .map_err(|error| worker::Error::RustError(error.to_string()))?;
    Response::from_json(&response).map(|response| response.with_status(status))
}

fn request_protocol_version(body: &str) -> Option<WorkProtocolVersion> {
    #[derive(serde::Deserialize)]
    struct VersionProbe {
        version: u16,
    }
    serde_json::from_str::<VersionProbe>(body)
        .ok()
        .and_then(|probe| WorkProtocolVersion::try_from(probe.version).ok())
}

fn handshake_failure(error: &ServiceError) -> Result<Response> {
    handshake_failure_for_version(WorkProtocolVersion::V3, error)
}

fn handshake_failure_for_version(
    version: WorkProtocolVersion,
    error: &ServiceError,
) -> Result<Response> {
    let (status, code, retryable) = error.response();
    if status >= 500 {
        console_error!("cloudlease queue: durable handshake failed: {error}");
    }
    handshake_error_with_version(version, status, code, &error.public_message(), retryable)
}

fn handshake_error_for_version(
    version: WorkProtocolVersion,
    status: u16,
    code: WorkErrorCode,
    retryable: bool,
) -> Result<Response> {
    let message = code.as_str().replace('_', " ");
    handshake_error_with_version(version, status, code, &message, retryable)
}

fn handshake_error_with_version(
    version: WorkProtocolVersion,
    status: u16,
    code: WorkErrorCode,
    message: &str,
    retryable: bool,
) -> Result<Response> {
    let response = WorkHandshakeResponse::for_version(
        version,
        WorkHandshakeResult::Error(cloudlease_queue::WorkProtocolError {
            code,
            message: message.to_owned(),
            retryable,
        }),
    );
    Response::from_json(&response).map(|response| response.with_status(status))
}

/// Builds an absolute alarm instant from epoch milliseconds
///
/// `ScheduledTime::from(i64)` is a relative offset, so an absolute instant has
/// to go through a JavaScript `Date`.
fn absolute_time(millis: i64) -> ScheduledTime {
    ScheduledTime::new(js_sys::Date::new(&JsValue::from_f64(millis as f64)))
}

#[cfg(test)]
mod tests {
    use cloudlease_queue::{ArtifactAccessOperation, ArtifactIssuerId, ArtifactLocation};

    use super::{
        ARTIFACT_ISSUER_BINDING, ArtifactIssuerRequest, ArtifactIssuerResponse, valid_issuer_expiry,
    };

    #[test]
    fn issuer_binding_is_fixed_and_request_carries_registry_identity() {
        assert_eq!(ARTIFACT_ISSUER_BINDING, "ARTIFACT_ISSUER");
        let request = ArtifactIssuerRequest {
            issuer_id: ArtifactIssuerId::new("issuer-a").unwrap(),
            location: ArtifactLocation::new("s3://bucket/object").unwrap(),
            operation: ArtifactAccessOperation::Read,
            expires_at_unix_seconds: 200,
        };
        let encoded = serde_json::to_value(request).unwrap();
        assert_eq!(encoded["issuer_id"], "issuer-a");
        assert_eq!(encoded["location"], "s3://bucket/object");
        assert_eq!(encoded["operation"], "read");
        assert_eq!(encoded["expires_at_unix_seconds"], 200);
        let mut with_extra = encoded;
        with_extra["extra"] = true.into();
        assert!(serde_json::from_value::<ArtifactIssuerRequest>(with_extra).is_err());
    }

    #[test]
    fn issuer_response_requires_a_bounded_future_expiry() {
        let valid = serde_json::json!({
            "url": "https://objects.example/object",
            "expires_at_unix_seconds": 150,
        });
        assert!(serde_json::from_value::<ArtifactIssuerResponse>(valid).is_ok());
        assert!(
            serde_json::from_value::<ArtifactIssuerResponse>(serde_json::json!({
                "url": "https://objects.example/object",
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ArtifactIssuerResponse>(serde_json::json!({
                "url": "https://objects.example/object",
                "expires_at_unix_seconds": 150,
                "extra": true,
            }))
            .is_err()
        );

        assert!(valid_issuer_expiry(149, 100, 200, 150));
        assert!(!valid_issuer_expiry(100, 100, 200, 150));
        assert!(!valid_issuer_expiry(201, 100, 200, 250));
        assert!(!valid_issuer_expiry(151, 100, 200, 150));
    }
}
