//! The public routes: authenticate, parse the body into a typed action, and send it to the
//! run object that owns it
//!
//! | Route | Credential |
//! | --- | --- |
//! | `POST /v1/webhooks/github` | GitHub HMAC signature |
//! | `POST /v1/runs` | client |
//! | `GET /v1/runs/{run_id}` | client |
//! | `POST /v1/runs/{run_id}/release` | client |
//! | `POST /v1/runs/{run_id}/machines` | client |
//! | `GET /v1/leases/{lease_id}` | client or that lease's token |
//! | `POST /v1/leases/{lease_id}/release` | client or that lease's token |
//! | `POST /v1/leases/{lease_id}/renew` | that lease's token |
//! | `POST /v1/leases/{lease_id}/cpu` | that lease's token |
//! | `GET /v1/spend?since=<RFC 3339>` | operator |
//! | `GET /v1/github/metrics?since=<RFC 3339>&repo=<owner/name>&provider=<provider>` | operator |
//! | `GET /v1/classes` | operator or client, scoped |
//! | `GET /v1/runs?state=active\|all&since=<RFC 3339>` | operator or client, scoped |
//! | `GET /v1/health` | none; says only whether each setting works, and the build version |
//!
//! A bearer that is no client token is passed to the run object as a hash, which compares it
//! with the lease's stored hash; only the run object knows lease tokens. The operator token
//! only reads: the spend report, where a client token answers `403` and any other bearer
//! `401`, and the classes and runs reports, which a client token also reads within its own
//! app.

use cloudlease_machines::{
    config::MachinesConfig,
    ids::{MachineId, RunId},
    inspect::AccessScope,
    provider::ProviderName,
    token::TokenHash,
    wire::{
        ApiError, Caller, CreateRunRequest, ErrorCode, HealthChecks, HealthReport, RenewRequest,
        RunAction, RunCall,
    },
};
use cloudlease_worker::http::{json_response, read_json};
use serde::de::DeserializeOwned;
use worker::{Env, Headers, Method, Request, RequestInit, Response};

use crate::{
    BUILD_VERSION, NTFY_URL, RUNS,
    app::{
        github, inspect,
        settings::{
            self, aws, client_tokens, config, digitalocean, error_response, gcp, internal,
            latitude, operator_token, phoenixnap, secret, verify_gcp_pin,
        },
        spend,
    },
};

/// The path a run object serves calls on
pub const CALL_PATH: &str = "/machines/call";

/// Serves one public request
pub async fn serve(mut request: Request, env: &Env) -> worker::Result<Response> {
    match route(&mut request, env).await {
        Ok(response) => Ok(response),
        Err(error) => error_response(&error),
    }
}

async fn route(request: &mut Request, env: &Env) -> Result<Response, ApiError> {
    let method = request.method();
    let path = request.path();
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();

    if let (Method::Get, ["v1", "health"]) = (&method, segments.as_slice()) {
        return health(env);
    }

    if let (Method::Get, ["v1", "spend"]) = (&method, segments.as_slice()) {
        authorize_operator(request, env, "the spend report")?;
        return spend::serve(request, env).await;
    }

    if let (Method::Get, ["v1", "github", "metrics"]) = (&method, segments.as_slice()) {
        authorize_operator(request, env, "the GitHub metrics report")?;
        return github::metrics(request, env).await;
    }

    if let (Method::Get, ["v1", "classes"]) = (&method, segments.as_slice()) {
        let scope = authorize_reader(request, env)?;
        return inspect::classes(env, scope);
    }

    if let (Method::Get, ["v1", "runs"]) = (&method, segments.as_slice()) {
        let scope = authorize_reader(request, env)?;
        return inspect::runs(request, env, scope).await;
    }

    if let (Method::Post, ["v1", "webhooks", "github"]) = (&method, segments.as_slice()) {
        return github::webhook(request, env).await;
    }

    let caller = authenticate(request, env)?;
    let call = match (method, segments.as_slice()) {
        (Method::Post, ["v1", "runs"]) => {
            let Caller::Client(app) = &caller else {
                return Err(unauthorized());
            };
            let body: CreateRunRequest = body(request).await?;
            RunCall {
                run: RunId::derive(app, body.request_id),
                caller,
                action: RunAction::Create(body),
            }
        }
        (Method::Get, ["v1", "runs", run]) => run_call(caller, run, RunAction::Read)?,
        (Method::Post, ["v1", "runs", run, "release"]) => {
            let action = RunAction::Release(body(request).await?);
            run_call(caller, run, action)?
        }
        (Method::Post, ["v1", "runs", run, "machines"]) => {
            let action = RunAction::CreateMachine(body(request).await?);
            run_call(caller, run, action)?
        }
        (Method::Get, ["v1", "leases", lease]) => {
            let machine = machine_id(lease)?;
            lease_call(
                caller,
                machine.run,
                RunAction::ReadLease(machine.generation),
            )
        }
        (Method::Post, ["v1", "leases", lease, "release"]) => {
            let machine = machine_id(lease)?;
            let action = RunAction::ReleaseLease(machine.generation, body(request).await?);
            lease_call(caller, machine.run, action)
        }
        (Method::Post, ["v1", "leases", lease, "cpu"]) => {
            let machine = machine_id(lease)?;
            let action = RunAction::RecordCpu(machine.generation, body(request).await?);
            lease_call(caller, machine.run, action)
        }
        (Method::Post, ["v1", "leases", lease, "renew"]) => {
            let machine = machine_id(lease)?;
            let _: RenewRequest = body(request).await?;
            lease_call(
                caller,
                machine.run,
                RunAction::RenewLease(machine.generation),
            )
        }
        _ => return Err(ApiError::new(ErrorCode::NotFound, "no such route")),
    };

    forward(env, &call).await
}

