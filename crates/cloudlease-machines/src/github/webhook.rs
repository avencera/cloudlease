//! Authenticate the unmodified request body before decoding the delivery

use super::types::{CommitSha, InstallationId, RepoSlug, WorkflowJobId, WorkflowRunId};
use crate::time::Timestamp;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Deserializer};
use sha2::Sha256;
use std::{fmt, num::NonZeroU64};
use subtle::ConstantTimeEq;
use thiserror::Error;

/// Webhook signing secret
#[derive(Clone)]
pub struct WebhookSecret(Vec<u8>);
impl fmt::Debug for WebhookSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WebhookSecret([redacted])")
    }
}
impl WebhookSecret {
    /// Rejects missing secret material
    pub fn parse(s: &str) -> Result<Self, WebhookAuthError> {
        if s.trim().is_empty() {
            return Err(WebhookAuthError);
        }
        Ok(Self(s.as_bytes().to_vec()))
    }
}
/// No valid signature for these bytes
#[derive(Debug, Error, PartialEq, Eq)]
#[error("invalid GitHub webhook signature")]
pub struct WebhookAuthError;

/// Checks the SHA-256 delivery MAC in constant time
pub fn verify_webhook_signature(
    secret: &WebhookSecret,
    signature_header: Option<&str>,
    raw_body: &[u8],
) -> Result<(), WebhookAuthError> {
    let hex = signature_header
        .and_then(|h| h.strip_prefix("sha256="))
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or(WebhookAuthError)?;
    let mut tag = [0u8; 32];
    for (i, b) in tag.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|_| WebhookAuthError)?;
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(&secret.0).map_err(|_| WebhookAuthError)?;
    mac.update(raw_body);
    if bool::from(mac.finalize().into_bytes()[..].ct_eq(&tag)) {
        Ok(())
    } else {
        Err(WebhookAuthError)
    }
}

/// Loads deployment settings only for an authenticated delivery
pub fn authenticated_settings<T>(
    secret: &WebhookSecret,
    signature: Option<&str>,
    body: &[u8],
    load: impl FnOnce() -> T,
) -> Result<T, WebhookAuthError> {
    verify_webhook_signature(secret, signature, body)?;
    Ok(load())
}

/// Event dispatched by GitHub
#[derive(Debug)]
pub enum GithubWebhookEvent {
    /// Hook setup
    Ping {
        /// GitHub greeting
        zen: Option<String>,
        /// Hook identifier
        hook_id: Option<u64>,
    },
    /// Job lifecycle update
    WorkflowJob(Box<WorkflowJobPayload>),
    /// An unrelated event
    Unsupported {
        /// Event header
        event: String,
    },
}
/// Repository identity shared across GitHub APIs
#[derive(Debug, Clone, Deserialize)]
pub struct RepoRef {
    /// Owner and name
    pub full_name: RepoSlug,
}
/// A human or automation account, checked against policy before admission
#[derive(Debug, Clone, Deserialize)]
pub struct ActorRef {
    /// GitHub account name
    pub login: String,
}
/// Installation that received the event
#[derive(Debug, Clone, Deserialize)]
pub struct InstallationRef {
    /// Installation number
    pub id: InstallationId,
}
/// Job status change
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "String")]
pub enum WorkflowJobAction {
    /// Waiting for a runner
    Queued,
    /// Terminal
    Completed,
    /// Assigned to a runner
    InProgress,
    /// Waiting on prerequisites
    Waiting,
    /// Unknown action
    Other(String),
}
impl From<String> for WorkflowJobAction {
    fn from(s: String) -> Self {
        match s.as_str() {
            "queued" => Self::Queued,
            "completed" => Self::Completed,
            "in_progress" => Self::InProgress,
            "waiting" => Self::Waiting,
            _ => Self::Other(s),
        }
    }
}
/// Signed job delivery
#[derive(Clone, Debug, Deserialize)]
pub struct WorkflowJobPayload {
    /// State change
    pub action: WorkflowJobAction,
    /// Repository running the job
    pub repository: RepoRef,
    /// Event sender
    pub sender: ActorRef,
    /// App installation when present
    pub installation: Option<InstallationRef>,
    /// Job snapshot
    pub workflow_job: WorkflowJobInfo,
}
/// One step reported inside a completed `workflow_job` webhook
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct WorkflowJobStep {
    /// Step display name
    pub name: String,
    /// Step outcome such as `success`, `failure`, `skipped` or `cancelled`
    #[serde(default)]
    pub conclusion: Option<String>,
    /// When GitHub started the step
    #[serde(default, deserialize_with = "deserialize_optional_timestamp")]
    pub started_at: Option<Timestamp>,
    /// When GitHub finished the step
    #[serde(default, deserialize_with = "deserialize_optional_timestamp")]
    pub completed_at: Option<Timestamp>,
}

