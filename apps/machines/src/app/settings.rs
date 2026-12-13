//! Reading the configuration and secrets, and answering errors

use cloudlease_machines::{
    config::{MachineClass, MachinesConfig, ProviderClass},
    github::{auth::GithubCredentials, config::GithubActionsConfig, webhook::WebhookSecret},
    ids::ClassName,
    provider::{Optional, ProviderName, Providers},
    token::{ClientTokens, TokenHash},
    wire::{ApiError, ErrorCode},
};
use cloudlease_worker::{
    aws::{self, WorkersAws},
    capacity,
    digitalocean::{self, WorkersDigitalOcean},
    error::{CloudleaseError, CloudleaseResult},
    gcp::{self, WorkersGcp},
    http::{HttpError, json_response},
    latitude::{self, WorkersLatitude},
    phoenixnap::{self, WorkersPhoenixNap},
};
use serde::Serialize;
use wasm_bindgen::JsValue;
use worker::{Env, Response, Url, js_sys::Reflect};

use crate::{
    AWS, CLIENT_TOKENS, CONFIG_VAR, DIGITALOCEAN, GATE_CONFIG, GCP, GITHUB_ACTIONS_CONFIG,
    GITHUB_ACTIONS_TOKEN, GITHUB_API_BASE, GITHUB_APP_ID, GITHUB_APP_PRIVATE_KEY,
    GITHUB_WEBHOOK_SECRET, LATITUDE, OPERATOR_TOKEN_SHA256, PHOENIXNAP,
};

/// Every provider the Worker has credentials for
pub type MachineProviders =
    Providers<WorkersDigitalOcean, WorkersPhoenixNap, WorkersLatitude, WorkersAws, WorkersGcp>;

pub use cloudlease_machines::object::internal;

/// Reads a secret, or a plain variable of the same name as local tests bind them
pub fn secret(env: &Env, name: &str) -> Option<String> {
    env.secret(name)
        .map(|value| value.to_string())
        .or_else(|_| env.var(name).map(|value| value.to_string()))
        .ok()
}

/// Reads the operator token's hash, or `None` when `OPERATOR_TOKEN_SHA256` is not set
pub fn operator_token(env: &Env) -> Result<Option<TokenHash>, ApiError> {
    secret(env, OPERATOR_TOKEN_SHA256)
        .map(|hex| {
            TokenHash::parse_hex(hex.trim())
                .map_err(|error| internal(format!("{OPERATOR_TOKEN_SHA256}: {error}")))
        })
        .transpose()
}

/// Reads and checks `MACHINES_CONFIG` and the class vars it names, each bound as a JSON
/// object (a string var reads as unset), against the configured `HOURLY_SPEND_CAP_CENTS`
pub fn config(env: &Env) -> Result<MachinesConfig, ApiError> {
    let json =
        json_var(env, CONFIG_VAR).ok_or_else(|| internal(format!("{CONFIG_VAR} is not set")))?;
    let hourly_cap = capacity::configured_limit(env, GATE_CONFIG).map_err(internal)?;

    MachinesConfig::parse_with_vars(&json, hourly_cap, |name| json_var(env, name)).map_err(internal)
}

/// Reads a JSON var as JSON text, or `None` when it is not set
fn json_var(env: &Env, name: &str) -> Option<String> {
    let value: serde_json::Value = env.object_var(name).ok()?;

    Some(match value {
        serde_json::Value::String(text) => text,
        other => other.to_string(),
    })
}

/// Reads the client token hashes
pub fn client_tokens(env: &Env) -> Result<ClientTokens, ApiError> {
    let json = secret(env, CLIENT_TOKENS)
        .ok_or_else(|| internal(format!("{CLIENT_TOKENS} is not set")))?;

    ClientTokens::parse(&json).map_err(internal)
}

