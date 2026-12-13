//! Runner policy checked against the machine catalog at deployment

use super::types::{
    AllowedWorkflowEvent, GithubLogin, RepoSlug, RunnerLabel, RunnerVersion, Sha256Hex,
};
use crate::{
    config::{MachineClass, MachinesConfig, ProviderClass},
    ids::{AppName, ClassName},
    provider::ProviderName,
};
use cloudlease_provider::{aws::Architecture, gcp::GcpProvisioningModel, trust::Prepare};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error as _, MapAccess, Visitor},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    num::{NonZeroU16, NonZeroU64},
    time::Duration,
};
use thiserror::Error;
use url::Url;

/// A full branch or tag ref with an optional wildcard
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct RefPattern(String);
impl TryFrom<String> for RefPattern {
    type Error = &'static str;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        if !(s.starts_with("refs/heads/") || s.starts_with("refs/tags/"))
            || s.split('/')
                .any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock"))
            || s.ends_with('.')
            || s.contains("..")
            || s.contains("@{")
            || s.matches('*').count() > 1
            || s.chars()
                .any(|c| c.is_control() || c.is_whitespace() || "~^:?[\\".contains(c))
        {
            return Err("invalid branch or tag pattern");
        }
        Ok(Self(s))
    }
}
impl RefPattern {
    /// GitHub supplies an unqualified name for both kinds of push, so either
    /// namespace can match a short name. Full refs match only their own namespace
    pub fn matches(&self, branch: &str) -> bool {
        let matches = |s: &str| match self.0.split_once('*') {
            None => s == self.0,
            Some((prefix, suffix)) => s
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.ends_with(suffix)),
        };
        if branch.starts_with("refs/") {
            matches(branch)
        } else {
            !branch.is_empty()
                && (matches(&format!("refs/heads/{branch}"))
                    || matches(&format!("refs/tags/{branch}")))
        }
    }
}

/// Machine and runner settings selected by one label
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LabelRoute {
    /// Class permitted for this app
    pub class: ClassName,
    /// Remaining candidates in stockout order
    #[serde(default)]
    pub fallback_classes: Vec<ClassName>,
    /// Hard run lifetime
    pub max_job_minutes: NonZeroU16,
    /// Optional tighter run budget
    pub spend_cap_cents: Option<NonZeroU64>,
    /// Machine preparation
    #[serde(default)]
    pub prepare: Prepare,
    /// Additional labels advertised to GitHub
    #[serde(default)]
    pub extra_labels: Vec<RunnerLabel>,
}

impl LabelRoute {
    /// Primary class followed by ordered stockout alternatives
    pub fn candidate_classes(&self) -> impl Iterator<Item = &ClassName> {
        std::iter::once(&self.class).chain(&self.fallback_classes)
    }
}
/// Whether this class buys only Spot capacity
pub fn is_spot(class: &MachineClass) -> bool {
    match &class.provider {
        ProviderClass::Aws(_) => true,
        ProviderClass::Gcp(gcp) => gcp.provisioning == GcpProvisioningModel::Spot,
        _ => false,
    }
}
fn needs_arm_digest(class: &MachineClass) -> bool {
    match &class.provider {
        ProviderClass::Aws(aws) => aws
            .requirements
            .architectures()
            .contains(&Architecture::Arm64),
        // Compute Engine exposes the processor family in the machine type
        ProviderClass::Gcp(gcp) => matches!(
            gcp.machine_type.as_str().split('-').next(),
            Some("t2a" | "c4a" | "n4a" | "a4x")
        ),
        _ => false,
    }
}

fn routes<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<RunnerLabel, LabelRoute>, D::Error> {
    struct Routes;
    impl<'de> Visitor<'de> for Routes {
        type Value = BTreeMap<RunnerLabel, LabelRoute>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("unique routing labels")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut labels = BTreeMap::new();
            while let Some((key, value)) = map.next_entry()? {
                if labels.insert(key, value).is_some() {
                    return Err(M::Error::custom("duplicate routing label"));
                }
            }
            Ok(labels)
        }
    }
    d.deserialize_map(Routes)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    #[serde(default)]
    allow_non_spot: bool,
    app: Option<AppName>,
    allowed_repos: BTreeSet<RepoSlug>,
    allowed_actors: BTreeSet<GithubLogin>,
    #[serde(default = "default_events")]
    allowed_events: BTreeSet<AllowedWorkflowEvent>,
    #[serde(default = "default_label")]
    required_pr_label: Option<String>,
    allowed_push_refs: Option<Vec<RefPattern>>,
    max_concurrent_jobs: NonZeroU16,
    max_pending_jobs: Option<NonZeroU16>,
    max_queue_wait_secs: Option<NonZeroU64>,
    runner_group_id: Option<NonZeroU64>,
    runner_version: RunnerVersion,
    runner_sha256_x64: Sha256Hex,
    runner_sha256_arm64: Option<Sha256Hex>,
    #[serde(deserialize_with = "routes")]
    labels: BTreeMap<RunnerLabel, LabelRoute>,
}