fn bearer(request: &Request) -> Result<String, ApiError> {
    let header = request
        .headers()
        .get("authorization")
        .map_err(internal)?
        .ok_or_else(unauthorized)?;

    header
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .ok_or_else(unauthorized)
}

fn authenticate(request: &Request, env: &Env) -> Result<Caller, ApiError> {
    let token = bearer(request)?;

    let tokens = client_tokens(env)?;
    Ok(match tokens.app_for(&token) {
        Some(app) => Caller::Client(app.clone()),
        None => Caller::Lease(TokenHash::of(&token)),
    })
}

fn authorize_operator(request: &Request, env: &Env, report: &str) -> Result<(), ApiError> {
    let token = bearer(request)?;
    let presented = TokenHash::of(&token);
    // without the setting no bearer is the operator's
    if operator_token(env)?.is_some_and(|operator| operator.matches(&presented)) {
        return Ok(());
    }
    if client_tokens(env)?.app_for(&token).is_some() {
        return Err(ApiError::new(
            ErrorCode::Forbidden,
            format!("{report} needs the operator token"),
        ));
    }

    Err(unauthorized())
}

/// Establishes whose view a read-only report answers: the operator token sees everything, a
/// client token its own app
fn authorize_reader(request: &Request, env: &Env) -> Result<AccessScope, ApiError> {
    let token = bearer(request)?;
    let operator = operator_token(env);
    // without the setting no bearer is the operator's
    if let Ok(Some(operator)) = &operator
        && operator.matches(&TokenHash::of(&token))
    {
        return Ok(AccessScope::Operator);
    }
    if let Some(app) = client_tokens(env)?.app_for(&token) {
        return Ok(AccessScope::Client { app: app.clone() });
    }
    // a broken operator setting fails the operator's call, not a client's
    operator?;

    Err(unauthorized())
}

fn unauthorized() -> ApiError {
    ApiError::new(ErrorCode::Unauthorized, "a valid bearer token is required")
}

fn run_call(caller: Caller, run: &str, action: RunAction) -> Result<RunCall, ApiError> {
    if !matches!(caller, Caller::Client(_)) {
        return Err(unauthorized());
    }
    // an ID that cannot name a run names no run of this app
    let run =
        RunId::parse(run).map_err(|_| ApiError::new(ErrorCode::RunNotFound, "no such run"))?;

    Ok(RunCall {
        caller,
        run,
        action,
    })
}

fn lease_call(caller: Caller, run: RunId, action: RunAction) -> RunCall {
    RunCall {
        caller,
        run,
        action,
    }
}

fn machine_id(lease: &str) -> Result<MachineId, ApiError> {
    lease
        .parse()
        .map_err(|_| ApiError::new(ErrorCode::LeaseNotFound, "no such lease"))
}

async fn body<T: DeserializeOwned>(request: &mut Request) -> Result<T, ApiError> {
    read_json(request)
        .await
        .map_err(|error| ApiError::new(ErrorCode::InvalidRequest, error.message))
}