/// Keeps sweeping previously leased droplets unless the operator explicitly retires them
pub fn digitalocean(env: &Env) -> CloudleaseResult<Option<WorkersDigitalOcean>> {
    const SWITCH: &str = "DIGITALOCEAN_DISABLED";
    if let Ok(value) = env.var(SWITCH) {
        match value.to_string().parse::<bool>() {
            Ok(true) => return Ok(None),
            Ok(false) => {}
            Err(_) => worker::console_error!(
                "DIGITALOCEAN_DISABLED must be true or false; keeping the droplet sweep active"
            ),
        }
    } else if Reflect::has(env, &SWITCH.into()).unwrap_or(false) {
        worker::console_error!(
            "DIGITALOCEAN_DISABLED must be a string; keeping the droplet sweep active"
        );
    }
    digitalocean::from_env(env, DIGITALOCEAN).map(Some)
}

/// Builds the phoenixNAP adapter, or `None` when the Worker has no phoenixNAP credentials
pub fn phoenixnap(env: &Env) -> CloudleaseResult<Option<WorkersPhoenixNap>> {
    phoenixnap::from_env(env, PHOENIXNAP)
}

/// Builds the Latitude.sh adapter, or `None` when the Worker has no Latitude.sh key and
/// project
pub fn latitude(env: &Env) -> CloudleaseResult<Option<WorkersLatitude>> {
    latitude::from_env(env, LATITUDE)
}

/// Builds the AWS adapter over every region in `AWS_REGIONS`, or `None` when the Worker has
/// no AWS keys
pub fn aws(env: &Env) -> CloudleaseResult<Option<WorkersAws>> {
    aws::from_env(env, AWS)
}

/// Builds the GCP Compute Engine adapter pinned to `GCP_PROJECT`, or `None` when no GCP
/// credentials or pins are set
pub fn gcp(env: &Env) -> CloudleaseResult<Option<WorkersGcp>> {
    gcp::from_env(env, GCP)
}

/// Builds the GCP adapter and verifies it matches `gcp_launch` when GCP credentials are set
///
/// Fails closed if `MACHINES_CONFIG` cannot be read or if `GCP_PROJECT` /
/// `GCP_SERVICE_ACCOUNT_EMAIL` disagrees with `gcp_launch`, so alarms, deletes, and sweeps
/// never query the wrong project and falsely prove a live VM absent.
pub fn pinned_gcp(env: &Env) -> CloudleaseResult<Option<WorkersGcp>> {
    let Some(adapter) = gcp(env)? else {
        return Ok(None);
    };
    let parsed = config(env).map_err(|error| {
        CloudleaseError::Config(format!(
            "cannot verify GCP project pin because {CONFIG_VAR} is broken: {}",
            error.message
        ))
    })?;
    if let Some(launch) = parsed.gcp_launch() {
        verify_gcp_pin(
            &adapter,
            &launch.project,
            launch.service_account_email.as_ref(),
        )
        .map_err(CloudleaseError::Config)?;
    }

    Ok(Some(adapter))
}

/// Checks that a built GCP adapter matches the pinned project and optional service account
/// from `gcp_launch`
pub fn verify_gcp_pin(
    adapter: &WorkersGcp,
    project: &cloudlease_provider::gcp::GcpProjectId,
    service_account_email: Option<&cloudlease_provider::gcp::GcpServiceAccountEmail>,
) -> Result<(), String> {
    if adapter.project() != project {
        return Err(format!(
            "GCP_PROJECT ({}) does not match gcp_launch.project ({})",
            adapter.project().as_str(),
            project.as_str()
        ));
    }
    if let Some(expected) = service_account_email
        && adapter.service_account_email() != expected
    {
        return Err(format!(
            "GCP service account ({}) does not match gcp_launch.service_account_email ({})",
            adapter.service_account_email().as_str(),
            expected.as_str()
        ));
    }
    Ok(())
}