fn default_events() -> BTreeSet<AllowedWorkflowEvent> {
    use AllowedWorkflowEvent::{PullRequest, Push, Release, WorkflowDispatch};
    BTreeSet::from([PullRequest, Push, WorkflowDispatch, Release])
}
fn default_label() -> Option<String> {
    Some("cloudlease-ci".into())
}

/// Validated deployment settings
#[derive(Clone, Debug)]
pub struct GithubActionsConfig {
    /// Explicit permission to buy capacity outside Spot
    pub allow_non_spot: bool,
    /// Run owner
    pub app: AppName,
    /// Repositories that can consume capacity
    pub allowed_repos: BTreeSet<RepoSlug>,
    /// Human accounts permitted at every admission step
    pub allowed_actors: BTreeSet<GithubLogin>,
    /// Enabled triggers
    pub allowed_events: BTreeSet<AllowedWorkflowEvent>,
    /// Opt-in label, disabled only by explicit null
    pub required_pr_label: Option<String>,
    /// Permitted branch and tag patterns
    pub allowed_push_refs: Vec<RefPattern>,
    /// Concurrent provisioning and active jobs
    pub max_concurrent_jobs: NonZeroU16,
    /// Deferred job limit
    pub max_pending_jobs: NonZeroU16,
    /// Queue lifetime including retries
    pub max_queue_wait_secs: NonZeroU64,
    /// GitHub runner group
    pub runner_group_id: NonZeroU64,
    /// Pinned runner release
    pub runner_version: RunnerVersion,
    /// Digest for x86 machines
    pub runner_sha256_x64: Sha256Hex,
    /// Digest required for Arm machines
    pub runner_sha256_arm64: Option<Sha256Hex>,
    /// Deployment routes by case-insensitive label
    pub labels: BTreeMap<RunnerLabel, LabelRoute>,
    pub(super) api_base: String,
}

