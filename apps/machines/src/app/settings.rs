//! Reading the configuration and secrets, and answering errors

use cloudlease_machines::{
    config::{MachineClass, MachinesConfig, ProviderClass},
    ids::ClassName,
    provider::{Optional, Providers},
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
use worker::{Env, Response, js_sys::Reflect};

use crate::{
    AWS, CLIENT_TOKENS, CONFIG_VAR, DIGITALOCEAN, GATE_CONFIG, GCP, LATITUDE,
    OPERATOR_TOKEN_SHA256, PHOENIXNAP,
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
