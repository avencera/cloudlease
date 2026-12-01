//! Reading the configuration and secrets, and answering errors

use std::fmt::Display;

use cloudlease_machines::{
    config::MachinesConfig,
    provider::{Optional, Providers},
    token::{ClientTokens, TokenHash},
    wire::{ApiError, ErrorCode},
};
use cloudlease_worker::{
    aws::{self, WorkersAws},
    capacity,
    digitalocean::{self, WorkersDigitalOcean},
    error::CloudleaseResult,
    http::{HttpError, json_response},
    latitude::{self, WorkersLatitude},
    phoenixnap::{self, WorkersPhoenixNap},
};
use serde::Serialize;
use worker::{Env, Response};

use crate::{
    AWS, CLIENT_TOKENS, CONFIG_VAR, DIGITALOCEAN, GATE_CONFIG, LATITUDE, OPERATOR_TOKEN_SHA256,
    PHOENIXNAP,
};

/// Every provider the Worker has credentials for
pub type MachineProviders =
    Providers<WorkersDigitalOcean, WorkersPhoenixNap, WorkersLatitude, WorkersAws>;

/// Turns any failure into a retryable `500 internal`
pub fn internal(error: impl Display) -> ApiError {
    ApiError::new(ErrorCode::Internal, error.to_string())
}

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

/// Reads and checks `MACHINES_CONFIG` and the class vars it names, each a JSON object or a
/// string holding one, against the configured `HOURLY_SPEND_CAP_CENTS`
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

/// Builds the DigitalOcean adapter
pub fn digitalocean(env: &Env) -> CloudleaseResult<WorkersDigitalOcean> {
    digitalocean::from_env(env, DIGITALOCEAN)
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

/// Builds the provider of every class, each from its own settings
///
/// Broken settings, such as a missing DigitalOcean token or one AWS secret set without the
/// other, leave that provider unusable rather than failing, so they never stop the other
/// providers' deletes, lease alarms or sweep; the sweep reports it as unlisted, and health
/// reports it too. DigitalOcean was always configured, so its missing token counts as broken
/// rather than unset: it may still have droplets.
pub fn provider(env: &Env) -> MachineProviders {
    Providers::new(
        optional("DigitalOcean", digitalocean(env).map(Some)),
        optional("phoenixNAP", phoenixnap(env)),
        optional("Latitude.sh", latitude(env)),
        optional("AWS", aws(env)),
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