/// Deployment settings that cannot be used
#[derive(Debug, Error)]
pub enum GithubConfigError {
    /// On-demand or bare-metal class without explicit permission
    #[error("non-Spot class {0} requires allow_non_spot")]
    NonSpotClassNotAllowed(ClassName),
    /// Malformed JSON or field
    #[error("invalid GitHub Actions settings: {0}")]
    Json(#[from] serde_json::Error),
    /// A policy or catalog constraint
    #[error("invalid GitHub Actions settings: {0}")]
    Invalid(&'static str),
}

impl GithubActionsConfig {
    /// Applies defaults and checks every route against the owner's caps
    pub fn parse(json: &str, machines: &MachinesConfig) -> Result<Self, GithubConfigError> {
        use GithubConfigError::Invalid;
        let mut r: Raw = serde_json::from_str(json)?;
        // the lease helper appends paths to the literal base from the flat JSON file
        let base = Url::parse(&machines.api_base).map_err(|_| Invalid("invalid lease API base"))?;
        if base.query().is_some()
            || base.fragment().is_some()
            || !base.username().is_empty()
            || base.password().is_some()
            || machines.api_base.contains(['"', '\\'])
        {
            return Err(Invalid("invalid lease API base"));
        }
        let app = r
            .app
            .unwrap_or_else(|| AppName::parse("github-actions").unwrap());
        if r.allowed_repos.is_empty()
            || r.allowed_actors.is_empty()
            || r.allowed_events.is_empty()
            || r.labels.is_empty()
            || (r.allowed_events.contains(&AllowedWorkflowEvent::Push)
                && r.allowed_push_refs.as_ref().is_none_or(Vec::is_empty))
        {
            return Err(Invalid("empty allowlist or routes"));
        }
        if r.required_pr_label
            .as_ref()
            .is_some_and(|s| s.trim() != s || s.is_empty() || s.chars().count() > 64)
        {
            return Err(Invalid("invalid pull request label"));
        }
        let pending = r.max_pending_jobs.unwrap_or(NonZeroU16::new(32).unwrap());
        let wait = r
            .max_queue_wait_secs
            .unwrap_or(NonZeroU64::new(1800).unwrap());
        if r.max_concurrent_jobs.get() > 64
            || pending.get() > 128
            || !(60..=7200).contains(&wait.get())
        {
            return Err(Invalid("job limits out of range"));
        }
        let routes = r.labels.keys().cloned().collect::<BTreeSet<_>>();
        for (label, route) in &mut r.labels {
            if ["x64", "arm64"]
                .iter()
                .any(|arch| label.as_str().eq_ignore_ascii_case(arch))
            {
                return Err(Invalid("architecture cannot be a routing label"));
            }
            let mut architectures = BTreeSet::new();
            if route
                .extra_labels
                .iter()
                .any(|label| routes.contains(label))
            {
                return Err(Invalid("extra label matches a route"));
            }
            if route.fallback_classes.len() > 8 {
                return Err(Invalid("too many fallback classes"));
            }
            let mut seen = BTreeSet::new();
            for name in route.candidate_classes() {
                if !seen.insert(name) {
                    return Err(Invalid("duplicate candidate class"));
                }
                let class = machines
                    .class_for(&app, name)
                    .map_err(|_| Invalid("unknown or forbidden app/class"))?;
                if !r.allow_non_spot && !is_spot(class) {
                    return Err(GithubConfigError::NonSpotClassNotAllowed(name.clone()));
                }
                let minutes = route.max_job_minutes.get();
                if minutes < 5
                    || Duration::from_secs(u64::from(minutes) * 60)
                        > class.max_lifetime.min(machines.max_run_lifetime)
                    || route
                        .spend_cap_cents
                        .is_some_and(|cap| cap.get() > machines.run_spend_cap.whole_cents())
                    || route.extra_labels.len() > 16
                {
                    return Err(Invalid("route exceeds label, time or spend limits"));
                }
                match &class.provider {
                    ProviderClass::Aws(aws) => {
                        architectures.extend(aws.requirements.architectures().iter().copied())
                    }
                    _ => {
                        architectures.insert(if needs_arm_digest(class) {
                            Architecture::Arm64
                        } else {
                            Architecture::X86_64
                        });
                    }
                }
                if needs_arm_digest(class) && r.runner_sha256_arm64.is_none() {
                    return Err(Invalid("missing runner_sha256_arm64"));
                }
            }
            // registration precedes capacity selection, so every fallback must match
            for (name, arch) in [
                ("x64", Architecture::X86_64),
                ("arm64", Architecture::Arm64),
            ] {
                let capability = RunnerLabel::parse(name).expect("valid architecture");
                let guaranteed = architectures.len() == 1 && architectures.contains(&arch);
                if route.extra_labels.contains(&capability) {
                    if !guaranteed {
                        return Err(Invalid("architecture conflicts with route"));
                    }
                } else if guaranteed {
                    route.extra_labels.push(capability);
                }
            }
        }
        Ok(Self {
            allow_non_spot: r.allow_non_spot,
            app,
            allowed_repos: r.allowed_repos,
            allowed_actors: r.allowed_actors,
            allowed_events: r.allowed_events,
            required_pr_label: r.required_pr_label,
            allowed_push_refs: r.allowed_push_refs.unwrap_or_default(),
            max_concurrent_jobs: r.max_concurrent_jobs,
            max_pending_jobs: pending,
            max_queue_wait_secs: wait,
            runner_group_id: r.runner_group_id.unwrap_or(NonZeroU64::MIN),
            runner_version: r.runner_version,
            runner_sha256_x64: r.runner_sha256_x64,
            runner_sha256_arm64: r.runner_sha256_arm64,
            labels: r.labels,
            api_base: machines.api_base.clone(),
        })
    }
    /// Providers needed from the same catalog used at parse time
    pub fn required_providers(&self, machines: &MachinesConfig) -> BTreeSet<ProviderName> {
        self.labels
            .values()
            .flat_map(LabelRoute::candidate_classes)
            .map(|name| {
                machines
                    .class_for(&self.app, name)
                    .expect("validated machine catalog")
                    .provider
                    .name()
            })
            .collect()
    }
}