/// Builds the provider of every class, each from its own settings
///
/// Broken settings, such as a missing DigitalOcean token or one AWS secret set without the
/// other, leave that provider unusable rather than failing, so they never stop the other
/// providers' deletes, lease alarms or sweep; the sweep reports it as unlisted, and health
/// reports it too
pub fn provider(env: &Env) -> MachineProviders {
    Providers::new(
        match digitalocean(env) {
            Ok(None) => Optional::Disabled,
            settings => optional("DigitalOcean", settings),
        },
        optional("phoenixNAP", phoenixnap(env)),
        optional("Latitude.sh", latitude(env)),
        optional("AWS", aws(env)),
        optional("GCP", pinned_gcp(env)),
    )
}

fn optional<P>(name: &str, settings: CloudleaseResult<Option<P>>) -> Optional<P> {
    if let Err(error) = &settings {
        worker::console_error!("cloudlease machines: {name} settings are broken: {error}");
    }

    Optional::from_settings(settings)
}

/// Answers with a JSON body
pub fn answer<T: Serialize>(status: u16, body: &T) -> Result<Response, ApiError> {
    json_response(status, body).map_err(internal)
}

/// Answers with the contract's error body
pub fn error_response(error: &ApiError) -> worker::Result<Response> {
    if error.code == ErrorCode::Internal {
        worker::console_error!("cloudlease machines: {}", error.message);
    }

    HttpError::new(
        error.code.status(),
        error.code.as_str(),
        error.message.clone(),
        error.code.retryable(),
    )
    .into_response()
}

/// Refuses a class whose provider this Worker has no credentials for, before anything is
/// stored or created
pub fn require_provider(env: &Env, name: &ClassName, class: &MachineClass) -> Result<(), ApiError> {
    let configured = match &class.provider {
        ProviderClass::DigitalOcean(_) => digitalocean(env).map(|built| built.is_some()),
        ProviderClass::PhoenixNap(_) => phoenixnap(env).map(|built| built.is_some()),
        ProviderClass::Latitude(_) => latitude(env).map(|built| built.is_some()),
        // a region the Worker does not list would escape the sweep
        ProviderClass::Aws(instance) => {
            aws(env).map(|built| built.is_some_and(|aws| aws.has_region(&instance.region)))
        }
        // the Worker's pinned project and service account must match gcp_launch
        ProviderClass::Gcp(instance) => gcp(env).and_then(|built| match built {
            Some(adapter) => {
                verify_gcp_pin(
                    &adapter,
                    &instance.project,
                    instance.service_account_email.as_ref(),
                )
                .map_err(CloudleaseError::Config)?;
                Ok(true)
            }
            None => Ok(false),
        }),
    };
    match configured {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        // a retry cannot mend the settings, so this is no internal error
        Err(error) => {
            return Err(ApiError::new(
                ErrorCode::UnknownClass,
                format!(
                    "class {name} uses {}, whose settings on this Worker are broken: {error}",
                    class.provider.name()
                ),
            ));
        }
    }

    let settings = match &class.provider {
        ProviderClass::DigitalOcean(_) => {
            return Err(ApiError::new(
                ErrorCode::UnknownClass,
                format!("class {name} uses DigitalOcean, which is disabled on this Worker"),
            ));
        }
        ProviderClass::PhoenixNap(_) => "PNAP_CLIENT_ID and PNAP_CLIENT_SECRET".to_owned(),
        ProviderClass::Latitude(_) => "LATITUDE_API_KEY and LATITUDE_PROJECT".to_owned(),
        ProviderClass::Aws(instance) => format!(
            "AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, with {} in AWS_REGIONS",
            instance.region
        ),
        ProviderClass::Gcp(instance) => format!(
            "GCP_SERVICE_ACCOUNT_KEY and GCP_PROJECT ({})",
            instance.project.as_str()
        ),
    };
    Err(ApiError::new(
        ErrorCode::UnknownClass,
        format!(
            "class {name} uses {}, which this Worker has no credentials for ({settings})",
            class.provider.name()
        ),
    ))
}

