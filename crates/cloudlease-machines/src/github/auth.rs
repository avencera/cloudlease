//! GitHub App credentials, repository token exchange and JIT registration

use super::{
    config::GithubActionsConfig,
    jobs::Assignment,
    policy::MatchedJob,
    types::{GithubAppId, RepoSlug, RunnerLabel, WorkflowJobId, runner_name},
};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use cloudlease_core::time::UnixMillis;
use rsa::{
    PrivateKey,
    pkcs1::DecodeRsaPrivateKey,
    pkcs1v15::SigningKey,
    pkcs8::DecodePrivateKey,
    sha2::Sha256,
    signature::{SignatureEncoding, Signer},
    traits::PublicKeyParts,
};
use serde::{Deserialize, Serialize};
use std::{fmt, num::NonZeroU64, time::Duration};
use thiserror::Error;

/// Authentication failures contain no secret input
#[derive(Debug, Error, PartialEq, Eq)]
pub enum GithubAuthError {
    /// Missing or mixed settings
    #[error("configure either an app ID and private key or one API token")]
    Credentials,
    /// Unsupported PEM or key size
    #[error("expected a PKCS#1 or PKCS#8 RSA key of at least 2048 bits")]
    Key,
    /// Signing failed
    #[error("could not sign GitHub App JWT")]
    Signing,
    /// Malformed JIT data
    #[error("invalid encoded JIT configuration")]
    Jit,
}
macro_rules! redacted {
    ($name:ident) => {
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "([redacted])"))
            }
        }
    };
}

/// Unencrypted GitHub App signing key
#[derive(Clone)]
pub struct GithubAppPrivateKey(Box<SigningKey<Sha256>>);
redacted!(GithubAppPrivateKey);
impl GithubAppPrivateKey {
    /// Accepts both GitHub's original PEM and PKCS#8
    pub fn parse(pem: &str) -> Result<Self, GithubAuthError> {
        let key = PrivateKey::from_pkcs1_pem(pem)
            .or_else(|_| PrivateKey::from_pkcs8_pem(pem))
            .map_err(|_| GithubAuthError::Key)?;
        if key.n().bit_width() < 2048 {
            return Err(GithubAuthError::Key);
        }
        Ok(Self(Box::new(SigningKey::new(key))))
    }
}
/// Bearer token for the GitHub REST API
#[derive(Clone)]
pub struct GithubApiToken(String);
redacted!(GithubApiToken);
impl GithubApiToken {
    /// Accepts a nonempty HTTP token
    pub fn parse(s: &str) -> Result<Self, GithubAuthError> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(GithubAuthError::Credentials);
        }
        Ok(Self(s.to_owned()))
    }
    /// Raw token for the Authorization header
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// Exactly one authentication method
#[derive(Clone, Debug)]
pub enum GithubCredentials {
    /// Mint short-lived installation tokens
    App {
        /// App issuer
        app_id: GithubAppId,
        /// Signing key
        private_key: GithubAppPrivateKey,
    },
    /// Fine-grained personal access token
    Token(GithubApiToken),
}
impl GithubCredentials {
    /// Rejects partial or overlapping credentials
    pub fn parse(
        app_id: Option<&str>,
        key: Option<&str>,
        token: Option<&str>,
    ) -> Result<Self, GithubAuthError> {
        match (app_id, key, token) {
            (Some(id), Some(pem), None) => Ok(Self::App {
                app_id: GithubAppId(id.parse().map_err(|_| GithubAuthError::Credentials)?),
                private_key: GithubAppPrivateKey::parse(pem)?,
            }),
            (None, None, Some(s)) => Ok(Self::Token(GithubApiToken::parse(s)?)),
            _ => Err(GithubAuthError::Credentials),
        }
    }
    /// Whether a delivery must identify the installation
    pub fn requires_installation(&self) -> bool {
        matches!(self, Self::App { .. })
    }
}

/// Signs a ten-minute assertion with one minute of clock skew
pub fn sign_app_jwt(
    app_id: GithubAppId,
    key: &GithubAppPrivateKey,
    now: UnixMillis,
) -> Result<String, GithubAuthError> {
    let seconds = (now.as_millis() / 1000) as i64;
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = serde_json::json!({"iat":seconds-60,"exp":seconds+540,"iss":app_id.to_string()});
    let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
    let input = format!("{header}.{payload}");
    let signature = key
        .0
        .try_sign(input.as_bytes())
        .map_err(|_| GithubAuthError::Signing)?;
    Ok(format!(
        "{input}.{}",
        URL_SAFE_NO_PAD.encode(signature.to_bytes())
    ))
}

/// Repository-scoped installation token request
#[derive(Debug, Serialize)]
pub struct InstallationTokenRequest {
    repositories: [String; 1],
    permissions: Permissions,
}
#[derive(Debug, Serialize)]
struct Permissions {
    administration: &'static str,
    actions: &'static str,
    pull_requests: &'static str,
}
/// Limits registration and verification to the requested repository
pub fn installation_token_request(repo: &RepoSlug) -> InstallationTokenRequest {
    InstallationTokenRequest {
        repositories: [repo.repo().to_owned()],
        permissions: Permissions {
            administration: "write",
            actions: "read",
            pull_requests: "read",
        },
    }
}

