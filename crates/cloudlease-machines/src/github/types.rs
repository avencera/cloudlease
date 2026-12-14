//! GitHub identifiers and deterministic machine names

use crate::ids::{ClassName, Hostname, RequestId, RunName};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{cmp::Ordering, fmt, num::NonZeroU64};
use thiserror::Error;
use uuid::Uuid;

/// A malformed GitHub identifier
#[derive(Debug, Error)]
#[error("invalid {0}")]
pub struct InvalidValue(pub(crate) &'static str);

macro_rules! value {
    ($name:ident, $doc:literal, $normalize:expr, $valid:expr $(,$derive:ident)*) => {
        #[doc = $doc]
        #[derive(Clone, Debug, Serialize, Deserialize $(, $derive)*)]
        #[serde(try_from = "String")]
        pub struct $name(String);

        impl $name {
            /// Parses and normalizes the wire value
            pub fn parse(input: impl Into<String>) -> Result<Self, InvalidValue> {
                let mut value = input.into();
                if $normalize {
                    value.make_ascii_lowercase();
                }
                let valid: fn(&str) -> bool = $valid;
                if !valid(&value) {
                    return Err(InvalidValue(stringify!($name)));
                }
                Ok(Self(value))
            }

            /// Returns the wire value
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = InvalidValue;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::parse(value)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}
macro_rules! identifier {
    ($name:ident,$doc:literal,$normalize:expr,$valid:expr) => {
        value!(
            $name, $doc, $normalize, $valid, Eq, PartialEq, Ord, PartialOrd
        );
    };
}
fn login(s: &str) -> bool {
    (1..=39).contains(&s.len())
        && !s.starts_with('-')
        && !s.ends_with('-')
        && !s.contains("--")
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
identifier!(GithubLogin, "A human account login", true, login);
identifier!(RepoSlug, "A canonical owner and repository", true, |s| s
    .split_once('/')
    .is_some_and(|(owner, repo)| login(owner)
        && (1..=100).contains(&repo.len())
        && !matches!(repo, "." | "..")
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))));
impl RepoSlug {
    /// Account that owns the repository
    pub fn owner(&self) -> &str {
        self.0.split_once('/').unwrap().0
    }
    /// Repository name without the account
    pub fn repo(&self) -> &str {
        self.0.split_once('/').unwrap().1
    }
}
identifier!(CommitSha, "A full Git commit hash", true, |s| s.len() == 40
    && s.bytes().all(|b| b.is_ascii_hexdigit()));
identifier!(Sha256Hex, "A lowercase SHA-256 digest", false, |s| s.len()
    == 64
    && s.bytes()
        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
identifier!(
    RunnerVersion,
    "A numeric runner release without a v prefix",
    false,
    |s| s.split('.').count() == 3
        && s.split('.')
            .all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
);
value!(
    RunnerLabel,
    "A case-insensitive runner label with its original spelling",
    false,
    |s| (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic())
);
impl PartialEq for RunnerLabel {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq_ignore_ascii_case(&other.0)
    }
}
impl Eq for RunnerLabel {}
impl PartialOrd for RunnerLabel {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for RunnerLabel {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .bytes()
            .map(|b| b.to_ascii_lowercase())
            .cmp(other.0.bytes().map(|b| b.to_ascii_lowercase()))
    }
}

macro_rules! id {
    ($name:ident,$doc:literal) => {
        #[doc=$doc]
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub NonZeroU64);
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}
id!(WorkflowJobId, "A workflow job");
id!(WorkflowRunId, "A workflow run");
id!(InstallationId, "A GitHub App installation");
id!(GithubAppId, "A GitHub App");
id!(PullRequestNumber, "A repository-local pull request number");

/// Parses a GitHub numeric ID where absent, null, or zero means unassigned
pub(crate) fn deserialize_optional_nonzero_u64<'de, D>(
    deserializer: D,
) -> Result<Option<NonZeroU64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u64>::deserialize(deserializer)?.and_then(NonZeroU64::new))
}

/// Workflow triggers that can be authorized
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowedWorkflowEvent {
    /// A pull request from the same repository
    PullRequest,
    /// A branch or tag update
    Push,
    /// A manual run
    WorkflowDispatch,
    /// A release
    Release,
    /// A scheduled run
    Schedule,
}

/// Derives a custom UUID with the repository and job as its namespace
pub fn job_request_id(repo: &RepoSlug, job_id: WorkflowJobId) -> RequestId {
    request_id(format!(
        "cloudlease-machines/github-actions/job\0{repo}\0{job_id}"
    ))
}
/// A distinct run for each ordered Spot candidate and retry attempt
pub fn job_run_request_id(
    repo: &RepoSlug,
    job_id: WorkflowJobId,
    class: &ClassName,
    attempt: u16,
) -> RequestId {
    request_id(format!(
        "cloudlease-machines/github-actions/job\0{repo}\0{job_id}\0{class}\0{attempt}"
    ))
}
fn request_id(key: String) -> RequestId {
    let hash = Sha256::digest(key);
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    bytes[6] = (bytes[6] & 15) | 0x80;
    bytes[8] = (bytes[8] & 63) | 0x80;
    RequestId::parse(&Uuid::from_bytes(bytes).to_string()).unwrap()
}
/// A bounded display name that keeps the entire job number
pub fn job_run_name(repo: &RepoSlug, job_id: WorkflowJobId) -> RunName {
    let width = 59 - job_id.to_string().len();
    RunName::parse(format!("gh-{:.width$}-{job_id}", repo.repo())).unwrap()
}
/// Hostname for the job's machine
pub fn runner_hostname(job_id: WorkflowJobId) -> Hostname {
    Hostname::parse(format!("gha-{job_id}")).unwrap()
}
/// Registration name sent to GitHub
pub fn runner_name(job_id: WorkflowJobId, attempt: u16) -> String {
    format!("cloudlease-gha-{job_id}-a{attempt}")
}

/// Accepts only canonical registration names from this coordinator
pub fn parse_runner_name(name: &str) -> Option<(WorkflowJobId, u16)> {
    let (id, attempt) = name.strip_prefix("cloudlease-gha-")?.split_once("-a")?;
    let id = WorkflowJobId(id.parse().ok()?);
    let attempt = attempt.parse().ok()?;
    (attempt > 0 && runner_name(id, attempt) == name).then_some((id, attempt))
}