/// Fully configured GitHub integration
pub(super) struct GithubActionsSettings {
    pub config: GithubActionsConfig,
    pub credentials: GithubCredentials,
    pub api_base: String,
}

pub(super) fn github_secret(env: &Env) -> Result<WebhookSecret, &'static str> {
    WebhookSecret::parse(&secret(env, GITHUB_WEBHOOK_SECRET).unwrap_or_default())
        .map_err(|_| "invalid GitHub webhook secret")
}

pub(super) fn github_configured(env: &Env) -> bool {
    [
        GITHUB_ACTIONS_CONFIG,
        GITHUB_API_BASE,
        GITHUB_WEBHOOK_SECRET,
        GITHUB_APP_ID,
        GITHUB_APP_PRIVATE_KEY,
        GITHUB_ACTIONS_TOKEN,
    ]
    .iter()
    .any(|name| binding_present(env, name))
}

fn binding_present(env: &Env, name: &str) -> bool {
    Reflect::has(env, &JsValue::from_str(name)).unwrap_or(true)
}

pub(super) fn github_policy(
    env: &Env,
    machines: &MachinesConfig,
) -> Result<GithubActionsConfig, &'static str> {
    let raw = json_var(env, GITHUB_ACTIONS_CONFIG)
        .or_else(|| secret(env, GITHUB_ACTIONS_CONFIG))
        .ok_or("missing GitHub Actions config")?;
    GithubActionsConfig::parse(&raw, machines).map_err(|_| "invalid GitHub Actions config")
}

pub(super) fn github_actions(
    env: &Env,
    machines: &MachinesConfig,
) -> Option<Result<GithubActionsSettings, String>> {
    github_configured(env).then(|| {
        let config = github_policy(env, machines)?;
        if client_tokens(env)
            .map_err(|_| "invalid client tokens")?
            .contains(&config.app)
        {
            return Err("GitHub Actions app cannot have a client token".into());
        }
        github_secret(env)?;
        let credential = |name| {
            binding_present(env, name)
                .then(|| secret(env, name).ok_or("invalid GitHub credentials"))
                .transpose()
        };
        let credentials = GithubCredentials::parse(
            credential(GITHUB_APP_ID)?.as_deref(),
            credential(GITHUB_APP_PRIVATE_KEY)?.as_deref(),
            credential(GITHUB_ACTIONS_TOKEN)?.as_deref(),
        )
        .map_err(|_| "invalid GitHub credentials")?;
        let api_base = if binding_present(env, GITHUB_API_BASE) {
            secret(env, GITHUB_API_BASE).ok_or("invalid GitHub API URL")?
        } else {
            "https://api.github.com".into()
        };
        let url = Url::parse(&api_base).map_err(|_| "invalid GitHub API URL")?;
        if !api_base.starts_with("https://")
            || api_base.ends_with('/')
            || api_base.trim() != api_base
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("invalid GitHub API URL".into());
        }
        for provider in config.required_providers(machines) {
            let configured = match provider {
                ProviderName::DigitalOcean => digitalocean(env).map(|adapter| adapter.is_some()),
                ProviderName::PhoenixNap => phoenixnap(env).map(|adapter| adapter.is_some()),
                ProviderName::Latitude => latitude(env).map(|adapter| adapter.is_some()),
                ProviderName::Gcp => pinned_gcp(env).map(|adapter| adapter.is_some()),
                ProviderName::Aws => aws(env).map(|adapter| {
                    adapter.is_some_and(|aws| {
                        config
                            .labels
                            .values()
                            .flat_map(|route| route.candidate_classes())
                            .all(|name| match &machines.classes()[name].provider {
                                ProviderClass::Aws(instance) => aws.has_region(&instance.region),
                                _ => true,
                            })
                    })
                }),
            };
            if !matches!(configured, Ok(true)) {
                return Err(format!(
                    "missing or invalid GitHub runner provider {provider}"
                ));
            }
        }
        Ok(GithubActionsSettings {
            config,
            credentials,
            api_base,
        })
    })
}