/// Repository runner registration
#[derive(Debug, Serialize)]
pub struct JitConfigRequest {
    /// Deterministic runner name
    pub name: String,
    /// Deployment group
    pub runner_group_id: NonZeroU64,
    /// Advertised capabilities
    pub labels: Vec<RunnerLabel>,
    /// Workspace under the runner installation
    pub work_folder: &'static str,
}
impl JitConfigRequest {
    /// Advertises the matched route and configured extra labels
    pub fn new(config: &GithubActionsConfig, job: &MatchedJob, attempt: u16) -> Self {
        let mut labels = vec![
            RunnerLabel::parse("self-hosted").unwrap(),
            RunnerLabel::parse("linux").unwrap(),
        ];
        for label in std::iter::once(&job.matched_label).chain(&job.route.extra_labels) {
            if !labels.contains(label) {
                labels.push(label.clone())
            }
        }
        Self {
            name: runner_name(job.job_id, attempt),
            runner_group_id: config.runner_group_id,
            labels,
            work_folder: "_work",
        }
    }
}
/// Single-use, base64-encoded runner bootstrap
#[derive(Deserialize)]
#[serde(try_from = "String")]
pub struct EncodedJitConfig(pub(super) String);
redacted!(EncodedJitConfig);
impl TryFrom<String> for EncodedJitConfig {
    type Error = GithubAuthError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        if s.is_empty() || STANDARD.decode(&s).is_err() {
            return Err(GithubAuthError::Jit);
        }
        Ok(Self(s))
    }
}
/// Created registration
#[derive(Debug, Deserialize)]
pub struct JitRunner {
    /// Registration for cleanup
    pub id: NonZeroU64,
    /// Name assigned by GitHub
    pub name: String,
}
/// Response to generate-jitconfig
#[derive(Debug, Deserialize)]
pub struct JitConfigResponse {
    /// Registered runner
    pub runner: JitRunner,
    /// Single-job bootstrap secret
    pub encoded_jit_config: EncodedJitConfig,
}
/// Latest job state for a deferred job
#[derive(Debug, Deserialize)]
pub struct WorkflowJobStatus {
    id: WorkflowJobId,
    status: JobStatus,
    #[serde(default)]
    runner_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "super::types::deserialize_optional_nonzero_u64"
    )]
    runner_id: Option<NonZeroU64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum JobStatus {
    Queued,
    InProgress,
    Completed,
    #[serde(other)]
    Other,
}

/// Live workflow job and its actual assignment
pub enum LiveJob {
    /// GitHub has not yet reported an actionable status
    Other,
    /// Still awaiting a runner
    Queued,
    /// Already executing
    Running(Assignment),
    /// Finished before provisioning
    Completed(Assignment),
}

impl WorkflowJobStatus {
    /// Rejects responses for another job
    pub fn current(self, id: WorkflowJobId) -> Option<LiveJob> {
        if self.id != id {
            return None;
        }
        let assignment = Assignment::parse(self.runner_name.as_deref(), self.runner_id);
        Some(match self.status {
            JobStatus::Other => LiveJob::Other,
            JobStatus::Queued => LiveJob::Queued,
            JobStatus::InProgress => LiveJob::Running(assignment),
            JobStatus::Completed => LiveJob::Completed(assignment),
        })
    }
}

/// Classifies retryable GitHub failures and bounds server-requested delays
pub fn retry_delay(
    status: u16,
    retry_after: Option<&str>,
    remaining: Option<&str>,
    reset: Option<&str>,
    now: UnixMillis,
) -> Option<Duration> {
    let limited =
        status == 429 || (status == 403 && (retry_after.is_some() || remaining == Some("0")));
    if !limited && !(500..=599).contains(&status) {
        return None;
    }
    let seconds = retry_after
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| {
            limited
                .then_some(reset)
                .flatten()?
                .parse::<u64>()
                .ok()
                .map(|at| at.saturating_sub(now.as_millis() / 1000))
        })
        .unwrap_or(30);
    Some(Duration::from_secs(seconds.clamp(5, 3600)))
}

/// Detects GitHub 403 secondary rate-limit responses that omit retry headers
pub fn body_retry_delay(status: u16, body: &[u8]) -> Option<Duration> {
    #[derive(Deserialize)]
    struct ErrorBody {
        message: Option<String>,
    }
    if status != 403 {
        return None;
    }
    let message = serde_json::from_slice::<ErrorBody>(body)
        .ok()?
        .message?
        .to_ascii_lowercase();
    if message.contains("secondary rate limit")
        || message.contains("rate limit exceeded")
        || message.contains("abuse detection")
    {
        Some(Duration::from_secs(60))
    } else {
        None
    }
}
