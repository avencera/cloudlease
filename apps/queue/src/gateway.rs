//! The stateless Worker gateway in front of the queue Durable Objects
//!
//! The gateway owns transport concerns only: routing, request limits, and the
//! two deployment-wide authorities. Every durable decision belongs to the
//! queue's Durable Object, so the gateway forwards the exact request bytes it
//! received. That keeps a completion's retained result identical to what the
//! worker sent, including whitespace and key order.

use cloudlease_queue::{
    CapacityError, MAX_QUEUE_OVERVIEW_STATUS_ERROR_BYTES, ManagedPoolId,
    ManagedQueueInitializationRequest, QueueCatalogEntry, QueueOverview, QueueOverviewPage,
    QueueOverviewStatus, QueueOverviewStatusError, QueueSummary, StoredWorkerProfile, WorkAction,
    WorkErrorCode, WorkHandshakeRequest, WorkHandshakeResponse, WorkHandshakeResult,
    WorkProtocolError, WorkProtocolRequest, WorkProtocolResponse, WorkProtocolVersion, WorkQueueId,
    WorkResult, WorkerCredential, WorkerProfile, WorkerProfileId,
};
use futures_util::StreamExt as _;
use serde::{Deserialize, Serialize};
use worker::js_sys::{Array, Promise, futures::JsFuture};
use worker::{
    Env, Headers, Method, Request, RequestInit, Response, Result, Stub, console_error,
    wasm_bindgen::JsValue,
};

use crate::{
    authority::{
        ADMIN_TOKEN_BINDING, AUTHORITY_HEADER, AuthorityError, Binding, DeploymentAuthorities,
        GatewayAuthority, OPERATOR_TOKEN_BINDING, PUBLIC_URL_BINDING, bearer_credential,
        requires_operator,
    },
    catalog_object::{
        CATALOG_NAMESPACE_BINDING, CATALOG_OBJECT_NAME, CatalogEnsureRequest, CatalogGetRequest,
        CatalogOperationKind, CatalogOperationPutRequest, CatalogOperationUpdate,
        CatalogPutRequest, CatalogRemoveRequest,
    },
    pool_object::{ManagedPoolInitializationRequest, POOL_NAMESPACE_BINDING},
    profile_object::{
        PROFILE_NAMESPACE_BINDING, PROFILE_OBJECT_NAME, ProfileGetRequest, ProfilePutRequest,
    },
    wire::{BootstrapExchangeRequest, QueueInitializationRequest, Readiness, RouteError},
};

/// Durable Object namespace binding that holds one object for each queue
pub const QUEUE_NAMESPACE_BINDING: &str = "QUEUES";
/// Maximum bytes accepted in one general HTTP request body
pub const MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;
/// Maximum bytes accepted in one queue-creation request body
pub const MAX_QUEUE_CREATION_REQUEST_BYTES: usize = 8 * 1024 * 1024;
/// Maximum bytes accepted in one capability handshake body
pub const MAX_HANDSHAKE_BYTES: usize = 16 * 1024;
/// Maximum bytes accepted when an operator labels a catalog entry
pub const MAX_CATALOG_REQUEST_BYTES: usize = 1024;
/// Maximum bytes accepted for one immutable worker profile
pub const MAX_PROFILE_REQUEST_BYTES: usize = 64 * 1024;

const AUTHORIZATION_HEADER: &str = "authorization";
/// Internal origin for requests the gateway sends to a Durable Object
const INTERNAL_ORIGIN: &str = "https://cloudlease.internal";

/// Routes one inbound request
pub async fn route(request: Request, env: Env) -> Result<Response> {
    if let Some(route) = managed_pool_route(&request) {
        return match (request.method(), route) {
            (Method::Get, ManagedPoolRoute::Status(pool_id)) => {
                managed_pool_status(request, &env, pool_id).await
            }
            (Method::Post, ManagedPoolRoute::Cancel(pool_id)) => {
                cancel_managed_pool(request, &env, pool_id).await
            }
            _ => route_error(404, "not_found", "unknown route"),
        };
    }
    if let Some(profile_id) = profile_entry_route(&request) {
        return match request.method() {
            Method::Get => get_worker_profile(request, &env, profile_id).await,
            _ => route_error(404, "not_found", "unknown route"),
        };
    }
    if let Some(route) = catalog_route(&request) {
        match (request.method(), route) {
            (Method::Get, CatalogRoute::Identity(queue_id)) => {
                return queue_identity(request, &env, queue_id).await;
            }
            (Method::Get, CatalogRoute::Definition(queue_id)) => {
                return queue_definition(request, &env, queue_id).await;
            }
            (Method::Get, CatalogRoute::ProtocolVersion(queue_id)) => {
                return queue_read(request, &env, queue_id, "/protocol-version").await;
            }
            (Method::Get, CatalogRoute::RequeueEligibility(queue_id)) => {
                return queue_read(request, &env, queue_id, "/requeue-eligibility").await;
            }
            (Method::Get, CatalogRoute::Entry(queue_id)) => {
                return get_catalog_entry(request, &env, queue_id).await;
            }
            (Method::Put, CatalogRoute::Entry(queue_id)) => {
                return put_catalog_entry(request, &env, queue_id).await;
            }
            (Method::Delete, CatalogRoute::Entry(queue_id)) => {
                return remove_catalog_entry(request, &env, queue_id).await;
            }
            (Method::Put, CatalogRoute::Operation(queue_id, kind)) => {
                return put_catalog_operation(request, &env, queue_id, kind).await;
            }
            _ => return route_error(404, "not_found", "unknown route"),
        }
    }
    match (request.method(), request.path().as_str()) {
        (Method::Get, "/v1/ready") => readiness(request, &env),
        (Method::Get, "/v1/queues") => list_catalog(request, &env).await,
        (Method::Get, "/v1/queue-overviews") => queue_overviews(request, &env).await,
        (Method::Post, "/v1/queues") => initialize_queue(request, &env).await,
        (Method::Post, "/v1/managed-queues") => initialize_managed_queue(request, &env).await,
        (Method::Get, "/v1/worker-profiles") => list_worker_profiles(request, &env).await,
        (Method::Post, "/v1/worker-profiles") => put_worker_profile(request, &env).await,
        (Method::Get, "/v1/status") => queue_status(request, &env).await,
        (Method::Post, "/v1/work") => work(request, &env).await,
        (Method::Post, "/v1/work/handshake") => handshake(request, &env).await,
        (Method::Post, "/v1/work/bootstrap") => bootstrap(request, &env).await,
        _ => route_error(404, "not_found", "unknown route"),
    }
}