pub(super) async fn forward(env: &Env, call: &RunCall) -> Result<Response, ApiError> {
    let stub = env
        .durable_object(RUNS)
        .and_then(|namespace| namespace.get_by_name(call.run.as_str()))
        .map_err(internal)?;
    let headers = Headers::new();
    headers
        .set("content-type", "application/json")
        .map_err(internal)?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_headers(headers)
        .with_body(Some(serde_json::to_string(call).map_err(internal)?.into()));
    let inner =
        Request::new_with_init(&format!("https://run{CALL_PATH}"), &init).map_err(internal)?;

    stub.fetch_with_request(inner).await.map_err(internal)
}

fn health(env: &Env) -> Result<Response, ApiError> {
    // the route needs no credential, so it says only whether each setting works and logs why
    // one does not
    let check = |name: &str, result: Result<(), String>| {
        if let Err(error) = &result {
            worker::console_error!("health: {name}: {error}");
        }
        result.is_ok()
    };
    let parsed = config(env);
    let needs = |provider: ProviderName| {
        parsed
            .as_ref()
            .is_ok_and(|config| config.providers().contains(&provider))
    };
    // null when no setting is present and no class needs the provider
    let optional =
        |name: &str, built: Result<bool, String>, needed: bool, missing: &str| match built {
            Ok(true) => Some(true),
            Ok(false) if !needed => None,
            Ok(false) => Some(check(name, Err(missing.to_owned()))),
            Err(error) => Some(check(name, Err(error))),
        };
    let digitalocean = optional(
        "digitalocean",
        digitalocean(env)
            .map(|built| built.is_some())
            .map_err(|e| e.to_string()),
        needs(ProviderName::DigitalOcean),
        "a class uses DigitalOcean, but it is disabled",
    );
    let phoenixnap = optional(
        "phoenixnap",
        phoenixnap(env)
            .map(|built| built.is_some())
            .map_err(|e| e.to_string()),
        needs(ProviderName::PhoenixNap),
        "a class uses phoenixNAP, but PNAP_CLIENT_ID and PNAP_CLIENT_SECRET are not set",
    );
    let latitude = optional(
        "latitude",
        latitude(env)
            .map(|built| built.is_some())
            .map_err(|e| e.to_string()),
        needs(ProviderName::Latitude),
        "a class uses Latitude.sh, but LATITUDE_API_KEY and LATITUDE_PROJECT are not set",
    );
    // the keys must work and every AWS class's region must be one the sweep lists
    let aws = optional(
        "aws",
        aws(env).map_err(|e| e.to_string()).and_then(|built| {
            let Some(aws) = built else {
                return Ok(false);
            };
            let regions = parsed
                .as_ref()
                .map(MachinesConfig::aws_regions)
                .unwrap_or_default();
            match regions.into_iter().find(|region| !aws.has_region(region)) {
                Some(region) => Err(format!("a class uses {region}, which AWS_REGIONS omits")),
                None => Ok(true),
            }
        }),
        needs(ProviderName::Aws),
        "a class uses AWS, but AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY are not set",
    );
    // the key must work and match gcp_launch's pinned project and optional service account
    let gcp = optional(
        "gcp",
        gcp(env).map_err(|e| e.to_string()).and_then(|built| {
            let Some(adapter) = built else {
                return Ok(false);
            };
            if let Some(launch) = parsed.as_ref().ok().and_then(MachinesConfig::gcp_launch) {
                verify_gcp_pin(
                    &adapter,
                    &launch.project,
                    launch.service_account_email.as_ref(),
                )?;
            }
            Ok(true)
        }),
        needs(ProviderName::Gcp),
        "a class uses GCP, but GCP_SERVICE_ACCOUNT_KEY and GCP_PROJECT are not set",
    );
    let github_actions = match &parsed {
        Ok(machines) => settings::github_actions(env, machines)
            .map(|result| check("github_actions", result.map(drop))),
        Err(_) => settings::github_configured(env).then_some(false),
    };
    let config = check("config", parsed.map(drop).map_err(|e| e.message));
    let tokens = check(
        "client_tokens",
        client_tokens(env).map(drop).map_err(|e| e.message),
    );
    let ntfy = secret(env, NTFY_URL).is_some();
    // null when unset, as the spend report is optional; false when set but not a hash
    let operator = match operator_token(env) {
        Ok(token) => token.map(|_| true),
        Err(error) => Some(check("operator", Err(error.message))),
    };
    let report = HealthReport::new(
        HealthChecks {
            github_actions,
            config,
            client_tokens: tokens,
            digitalocean,
            phoenixnap,
            latitude,
            aws,
            gcp,
            ntfy,
            operator,
        },
        BUILD_VERSION.to_owned(),
    );

    json_response(if report.ok { 200 } else { 503 }, &report).map_err(internal)
}
