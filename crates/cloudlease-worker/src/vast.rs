//! Builds the Vast.ai adapter from Worker bindings

use cloudlease_core::{ids::TagPrefix, tags::TagScheme};
use cloudlease_provider::vast::{ClientOptions, Vast, VastApiKey, VastClient};
use worker::Env;

use crate::{
    error::{CloudleaseError, CloudleaseResult},
    runtime::{WorkersFetchTransport, WorkersRuntime},
};

/// The Vast.ai adapter inside a Worker
pub type WorkersVast = Vast<WorkersFetchTransport, WorkersRuntime>;

/// The binding names the adapter reads
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VastBindings<'a> {
    /// The secret holding the API key, such as `VAST_API_KEY`
    pub api_key: &'a str,
    /// A variable that overrides the API base URL, such as `VAST_API_URL` pointing at a fake
    /// API in tests
    pub api_url: Option<&'a str>,
    /// The variable holding the app's tag prefix
    pub tag_prefix: &'a str,
}

/// Builds the adapter from Worker bindings, or `None` when the API key is not set
///
/// Vast.ai is optional for an app.
pub fn from_env(env: &Env, bindings: VastBindings<'_>) -> CloudleaseResult<Option<WorkersVast>> {
    let Some(key) = env
        .secret(bindings.api_key)
        .or_else(|_| env.var(bindings.api_key))
        .ok()
        .map(|value| value.to_string())
    else {
        return Ok(None);
    };
    let prefix = env
        .var(bindings.tag_prefix)
        .map_err(|_| CloudleaseError::Config(format!("{} is not set", bindings.tag_prefix)))?
        .to_string();

    let mut options = ClientOptions::new(VastApiKey::parse(key)?)?;
    if let Some(api_url) = bindings.api_url.and_then(|name| env.var(name).ok()) {
        let url = worker::Url::parse(&api_url.to_string())
            .map_err(|error| CloudleaseError::Config(format!("invalid Vast.ai URL: {error}")))?;
        options = options.with_base_url(url)?;
    }

    let client = VastClient::new(options, WorkersFetchTransport, WorkersRuntime);

    Ok(Some(Vast::new(
        client,
        TagScheme::new(TagPrefix::parse(prefix)?),
    )))
}