/// Routes a signed managed worker bootstrap to its queue owner
async fn bootstrap(request: Request, env: &Env) -> Result<Response> {
    let mut request = request;
    let body = match read_body(&mut request, RequestBodyLimit::Profile).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Ok(exchange) = serde_json::from_str::<BootstrapExchangeRequest>(&body) else {
        return route_error(400, "invalid_request", "bootstrap body is not valid");
    };
    forward(
        &queue_stub(env, &exchange.queue_id)?,
        "/bootstrap",
        GatewayAuthority::Anonymous,
        None,
        Some(body),
    )
    .await
}

/// Stores one immutable administrator-owned worker profile
async fn put_worker_profile(request: Request, env: &Env) -> Result<Response> {
    let authorities = match authorities(env) {
        Ok(authorities) => authorities,
        Err(error) => return misconfigured(&error),
    };
    let mut request = request;
    let authorization = header(&request, AUTHORIZATION_HEADER);
    if authorities.classify(bearer_credential(authorization.as_deref()).as_ref())
        != GatewayAuthority::Admin
    {
        return route_error(
            401,
            "unauthorized",
            "worker profile creation needs the admin token",
        );
    }
    let body = match read_body(&mut request, RequestBodyLimit::Profile).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Ok(profile) = serde_json::from_str::<WorkerProfile>(&body) else {
        return route_error(400, "invalid_request", "worker profile body is not valid");
    };
    let body = serde_json::to_string(&ProfilePutRequest { profile })
        .map_err(|error| worker::Error::RustError(error.to_string()))?;
    forward(
        &profile_stub(env)?,
        "/put",
        GatewayAuthority::Admin,
        None,
        Some(body),
    )
    .await
}

/// Returns a bounded page of immutable worker profiles
async fn list_worker_profiles(request: Request, env: &Env) -> Result<Response> {
    let authority = match operator_or_admin(&request, env) {
        Ok(authority) => authority,
        Err(response) => return response,
    };
    let query = request
        .url()
        .ok()
        .and_then(|url| url.query().map(ToOwned::to_owned));
    let path = query.map_or_else(|| "/list".to_owned(), |query| format!("/list?{query}"));
    forward(&profile_stub(env)?, &path, authority, None, None).await
}

/// Returns one exact worker profile
async fn get_worker_profile(
    request: Request,
    env: &Env,
    profile_id: WorkerProfileId,
) -> Result<Response> {
    let authority = match operator_or_admin(&request, env) {
        Ok(authority) => authority,
        Err(response) => return response,
    };
    let body = serde_json::to_string(&ProfileGetRequest { profile_id })
        .map_err(|error| worker::Error::RustError(error.to_string()))?;
    forward(&profile_stub(env)?, "/get", authority, None, Some(body)).await
}

fn operator_or_admin(
    request: &Request,
    env: &Env,
) -> std::result::Result<GatewayAuthority, Result<Response>> {
    let authorities = authorities(env).map_err(|error| misconfigured(&error))?;
    let authorization = header(request, AUTHORIZATION_HEADER);
    let authority = authorities.classify(bearer_credential(authorization.as_deref()).as_ref());
    if matches!(
        authority,
        GatewayAuthority::Admin | GatewayAuthority::Operator
    ) {
        return Ok(authority);
    }
    Err(route_error(
        401,
        "unauthorized",
        "worker profiles need administrator or operator authority",
    ))
}

/// Reports whether the deployment can authenticate requests at all
///
/// The reason stays out of the response body: a misconfiguration message would
/// reveal which secret is wrong.
fn readiness(request: Request, env: &Env) -> Result<Response> {
    let authorities = match authorities(env) {
        Ok(authorities) => authorities,
        Err(error) => {
            console_error!("cloudlease queue: gateway is not configured: {error}");
            return Response::from_json(&Readiness { ready: false })
                .map(|response| response.with_status(503));
        }
    };
    let authorization = header(&request, AUTHORIZATION_HEADER);
    let authority = authorities.classify(bearer_credential(authorization.as_deref()).as_ref());
    if !matches!(
        authority,
        GatewayAuthority::Admin | GatewayAuthority::Operator
    ) {
        return route_error(
            401,
            "unauthorized",
            "readiness needs administrator or operator authority",
        );
    }

    Response::from_json(&Readiness { ready: true })
}

/// Creates one queue, or confirms that the identical queue already exists
async fn initialize_queue(request: Request, env: &Env) -> Result<Response> {
    let authorities = match authorities(env) {
        Ok(authorities) => authorities,
        Err(error) => return misconfigured(&error),
    };
    let mut request = request;
    let authorization = header(&request, AUTHORIZATION_HEADER);
    if authorities.classify(bearer_credential(authorization.as_deref()).as_ref())
        != GatewayAuthority::Admin
    {
        return route_error(
            401,
            "unauthorized",
            "queue initialization needs the admin token",
        );
    }
    let body = match read_body(&mut request, RequestBodyLimit::QueueCreation).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Ok(initialization) = serde_json::from_str::<QueueInitializationRequest>(&body) else {
        return route_error(
            400,
            "invalid_request",
            "queue initialization body is not valid",
        );
    };
    // a worker token the gateway recognizes as a deployment secret would hand
    // every worker on this queue deployment-wide admin or operator authority; a
    // token the gateway cannot parse at all is the object's rejection to make
    if WorkerCredential::parse(initialization.worker_token.as_str())
        .is_ok_and(|token| authorities.classify(Some(&token)) != GatewayAuthority::Unproven)
    {
        return route_error(
            400,
            "invalid_request",
            "worker_token must differ from the deployment admin and operator secrets",
        );
    }

    let queue_id = initialization.request.queue_id.clone();
    let stub = queue_stub(env, &queue_id)?;
    let response = forward(&stub, "/init", GatewayAuthority::Admin, None, Some(body)).await?;
    if response.status_code() >= 300 {
        return Ok(response);
    }
    if ensure_catalog_entry(env, &queue_id).await.is_err() {
        return route_error(
            503,
            "state_unavailable",
            "queue was initialized but its catalog entry is not yet available; retry safely",
        );
    }
    Ok(response)
}