fn deserialize_optional_timestamp<'de, D>(deserializer: D) -> Result<Option<Timestamp>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    match raw.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(value) => Timestamp::parse(value)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

/// Job snapshot at delivery time
#[derive(Clone, Debug, Deserialize)]
pub struct WorkflowJobInfo {
    /// GitHub registration that accepted the job
    #[serde(
        default,
        deserialize_with = "super::types::deserialize_optional_nonzero_u64"
    )]
    pub runner_id: Option<NonZeroU64>,
    /// Runner name from the assignment, if any
    #[serde(default)]
    pub runner_name: Option<String>,
    /// Job identifier
    pub id: WorkflowJobId,
    /// Parent workflow
    pub run_id: WorkflowRunId,
    /// Display name
    pub name: String,
    /// Revision under test
    pub head_sha: CommitSha,
    /// Branch or tag
    pub head_branch: Option<String>,
    /// Requested runner labels
    pub labels: Vec<String>,
    /// Job status
    pub status: String,
    /// Terminal outcome if available
    pub conclusion: Option<String>,
    /// When GitHub created the queued job
    #[serde(default, deserialize_with = "deserialize_optional_timestamp")]
    pub created_at: Option<Timestamp>,
    /// When GitHub started running the job
    #[serde(default, deserialize_with = "deserialize_optional_timestamp")]
    pub started_at: Option<Timestamp>,
    /// When GitHub completed the job
    #[serde(default, deserialize_with = "deserialize_optional_timestamp")]
    pub completed_at: Option<Timestamp>,
    /// Step timings delivered on completed jobs
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub steps: Vec<WorkflowJobStep>,
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}
/// Invalid event headers or JSON
#[derive(Debug, Error)]
pub enum WebhookParseError {
    /// A required header was absent or empty
    #[error("missing GitHub event or delivery header")]
    Header,
    /// Malformed supported event
    #[error("invalid GitHub event: {0}")]
    Body(#[from] serde_json::Error),
}
/// Parses an authenticated delivery, ignoring extra GitHub fields
pub fn parse_webhook(
    event_header: Option<&str>,
    delivery_header: Option<&str>,
    raw_body: &[u8],
) -> Result<GithubWebhookEvent, WebhookParseError> {
    #[derive(Deserialize)]
    struct Ping {
        zen: Option<String>,
        hook_id: Option<u64>,
    }
    if delivery_header.is_none_or(|v| v.trim().is_empty()) {
        return Err(WebhookParseError::Header);
    }
    Ok(
        match event_header
            .filter(|s| !s.trim().is_empty())
            .ok_or(WebhookParseError::Header)?
        {
            "ping" => {
                let Ping { zen, hook_id } = serde_json::from_slice(raw_body)?;
                GithubWebhookEvent::Ping { zen, hook_id }
            }
            "workflow_job" => GithubWebhookEvent::WorkflowJob(serde_json::from_slice(raw_body)?),
            event => GithubWebhookEvent::Unsupported {
                event: event.to_owned(),
            },
        },
    )
}
