//! Builds the Compute Engine adapter from Worker bindings, pinned to one project and account

use cloudlease_core::{ids::TagPrefix, tags::TagScheme};
use cloudlease_provider::gcp::{
    Gcp, GcpClient, GcpClientOptions, GcpProjectId, GcpServiceAccountEmail, GcpServiceAccountKey,
};
use worker::Env;

use crate::{
    error::{CloudleaseError, CloudleaseResult},
    runtime::{WorkersFetchTransport, WorkersRuntime},
};

/// The Compute Engine adapter inside a Worker
///
/// [`Gcp::project`] and [`Gcp::service_account_email`] name what it is pinned to, so an app
/// can check its own launch settings against them.
pub type WorkersGcp = Gcp<WorkersFetchTransport, WorkersRuntime>;

/// The binding names the adapter reads
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GcpBindings<'a> {
    /// The secret holding the service account JSON key
    pub service_account_key: &'a str,
    /// The variable holding the one project every instance is created, found and swept in
    pub project: &'a str,
    /// A variable holding the service account the key must be for, an extra pin beside the
    /// project
    pub service_account_email: Option<&'a str>,
    /// A variable that overrides the Compute Engine base URL, such as a fake API in tests
    pub endpoint: Option<&'a str>,
    /// A variable that overrides the OAuth2 token endpoint, such as a fake one in tests
    pub token_endpoint: Option<&'a str>,
    /// The variable holding the app's tag prefix
    pub tag_prefix: &'a str,
}

/// Builds the adapter from Worker bindings, or `None` when none of the key, project or
/// account pin is set
///
/// GCP is optional for an app. Any partial setup is a configuration error rather than an
/// absent provider, and so is a key from another project or, when the account is pinned,
/// another account: the Worker must never act with a key it was not pinned to.
pub fn from_env(env: &Env, bindings: GcpBindings<'_>) -> CloudleaseResult<Option<WorkersGcp>> {
    let setting = |name: &str| {
        env.secret(name)
            .or_else(|_| env.var(name))
            .ok()
            .map(|value| value.to_string())
            .filter(|value| !value.trim().is_empty())
    };
    let settings = GcpSettings {
        service_account_key: setting(bindings.service_account_key),
        project: setting(bindings.project),
        service_account_email: bindings.service_account_email.and_then(setting),
        endpoint: bindings.endpoint.and_then(setting),
        token_endpoint: bindings.token_endpoint.and_then(setting),
        tag_prefix: env
            .var(bindings.tag_prefix)
            .ok()
            .map(|value| value.to_string()),
    };

    from_settings(settings, bindings)
}

/// The values read from a Worker's bindings, each `None` when unset or blank
struct GcpSettings {
    service_account_key: Option<String>,
    project: Option<String>,
    service_account_email: Option<String>,
    endpoint: Option<String>,
    token_endpoint: Option<String>,
    tag_prefix: Option<String>,
}

fn from_settings(
    settings: GcpSettings,
    bindings: GcpBindings<'_>,
) -> CloudleaseResult<Option<WorkersGcp>> {
    let config = |error: cloudlease_provider::error::ProviderError| {
        CloudleaseError::Config(error.message().to_owned())
    };
    let (key, project) = match (settings.service_account_key, settings.project) {
        (None, None) if settings.service_account_email.is_none() => return Ok(None),
        (Some(key), Some(project)) => (key, project),
        _ => {
            return Err(CloudleaseError::Config(format!(
                "set both {} and {}, or neither and no account pin",
                bindings.service_account_key, bindings.project
            )));
        }
    };
    let prefix = settings
        .tag_prefix
        .ok_or_else(|| CloudleaseError::Config(format!("{} is not set", bindings.tag_prefix)))?;

    let key = GcpServiceAccountKey::from_json(&key).map_err(config)?;
    let project = GcpProjectId::parse(project).map_err(config)?;
    let account = settings
        .service_account_email
        .map(GcpServiceAccountEmail::parse)
        .transpose()
        .map_err(config)?;
    let mut options = GcpClientOptions::new(key, project, account.as_ref()).map_err(config)?;
    if let Some(endpoint) = settings.endpoint {
        let url = worker::Url::parse(&endpoint).map_err(|error| {
            CloudleaseError::Config(format!("invalid GCP Compute Engine URL: {error}"))
        })?;
        options = options.with_base_url(url).map_err(config)?;
    }
    if let Some(endpoint) = settings.token_endpoint {
        options = options.with_token_endpoint(&endpoint).map_err(config)?;
    }

    let client = GcpClient::new(options, WorkersFetchTransport, WorkersRuntime);

    Ok(Some(Gcp::new(
        client,
        TagScheme::new(TagPrefix::parse(prefix)?),
    )))
}

#[cfg(test)]
mod tests {
    use super::{GcpBindings, GcpSettings, from_settings};
    use crate::error::CloudleaseError;

    const BINDINGS: GcpBindings<'static> = GcpBindings {
        service_account_key: "GCP_SERVICE_ACCOUNT_KEY",
        project: "GCP_PROJECT",
        service_account_email: Some("GCP_SERVICE_ACCOUNT_EMAIL"),
        endpoint: None,
        token_endpoint: None,
        tag_prefix: "TAG_PREFIX",
    };

    fn settings(key: Option<&str>, project: Option<&str>, account: Option<&str>) -> GcpSettings {
        GcpSettings {
            service_account_key: key.map(str::to_owned),
            project: project.map(str::to_owned),
            service_account_email: account.map(str::to_owned),
            endpoint: None,
            token_endpoint: None,
            tag_prefix: Some("cl".to_owned()),
        }
    }

    fn config_error(settings: GcpSettings) -> String {
        match from_settings(settings, BINDINGS) {
            Err(CloudleaseError::Config(message)) => message,
            Err(other) => panic!("expected a configuration error, got {other}"),
            Ok(_) => panic!("expected a configuration error, got an adapter"),
        }
    }

    #[test]
    fn nothing_set_means_no_gcp() {
        assert!(
            from_settings(settings(None, None, None), BINDINGS)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn partial_setup_is_a_configuration_error() {
        let key = r#"{"type":"service_account"}"#;
        for partial in [
            settings(Some(key), None, None),
            settings(None, Some("cl-test-project"), None),
            settings(
                None,
                None,
                Some("cloudlease@cl-test-project.iam.gserviceaccount.com"),
            ),
            settings(
                Some(key),
                None,
                Some("cloudlease@cl-test-project.iam.gserviceaccount.com"),
            ),
        ] {
            assert!(config_error(partial).contains("GCP_PROJECT"));
        }
    }

    #[test]
    fn a_malformed_key_is_refused_without_quoting_it() {
        let message = config_error(settings(
            Some(r#"{"type":"service_account","private_key":"secret-material"}"#),
            Some("cl-test-project"),
            None,
        ));
        assert!(message.contains("service account key"), "{message}");
        assert!(!message.contains("secret-material"), "{message}");

        let message = config_error(settings(
            Some(r#"{"type":"authorized_user"}"#),
            Some("cl-test-project"),
            None,
        ));
        assert!(message.contains("service account key"), "{message}");
    }
}