/// Creates one managed-only queue and its separate pool controller
async fn initialize_managed_queue(request: Request, env: &Env) -> Result<Response> {
    let authorities = match authorities(env) {
        Ok(authorities) => authorities,
        Err(error) => return misconfigured(&error),
    };
    let mut request = request;
    let authorization = header(&request, AUTHORIZATION_HEADER);
    if authorities.classify(bearer_credential(authorization.as_deref()).as_ref())
        != GatewayAuthority::Admin
    {
        return route_error(
            401,
            "unauthorized",
            "managed queue initialization needs the admin token",
        );
    }
    let body = match read_body(&mut request, RequestBodyLimit::QueueCreation).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Ok(initialization) = serde_json::from_str::<ManagedQueueInitializationRequest>(&body)
    else {
        return route_error(400, "invalid_request", "managed queue body is not valid");
    };
    if initialization.request.queue_id != initialization.pool.queue_id {
        return route_error(
            400,
            "invalid_request",
            "managed queue and pool identities differ",
        );
    }

    let profile_body = serde_json::to_string(&ProfileGetRequest {
        profile_id: initialization.pool.profile_id.clone(),
    })
    .map_err(|error| worker::Error::RustError(error.to_string()))?;
    let mut profile_response = forward(
        &profile_stub(env)?,
        "/get",
        GatewayAuthority::Admin,
        None,
        Some(profile_body),
    )
    .await?;
    if profile_response.status_code() >= 300 {
        return Ok(profile_response);
    }
    let profile = match profile_response.json::<StoredWorkerProfile>().await {
        Ok(profile) => profile,
        Err(_) => {
            return route_error(
                503,
                "state_unavailable",
                "worker profile lookup returned invalid state",
            );
        }
    };
    match initialization.pool.validate_for(&profile.profile) {
        Ok(()) => {}
        Err(CapacityError::SpendCapUnsupported) => {
            return route_error(
                400,
                "invalid_request",
                "spend_cap_cents applies only to Vast.ai pools",
            );
        }
        Err(_) => {
            return route_error(
                409,
                "profile_conflict",
                "managed pool does not match the immutable worker profile",
            );
        }
    }

    let queue_id = initialization.request.queue_id.clone();
    let response = forward(
        &queue_stub(env, &queue_id)?,
        "/init-managed",
        GatewayAuthority::Admin,
        None,
        Some(body),
    )
    .await?;
    if response.status_code() >= 300 {
        return Ok(response);
    }
    if ensure_catalog_entry(env, &queue_id).await.is_err() {
        return route_error(
            503,
            "state_unavailable",
            "managed queue exists but its catalog entry is not available; retry safely",
        );
    }

    let public_url = match PUBLIC_URL_BINDING.read(env) {
        Some(value) => value,
        None => {
            return route_error(
                503,
                "not_configured",
                "managed worker public URL is not configured",
            );
        }
    };
    let public_url = public_url.trim_end_matches('/');
    if !public_url.starts_with("https://") || public_url.len() > 2000 {
        return route_error(
            503,
            "not_configured",
            "managed worker public URL is not configured",
        );
    }
    let pool_id = initialization.pool.pool_id.clone();
    let pool_body = serde_json::to_string(&ManagedPoolInitializationRequest {
        queue_deadline_unix_seconds: initialization.request.deadline_unix_seconds,
        pool: initialization.pool,
        profile: profile.profile,
        bootstrap_url: format!("{public_url}/v1/work/bootstrap"),
    })
    .map_err(|error| worker::Error::RustError(error.to_string()))?;
    forward(
        &pool_stub(env, &pool_id)?,
        "/init",
        GatewayAuthority::Admin,
        None,
        Some(pool_body),
    )
    .await
}

async fn managed_pool_status(
    request: Request,
    env: &Env,
    pool_id: ManagedPoolId,
) -> Result<Response> {
    let authority = match operator_or_admin(&request, env) {
        Ok(authority) => authority,
        Err(response) => return response,
    };
    forward(&pool_stub(env, &pool_id)?, "/status", authority, None, None).await
}

async fn cancel_managed_pool(
    request: Request,
    env: &Env,
    pool_id: ManagedPoolId,
) -> Result<Response> {
    let authorities = match authorities(env) {
        Ok(authorities) => authorities,
        Err(error) => return misconfigured(&error),
    };
    let authorization = header(&request, AUTHORIZATION_HEADER);
    let authority = authorities.classify(bearer_credential(authorization.as_deref()).as_ref());
    if authority != GatewayAuthority::Operator {
        return route_error(
            401,
            "unauthorized",
            "managed pool cancel needs the operator token",
        );
    }
    forward(
        &pool_stub(env, &pool_id)?,
        "/cancel",
        GatewayAuthority::Operator,
        None,
        None,
    )
    .await
}

/// Returns a bounded page of deployment queue catalog entries
async fn list_catalog(request: Request, env: &Env) -> Result<Response> {
    let authorities = match authorities(env) {
        Ok(authorities) => authorities,
        Err(error) => return misconfigured(&error),
    };
    let authorization = header(&request, AUTHORIZATION_HEADER);
    if authorities.classify(bearer_credential(authorization.as_deref()).as_ref())
        != GatewayAuthority::Operator
    {
        return route_error(
            401,
            "unauthorized",
            "queue catalog needs the operator token",
        );
    }
    let query = request
        .url()
        .ok()
        .and_then(|url| url.query().map(ToOwned::to_owned));
    let path = query.map_or_else(|| "/list".to_owned(), |query| format!("/list?{query}"));
    let stub = catalog_stub(env)?;
    forward(&stub, &path, GatewayAuthority::Operator, None, None).await
}

/// Returns one bounded catalog page with compact status reads in catalog order
async fn queue_overviews(request: Request, env: &Env) -> Result<Response> {
    let authorities = match authorities(env) {
        Ok(authorities) => authorities,
        Err(error) => return misconfigured(&error),
    };
    let authorization = header(&request, AUTHORIZATION_HEADER);
    let authority = authorities.classify(bearer_credential(authorization.as_deref()).as_ref());
    if !may_read_queue_overviews(authority) {
        return route_error(
            401,
            "unauthorized",
            "queue overviews need the operator token",
        );
    }
    let (before, limit) = match crate::catalog_object::list_query(&request) {
        Ok(query) => query,
        Err(message) => return route_error(400, "invalid_request", message),
    };
    let path = before.map_or_else(
        || format!("/list?limit={limit}"),
        |before| format!("/list?limit={limit}&before_queue_id={before}"),
    );
    let mut catalog = forward(
        &catalog_stub(env)?,
        &path,
        GatewayAuthority::Operator,
        None,
        None,
    )
    .await?;
    if catalog.status_code() >= 300 {
        return Ok(catalog);
    }
    let catalog = match catalog.json::<QueueCatalogPage>().await {
        Ok(catalog) => catalog,
        Err(_) => {
            return route_error(
                503,
                "state_unavailable",
                "queue catalog returned invalid state",
            );
        }
    };
    let queues = read_queue_overviews(env, catalog.queues).await?;
    Response::from_json(&QueueOverviewPage {
        queues,
        next_before_queue_id: catalog.next_before_queue_id,
    })
}

fn may_read_queue_overviews(authority: GatewayAuthority) -> bool {
    authority == GatewayAuthority::Operator
}

/// Catalog data needed to assemble one overview page
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct QueueCatalogPage {
    queues: Vec<QueueCatalogEntry>,
    next_before_queue_id: Option<WorkQueueId>,
}

/// The transport value used to keep one failed queue read local to its row
#[derive(Debug, Serialize, Deserialize)]
enum QueueOverviewRead {
    Available(QueueOverviewStatus),
    Unavailable(QueueOverviewStatusError),
}

/// Reads queue status in parallel while preserving the catalog's order
async fn read_queue_overviews(
    env: &Env,
    entries: Vec<QueueCatalogEntry>,
) -> Result<Vec<QueueOverview>> {
    let promises = Array::new();
    for entry in &entries {
        let stub = queue_stub(env, &entry.queue_id)?;
        let promise = worker::wasm_bindgen_futures::future_to_promise(async move {
            let result = read_queue_overview(&stub).await;
            let serialized = serde_json::to_string(&result).unwrap_or_else(|_| {
                serde_json::to_string(&QueueOverviewRead::Unavailable(generic_status_error()))
                    .unwrap_or_default()
            });
            Ok(JsValue::from_str(&serialized))
        });
        promises.push(&promise);
    }
    let values = match JsFuture::from(Promise::all(promises.as_ref())).await {
        Ok(values) => Array::from(&values),
        Err(_) => {
            return Ok(assemble_queue_overviews(entries, Vec::new()));
        }
    };
    let reads = (0..entries.len())
        .map(|index| {
            values
                .get(index as u32)
                .as_string()
                .and_then(|serialized| serde_json::from_str::<QueueOverviewRead>(&serialized).ok())
        })
        .collect();
    Ok(assemble_queue_overviews(entries, reads))
}

fn assemble_queue_overviews(
    entries: Vec<QueueCatalogEntry>,
    reads: Vec<Option<QueueOverviewRead>>,
) -> Vec<QueueOverview> {
    entries
        .into_iter()
        .enumerate()
        .map(
            |(index, entry)| match reads.get(index).and_then(Option::as_ref) {
                Some(QueueOverviewRead::Available(status)) => {
                    QueueOverview::available(entry, status.clone())
                }
                Some(QueueOverviewRead::Unavailable(error)) => {
                    QueueOverview::unavailable(entry, error.clone())
                }
                None => QueueOverview::unavailable(entry, generic_status_error()),
            },
        )
        .collect()
}

/// Reads one queue's compact status without allowing a queue failure to escape
async fn read_queue_overview(stub: &Stub) -> QueueOverviewRead {
    let mut response =
        match forward(stub, "/overview", GatewayAuthority::Operator, None, None).await {
            Ok(response) => response,
            Err(_) => return QueueOverviewRead::Unavailable(generic_status_error()),
        };
    if response.status_code() >= 300 {
        return QueueOverviewRead::Unavailable(status_error_from_response(&mut response).await);
    }
    match response.json::<QueueOverviewStatus>().await {
        Ok(status) => QueueOverviewRead::Available(status),
        Err(_) => QueueOverviewRead::Unavailable(generic_status_error()),
    }
}

/// Extracts a bounded public error from a failed queue-object response
async fn status_error_from_response(response: &mut worker::Response) -> QueueOverviewStatusError {
    let message = response
        .json::<RouteError>()
        .await
        .ok()
        .map(|error| error.message)
        .unwrap_or_else(|| "queue status is not available".to_owned());
    bounded_status_error(&message)
}

fn generic_status_error() -> QueueOverviewStatusError {
    QueueOverviewStatusError::new("queue status is not available")
        .expect("the fixed queue overview error is valid")
}

fn bounded_status_error(message: &str) -> QueueOverviewStatusError {
    let mut end = message.len().min(MAX_QUEUE_OVERVIEW_STATUS_ERROR_BYTES);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    QueueOverviewStatusError::new(&message[..end]).unwrap_or_else(|_| generic_status_error())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogLabelRequest {
    label: Option<String>,
}

#[derive(Deserialize)]
struct CatalogRemovalStatus {
    summary: QueueSummary,
}

enum CatalogRoute {
    Entry(WorkQueueId),
    Identity(WorkQueueId),
    Definition(WorkQueueId),
    ProtocolVersion(WorkQueueId),
    RequeueEligibility(WorkQueueId),
    Operation(WorkQueueId, CatalogOperationKind),
}

enum ManagedPoolRoute {
    Status(ManagedPoolId),
    Cancel(ManagedPoolId),
}

/// Returns one registered queue and its external operation state
async fn get_catalog_entry(request: Request, env: &Env, queue_id: WorkQueueId) -> Result<Response> {
    let authorities = match authorities(env) {
        Ok(authorities) => authorities,
        Err(error) => return misconfigured(&error),
    };
    let authorization = header(&request, AUTHORIZATION_HEADER);
    if authorities.classify(bearer_credential(authorization.as_deref()).as_ref())
        != GatewayAuthority::Operator
    {
        return route_error(
            401,
            "unauthorized",
            "queue catalog needs the operator token",
        );
    }
    let body = serde_json::to_string(&CatalogGetRequest { queue_id })
        .map_err(|error| worker::Error::RustError(error.to_string()))?;
    let stub = catalog_stub(env)?;
    forward(&stub, "/get", GatewayAuthority::Operator, None, Some(body)).await
}

/// Returns the immutable identity of one queue definition
async fn queue_identity(request: Request, env: &Env, queue_id: WorkQueueId) -> Result<Response> {
    let authority = match operator_or_admin(&request, env) {
        Ok(authority) => authority,
        Err(response) => return response,
    };
    forward(
        &queue_stub(env, &queue_id)?,
        "/identity",
        authority,
        None,
        None,
    )
    .await
}

/// Forwards one read-only operator or admin view to the queue owner
async fn queue_read(
    request: Request,
    env: &Env,
    queue_id: WorkQueueId,
    path: &str,
) -> Result<Response> {
    let authority = match operator_or_admin(&request, env) {
        Ok(authority) => authority,
        Err(response) => return response,
    };
    forward(&queue_stub(env, &queue_id)?, path, authority, None, None).await
}

/// Returns the exact non-secret request used to create one queue
async fn queue_definition(request: Request, env: &Env, queue_id: WorkQueueId) -> Result<Response> {
    let authority = match operator_or_admin(&request, env) {
        Ok(authority) => authority,
        Err(response) => return response,
    };
    forward(
        &queue_stub(env, &queue_id)?,
        "/definition",
        authority,
        None,
        None,
    )
    .await
}

/// Registers an existing queue and writes its optional dashboard label
async fn put_catalog_entry(request: Request, env: &Env, queue_id: WorkQueueId) -> Result<Response> {
    let authorities = match authorities(env) {
        Ok(authorities) => authorities,
        Err(error) => return misconfigured(&error),
    };
    let authorization = header(&request, AUTHORIZATION_HEADER);
    if authorities.classify(bearer_credential(authorization.as_deref()).as_ref())
        != GatewayAuthority::Operator
    {
        return route_error(
            401,
            "unauthorized",
            "queue catalog needs the operator token",
        );
    }
    let status_stub = queue_stub(env, &queue_id)?;
    let status = forward(
        &status_stub,
        "/status",
        GatewayAuthority::Operator,
        None,
        None,
    )
    .await?;
    if status.status_code() >= 300 {
        return Ok(status);
    }
    let mut request = request;
    let body = match read_body(&mut request, RequestBodyLimit::Catalog).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Ok(label) = serde_json::from_str::<CatalogLabelRequest>(&body) else {
        return route_error(400, "invalid_request", "queue catalog body is not valid");
    };
    let body = serde_json::to_string(&CatalogPutRequest {
        queue_id,
        label: label.label,
    })
    .map_err(|error| worker::Error::RustError(error.to_string()))?;
    let stub = catalog_stub(env)?;
    forward(&stub, "/put", GatewayAuthority::Operator, None, Some(body)).await
}

/// Removes one terminal queue from the deployment catalog
async fn remove_catalog_entry(
    request: Request,
    env: &Env,
    queue_id: WorkQueueId,
) -> Result<Response> {
    let authorities = match authorities(env) {
        Ok(authorities) => authorities,
        Err(error) => return misconfigured(&error),
    };
    let authorization = header(&request, AUTHORIZATION_HEADER);
    if authorities.classify(bearer_credential(authorization.as_deref()).as_ref())
        != GatewayAuthority::Operator
    {
        return route_error(
            401,
            "unauthorized",
            "queue catalog needs the operator token",
        );
    }

    let status_stub = queue_stub(env, &queue_id)?;
    let mut response = forward(
        &status_stub,
        "/status",
        GatewayAuthority::Operator,
        None,
        None,
    )
    .await?;
    if response.status_code() >= 300 {
        return Ok(response);
    }
    let status = match response.json::<CatalogRemovalStatus>().await {
        Ok(status) => status,
        Err(_) => {
            return route_error(
                503,
                "state_unavailable",
                "queue status could not be checked before catalog removal",
            );
        }
    };
    if !status.summary.state.is_terminal() {
        return route_error(
            409,
            "queue_active",
            "active or cancelling queues cannot be removed from the catalog",
        );
    }

    let body = serde_json::to_string(&CatalogRemoveRequest { queue_id })
        .map_err(|error| worker::Error::RustError(error.to_string()))?;
    let stub = catalog_stub(env)?;
    forward(
        &stub,
        "/remove",
        GatewayAuthority::Operator,
        None,
        Some(body),
    )
    .await
}

/// Records export or provider-cleanup progress for one queue
async fn put_catalog_operation(
    request: Request,
    env: &Env,
    queue_id: WorkQueueId,
    kind: CatalogOperationKind,
) -> Result<Response> {
    let authorities = match authorities(env) {
        Ok(authorities) => authorities,
        Err(error) => return misconfigured(&error),
    };
    let authorization = header(&request, AUTHORIZATION_HEADER);
    if authorities.classify(bearer_credential(authorization.as_deref()).as_ref())
        != GatewayAuthority::Operator
    {
        return route_error(
            401,
            "unauthorized",
            "queue operation updates need the operator token",
        );
    }
    let status_stub = queue_stub(env, &queue_id)?;
    let status = forward(
        &status_stub,
        "/status",
        GatewayAuthority::Operator,
        None,
        None,
    )
    .await?;
    if status.status_code() >= 300 {
        return Ok(status);
    }
    let mut request = request;
    let body = match read_body(&mut request, RequestBodyLimit::Catalog).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Ok(operation) = serde_json::from_str::<CatalogOperationUpdate>(&body) else {
        return route_error(400, "invalid_request", "queue operation body is not valid");
    };
    let body = serde_json::to_string(&CatalogOperationPutRequest {
        queue_id,
        kind,
        operation,
    })
    .map_err(|error| worker::Error::RustError(error.to_string()))?;
    let stub = catalog_stub(env)?;
    forward(
        &stub,
        "/operation",
        GatewayAuthority::Operator,
        None,
        Some(body),
    )
    .await
}

async fn ensure_catalog_entry(env: &Env, queue_id: &WorkQueueId) -> Result<()> {
    let body = serde_json::to_string(&CatalogEnsureRequest {
        queue_id: queue_id.clone(),
    })
    .map_err(|error| worker::Error::RustError(error.to_string()))?;
    let stub = catalog_stub(env)?;
    let response = forward(&stub, "/ensure", GatewayAuthority::Admin, None, Some(body)).await?;
    if response.status_code() >= 300 {
        return Err(worker::Error::RustError(
            "queue catalog rejected registration".to_owned(),
        ));
    }
    Ok(())
}

/// Returns queue status, in operator or worker detail
async fn queue_status(request: Request, env: &Env) -> Result<Response> {
    let authorities = match authorities(env) {
        Ok(authorities) => authorities,
        Err(error) => return misconfigured(&error),
    };
    let Some(queue_id) = query_queue_id(&request) else {
        return route_error(
            400,
            "invalid_request",
            "queue_id must be a canonical UUIDv7",
        );
    };
    let authorization = header(&request, AUTHORIZATION_HEADER);
    let authority = authorities.classify(bearer_credential(authorization.as_deref()).as_ref());
    // the admin secret creates queues; reading one needs operator or worker authority
    if !matches!(
        authority,
        GatewayAuthority::Operator | GatewayAuthority::Unproven
    ) {
        return route_error(
            401,
            "unauthorized",
            "status needs an operator or worker token",
        );
    }

    let stub = queue_stub(env, &queue_id)?;
    forward(
        &stub,
        "/status",
        authority,
        unproven_credential(authority, authorization),
        None,
    )
    .await
}

/// Returns the credential only when the queue object still has to verify it
///
/// A queue object resolves an unproven credential against its own verifier and
/// reads the header for nothing else, so a deployment secret never has to leave
/// the gateway.
fn unproven_credential(
    authority: GatewayAuthority,
    authorization: Option<String>,
) -> Option<String> {
    match authority {
        GatewayAuthority::Unproven => authorization,
        _ => None,
    }
}

/// The one envelope field every protocol version is guaranteed to share
///
/// Every other field is version-specific, so this ignores them.
#[derive(Deserialize)]
struct ProtocolVersion {
    version: u16,
}

enum ProtocolDecodeError {
    Malformed,
    Unsupported,
    InvalidForVersion(WorkProtocolVersion),
}

fn decode_work_request(
    body: &str,
) -> std::result::Result<(WorkProtocolVersion, WorkProtocolRequest), ProtocolDecodeError> {
    let probe = serde_json::from_str::<ProtocolVersion>(body)
        .map_err(|_| ProtocolDecodeError::Malformed)?;
    let version = WorkProtocolVersion::try_from(probe.version)
        .map_err(|_| ProtocolDecodeError::Unsupported)?;
    let request = serde_json::from_str::<WorkProtocolRequest>(body)
        .map_err(|_| ProtocolDecodeError::InvalidForVersion(version))?;
    Ok((version, request))
}

/// Serves one versioned work-protocol action
async fn work(request: Request, env: &Env) -> Result<Response> {
    let authorities = match authorities(env) {
        Ok(authorities) => authorities,
        Err(error) => {
            console_error!("cloudlease queue: gateway is not configured: {error}");
            return protocol_error(503, WorkErrorCode::StateUnavailable, true);
        }
    };
    let mut request = request;
    let authorization = header(&request, AUTHORIZATION_HEADER);
    let body = match read_protocol_body(&mut request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    // the version is read before the envelope so that a later protocol version,
    // whose body this build cannot decode, still answers unsupported_version
    let (version, protocol_request) = match decode_work_request(&body) {
        Ok(request) => request,
        Err(ProtocolDecodeError::Malformed) => {
            return protocol_error(400, WorkErrorCode::InvalidRequest, false);
        }
        Err(ProtocolDecodeError::Unsupported) => {
            return protocol_error(400, WorkErrorCode::UnsupportedVersion, false);
        }
        Err(ProtocolDecodeError::InvalidForVersion(version)) => {
            return protocol_error_for_version(version, 400, WorkErrorCode::InvalidRequest, false);
        }
    };

    let authority = authorities.classify(bearer_credential(authorization.as_deref()).as_ref());
    // an operator credential must not be able to claim or complete work, and a
    // worker credential must not be able to cancel or inspect a queue
    let allowed = if requires_operator(&protocol_request.action) {
        authority == GatewayAuthority::Operator
    } else {
        authority == GatewayAuthority::Unproven
    };
    if !allowed {
        return protocol_error_for_version(version, 401, WorkErrorCode::Unauthorized, false);
    }

    let stub = queue_stub(env, action_queue_id(&protocol_request.action))?;
    forward(
        &stub,
        "/work",
        authority,
        unproven_credential(authority, authorization),
        Some(body),
    )
    .await
}

/// Negotiates one worker capability document before registration or claim
async fn handshake(request: Request, env: &Env) -> Result<Response> {
    let authorities = match authorities(env) {
        Ok(authorities) => authorities,
        Err(error) => {
            console_error!("cloudlease queue: gateway is not configured: {error}");
            return handshake_error(503, WorkErrorCode::StateUnavailable, true);
        }
    };
    let mut request = request;
    let authorization = header(&request, AUTHORIZATION_HEADER);
    let body = match read_handshake_body(&mut request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Ok(probe) = serde_json::from_str::<ProtocolVersion>(&body) else {
        return handshake_error(400, WorkErrorCode::InvalidRequest, false);
    };
    let Some(version) = WorkProtocolVersion::try_from(probe.version).ok() else {
        return handshake_error(400, WorkErrorCode::UnsupportedVersion, false);
    };
    let Ok(handshake) = serde_json::from_str::<WorkHandshakeRequest>(&body) else {
        return handshake_error_for_version(version, 400, WorkErrorCode::InvalidRequest, false);
    };
    let authority = authorities.classify(bearer_credential(authorization.as_deref()).as_ref());
    if authority != GatewayAuthority::Unproven {
        return handshake_error_for_version(version, 401, WorkErrorCode::Unauthorized, false);
    }

    let stub = queue_stub(env, &handshake.queue_id)?;
    forward(
        &stub,
        "/handshake",
        authority,
        unproven_credential(authority, authorization),
        Some(body),
    )
    .await
}

/// Sends a request to the Durable Object that owns one queue
async fn forward(
    stub: &Stub,
    path: &str,
    authority: GatewayAuthority,
    authorization: Option<String>,
    body: Option<String>,
) -> Result<Response> {
    let headers = Headers::new();
    headers.set(AUTHORITY_HEADER, authority.as_str())?;
    if let Some(authorization) = authorization {
        headers.set(AUTHORIZATION_HEADER, &authorization)?;
    }
    let mut init = RequestInit::new();
    init.with_headers(headers);
    match body {
        Some(body) => {
            init.with_method(Method::Post)
                .with_body(Some(JsValue::from_str(&body)));
        }
        None => {
            init.with_method(Method::Get);
        }
    }
    let request = Request::new_with_init(&format!("{INTERNAL_ORIGIN}{path}"), &init)?;
    stub.fetch_with_request(request).await
}

fn queue_stub(env: &Env, queue_id: &WorkQueueId) -> Result<Stub> {
    env.durable_object(QUEUE_NAMESPACE_BINDING)?
        .get_by_name(queue_id.as_str())
}

fn catalog_stub(env: &Env) -> Result<Stub> {
    env.durable_object(CATALOG_NAMESPACE_BINDING)?
        .get_by_name(CATALOG_OBJECT_NAME)
}

fn profile_stub(env: &Env) -> Result<Stub> {
    env.durable_object(PROFILE_NAMESPACE_BINDING)?
        .get_by_name(PROFILE_OBJECT_NAME)
}

fn pool_stub(env: &Env, pool_id: &ManagedPoolId) -> Result<Stub> {
    env.durable_object(POOL_NAMESPACE_BINDING)?
        .get_by_name(pool_id.as_str())
}

/// Loads the two deployment authorities from their secret bindings
fn authorities(env: &Env) -> std::result::Result<DeploymentAuthorities, AuthorityError> {
    let admin = secret(env, ADMIN_TOKEN_BINDING)?;
    let operator = secret(env, OPERATOR_TOKEN_BINDING)?;
    DeploymentAuthorities::new(&admin, &operator)
}

fn secret(env: &Env, binding: Binding) -> std::result::Result<String, AuthorityError> {
    binding
        .read(env)
        .ok_or(AuthorityError::Missing(binding.name))
}

/// Answers a request the deployment cannot authenticate at all
///
/// The specific fault reaches the log, never the caller.
fn misconfigured(error: &AuthorityError) -> Result<Response> {
    console_error!("cloudlease queue: gateway is not configured: {error}");
    route_error(503, "not_configured", "deployment authorities are unusable")
}

fn header(request: &Request, name: &str) -> Option<String> {
    request.headers().get(name).ok().flatten()
}

fn query_queue_id(request: &Request) -> Option<WorkQueueId> {
    request
        .url()
        .ok()?
        .query_pairs()
        .find(|(key, _)| key == "queue_id")?
        .1
        .parse()
        .ok()
}

fn catalog_route(request: &Request) -> Option<CatalogRoute> {
    let path = request.path();
    let mut segments = path.strip_prefix("/v1/queues/")?.split('/');
    let queue_id = segments.next()?.parse().ok()?;
    match (segments.next(), segments.next(), segments.next()) {
        (None, None, None) => Some(CatalogRoute::Entry(queue_id)),
        (Some("identity"), None, None) => Some(CatalogRoute::Identity(queue_id)),
        (Some("definition"), None, None) => Some(CatalogRoute::Definition(queue_id)),
        (Some("protocol-version"), None, None) => Some(CatalogRoute::ProtocolVersion(queue_id)),
        (Some("requeue-eligibility"), None, None) => {
            Some(CatalogRoute::RequeueEligibility(queue_id))
        }
        (Some("operations"), Some("result_export"), None) => Some(CatalogRoute::Operation(
            queue_id,
            CatalogOperationKind::ResultExport,
        )),
        (Some("operations"), Some("provider_cleanup"), None) => Some(CatalogRoute::Operation(
            queue_id,
            CatalogOperationKind::ProviderCleanup,
        )),
        _ => None,
    }
}

fn profile_entry_route(request: &Request) -> Option<WorkerProfileId> {
    let path = request.path();
    let mut segments = path.strip_prefix("/v1/worker-profiles/")?.split('/');
    match (segments.next(), segments.next()) {
        (Some(profile_id), None) => profile_id.parse().ok(),
        _ => None,
    }
}

fn managed_pool_route(request: &Request) -> Option<ManagedPoolRoute> {
    let path = request.path();
    let mut segments = path.strip_prefix("/v1/managed-pools/")?.split('/');
    let pool_id = segments.next()?.parse().ok()?;
    match (segments.next(), segments.next()) {
        (None, None) => Some(ManagedPoolRoute::Status(pool_id)),
        (Some("cancel"), None) => Some(ManagedPoolRoute::Cancel(pool_id)),
        _ => None,
    }
}

/// Why a request body was not read
enum BodyError {
    /// The body passed its route's byte limit, as declared or as streamed
    TooLarge,
    /// The body could not be read or is not UTF-8
    Invalid,
}

/// Reads a UTF-8 request body of at most `maximum` bytes
///
/// A body without a `Content-Length` is streamed and dropped as soon as it passes the limit,
/// so a caller, before any authorization, can make the Worker hold no more than one route's
/// bound rather than the whole request.
async fn read_bounded(
    request: &mut Request,
    maximum: usize,
) -> std::result::Result<String, BodyError> {
    if exceeds_body_limit(declared_length(request), maximum) {
        return Err(BodyError::TooLarge);
    }
    // `stream` refuses a request with no body, which reads as empty
    if request.inner().body().is_none() {
        return Ok(String::new());
    }
    let mut stream = request.stream().map_err(|_| BodyError::Invalid)?;
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| BodyError::Invalid)?;
        if exceeds_body_limit(Some(bytes.len().saturating_add(chunk.len())), maximum) {
            return Err(BodyError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| BodyError::Invalid)
}

/// Reads a bounded request body, answering oversized bodies as a route failure
async fn read_body(
    request: &mut Request,
    limit: RequestBodyLimit,
) -> std::result::Result<String, Result<Response>> {
    read_bounded(request, limit.maximum())
        .await
        .map_err(|error| match error {
            BodyError::TooLarge => {
                route_error(413, "request_too_large", "request body is too large")
            }
            BodyError::Invalid => route_error(400, "invalid_request", "request body is not UTF-8"),
        })
}

/// Reads a bounded request body, answering with the protocol error envelope
async fn read_protocol_body(
    request: &mut Request,
) -> std::result::Result<String, Result<Response>> {
    read_bounded(request, MAX_REQUEST_BYTES)
        .await
        .map_err(|error| match error {
            BodyError::TooLarge => protocol_error(413, WorkErrorCode::RequestTooLarge, false),
            BodyError::Invalid => protocol_error(400, WorkErrorCode::InvalidRequest, false),
        })
}

async fn read_handshake_body(
    request: &mut Request,
) -> std::result::Result<String, Result<Response>> {
    read_bounded(request, MAX_HANDSHAKE_BYTES)
        .await
        .map_err(|error| match error {
            BodyError::TooLarge => handshake_error(413, WorkErrorCode::RequestTooLarge, false),
            BodyError::Invalid => handshake_error(400, WorkErrorCode::InvalidRequest, false),
        })
}

fn declared_length(request: &Request) -> Option<usize> {
    request
        .headers()
        .get("content-length")
        .ok()
        .flatten()?
        .parse()
        .ok()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RequestBodyLimit {
    QueueCreation,
    Catalog,
    Profile,
}

impl RequestBodyLimit {
    const fn maximum(self) -> usize {
        match self {
            Self::QueueCreation => MAX_QUEUE_CREATION_REQUEST_BYTES,
            Self::Catalog => MAX_CATALOG_REQUEST_BYTES,
            Self::Profile => MAX_PROFILE_REQUEST_BYTES,
        }
    }
}

const fn exceeds_body_limit(length: Option<usize>, maximum: usize) -> bool {
    matches!(length, Some(length) if length > maximum)
}

/// Returns the queue an action addresses
#[must_use]
pub const fn action_queue_id(action: &WorkAction) -> &WorkQueueId {
    match action {
        WorkAction::Register(request) => &request.queue_id,
        WorkAction::Claim(request) => &request.queue_id,
        WorkAction::Renew(request) => &request.lease.queue_id,
        WorkAction::Complete(request) => &request.lease.queue_id,
        WorkAction::Fail(request) => &request.lease.queue_id,
        WorkAction::Heartbeat(request) => &request.queue_id,
        WorkAction::QueueSummary(request) => &request.queue_id,
        WorkAction::WorkerSummaries(request) => &request.queue_id,
        WorkAction::QueueControls(request) => &request.queue_id,
        WorkAction::QueueClaimControl(request) => &request.queue_id,
        WorkAction::UnitSummaries(request) => &request.queue_id,
        WorkAction::UnitResults(request) => &request.queue_id,
        WorkAction::UnitInspection(request) => &request.queue_id,
        WorkAction::PublishWorkerObservation(request) => &request.queue_id,
        WorkAction::WorkerLogs(request) => &request.queue_id,
        WorkAction::ResolveArtifactAccess(request) => &request.lease.queue_id,
        WorkAction::Cancel(request) => &request.queue_id,
        WorkAction::Requeue(request) => &request.queue_id,
        WorkAction::SetMaxActiveLeases(request) => &request.queue_id,
        WorkAction::SetQueueClaimMode(request) => &request.queue_id,
    }
}

/// Builds a sanitized failure for a route outside the work protocol
pub fn route_error(status: u16, error: &str, message: &str) -> Result<Response> {
    Response::from_json(&RouteError::new(error, message))
        .map(|response| response.with_status(status))
}

/// Builds a structured work-protocol failure envelope
///
/// The message restates the wire code, which is all a transport-level rejection
/// knows. A durable rejection carries a more specific reason and reports it
/// through [`protocol_error_with_message`] instead.
pub fn protocol_error(status: u16, code: WorkErrorCode, retryable: bool) -> Result<Response> {
    protocol_error_for_version(WorkProtocolVersion::V3, status, code, retryable)
}

/// Builds a structured work-protocol failure for one accepted version
pub fn protocol_error_for_version(
    version: WorkProtocolVersion,
    status: u16,
    code: WorkErrorCode,
    retryable: bool,
) -> Result<Response> {
    let message = code.as_str().replace('_', " ");
    protocol_error_with_version(version, status, code, &message, retryable)
}

/// Builds a work-protocol failure that carries an already sanitized message
pub fn protocol_error_with_message(
    status: u16,
    code: WorkErrorCode,
    message: &str,
    retryable: bool,
) -> Result<Response> {
    protocol_error_with_version(WorkProtocolVersion::V3, status, code, message, retryable)
}

fn protocol_error_with_version(
    version: WorkProtocolVersion,
    status: u16,
    code: WorkErrorCode,
    message: &str,
    retryable: bool,
) -> Result<Response> {
    let response = WorkProtocolResponse::for_version(
        version,
        WorkResult::Error(WorkProtocolError {
            code,
            message: message.to_owned(),
            retryable,
        }),
    )
    .map_err(|error| worker::Error::RustError(error.to_string()))?;
    Response::from_json(&response).map(|response| response.with_status(status))
}

/// Builds one structured capability-handshake failure envelope
pub fn handshake_error(status: u16, code: WorkErrorCode, retryable: bool) -> Result<Response> {
    let message = code.as_str().replace('_', " ");
    handshake_error_with_message(status, code, &message, retryable)
}

/// Builds a capability-handshake failure with a sanitized message
pub fn handshake_error_with_message(
    status: u16,
    code: WorkErrorCode,
    message: &str,
    retryable: bool,
) -> Result<Response> {
    handshake_error_with_version(WorkProtocolVersion::V3, status, code, message, retryable)
}

/// Builds a capability-handshake failure for one accepted version
pub fn handshake_error_for_version(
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
        WorkHandshakeResult::Error(WorkProtocolError {
            code,
            message: message.to_owned(),
            retryable,
        }),
    );
    Response::from_json(&response).map(|response| response.with_status(status))
}

#[cfg(test)]
mod tests {
    use cloudlease_queue::{
        MaximumActiveLeases, QueueCatalogEntry, QueueCatalogOperations, QueueClaimMode,
        QueueOverviewStatus, QueueState, QueueSummary, WorkQueueId,
    };

    use super::{
        MAX_QUEUE_CREATION_REQUEST_BYTES, MAX_REQUEST_BYTES, ProtocolDecodeError, ProtocolVersion,
        QueueOverviewRead, RequestBodyLimit, WorkProtocolRequest, assemble_queue_overviews,
        decode_work_request, exceeds_body_limit, may_read_queue_overviews,
    };

    fn queue_id(value: u8) -> WorkQueueId {
        format!("01912345-6789-7abc-8def-0123456789{value:02x}")
            .parse()
            .unwrap()
    }

    fn entry(queue_id: WorkQueueId) -> QueueCatalogEntry {
        QueueCatalogEntry {
            queue_id,
            label: None,
            registered_at_unix_seconds: 1_700_000_000,
            updated_at_unix_seconds: 1_700_000_000,
            operations: QueueCatalogOperations::default(),
        }
    }

    fn status(queue_id: WorkQueueId) -> QueueOverviewStatus {
        QueueOverviewStatus {
            summary: QueueSummary {
                queue_id,
                state: QueueState::Active,
                total_units: 0,
                pending_units: 0,
                leased_units: 0,
                completed_units: 0,
                failed_units: 0,
                cancelled_units: 0,
                reschedule_count: 0,
                attempt_count: 0,
                active_workers: 0,
                stale_workers: 0,
                aggregate_rate: None,
                eta_seconds: None,
            },
            max_active_leases: MaximumActiveLeases::new(4).unwrap(),
            claim_mode: QueueClaimMode::Open,
        }
    }

    #[test]
    fn queue_creation_accepts_the_exact_eight_mib_boundary() {
        let maximum = RequestBodyLimit::QueueCreation.maximum();

        assert_eq!(maximum, MAX_QUEUE_CREATION_REQUEST_BYTES);
        assert!(!exceeds_body_limit(Some(maximum), maximum));
        assert!(exceeds_body_limit(Some(maximum + 1), maximum));
    }

    #[test]
    fn general_requests_keep_the_two_mib_boundary() {
        assert!(!exceeds_body_limit(
            Some(MAX_REQUEST_BYTES),
            MAX_REQUEST_BYTES
        ));
        assert!(exceeds_body_limit(
            Some(MAX_REQUEST_BYTES + 1),
            MAX_REQUEST_BYTES
        ));
    }

    /// A future envelope must still answer `unsupported_version`, not `invalid_request`
    ///
    /// The probe is the only reason that works: it reads the one field every
    /// protocol version shares, from a body whose remaining fields this build
    /// cannot decode at all.
    #[test]
    fn the_version_probe_reads_an_envelope_this_build_cannot_decode() {
        let envelope = r#"{"version":3,"action":"drain","payload":{"lease_token":"opaque"}}"#;

        assert!(serde_json::from_str::<WorkProtocolRequest>(envelope).is_err());
        assert_eq!(
            serde_json::from_str::<ProtocolVersion>(envelope)
                .unwrap()
                .version,
            3
        );
    }

    #[test]
    fn v2_artifact_action_is_rejected_at_the_gateway_decoder() {
        let envelope = r#"{"version":2,"action":"resolve_artifact_access","payload":{"lease":{"queue_id":"01912345-6789-7abc-8def-0123456789ab","unit_id":"unit-a","worker_id":"worker-a","lease_id":"01912345-6789-7abc-8def-0123456789ac"},"spec":{"location":"s3://bucket/object","operation":"read","not_after_unix_seconds":1800000000},"mutation_id":"01912345-6789-7abc-8def-0123456789ad"}}"#;

        assert!(matches!(
            decode_work_request(envelope),
            Err(ProtocolDecodeError::InvalidForVersion(version)) if version == cloudlease_queue::WorkProtocolVersion::LegacyV2
        ));
    }

    #[test]
    fn queue_overviews_require_exact_operator_authority() {
        assert!(may_read_queue_overviews(super::GatewayAuthority::Operator));
        assert!(!may_read_queue_overviews(super::GatewayAuthority::Admin));
        assert!(!may_read_queue_overviews(super::GatewayAuthority::Unproven));
        assert!(!may_read_queue_overviews(
            super::GatewayAuthority::Anonymous
        ));
    }

    #[test]
    fn queue_overviews_keep_catalog_order_when_one_status_read_fails() {
        let first = queue_id(1);
        let second = queue_id(2);
        let error =
            cloudlease_queue::QueueOverviewStatusError::new("queue status is not available")
                .unwrap();
        let overviews = assemble_queue_overviews(
            vec![entry(first.clone()), entry(second.clone())],
            vec![
                Some(QueueOverviewRead::Available(status(first.clone()))),
                Some(QueueOverviewRead::Unavailable(error)),
            ],
        );

        assert_eq!(overviews[0].entry().queue_id, first);
        assert!(overviews[0].status().is_some());
        assert_eq!(overviews[1].entry().queue_id, second);
        assert!(overviews[1].status().is_none());
        assert!(overviews[1].status_error().is_some());
    }
}
