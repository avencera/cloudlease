//! Admission in three steps, with no provider or network access

use super::{
    config::{GithubActionsConfig, LabelRoute},
    types::{
        AllowedWorkflowEvent, CommitSha, GithubLogin, InstallationId, PullRequestNumber, RepoSlug,
        RunnerLabel, WorkflowJobId, WorkflowRunId,
    },
    webhook::{ActorRef, RepoRef, WorkflowJobAction, WorkflowJobPayload},
};
use serde::{
    Deserialize,
    de::value::{Error, StrDeserializer},
};

/// Why a delivery needs no further work
#[derive(Debug, PartialEq, Eq)]
pub enum IgnoreReason {
    /// Wrong lifecycle action
    WrongAction,
    /// Repository outside deployment
    RepoNotAllowed,
    /// No configured route
    NoMatchingLabel,
    /// Multiple distinct routes
    AmbiguousLabels,
    /// Runner cannot satisfy all requested labels
    UnsupportedLabels,
    /// Sender outside policy
    ActorNotAllowed,
    /// App authentication needs an installation
    MissingInstallation,
}

/// A routed job awaiting authoritative checks
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedJob {
    /// Repository to query
    pub repo: RepoSlug,
    /// Job to track
    pub job_id: WorkflowJobId,
    /// Workflow to verify
    pub run_id: WorkflowRunId,
    /// Revision to verify
    pub head_sha: CommitSha,
    /// Canonical routing label
    pub matched_label: RunnerLabel,
    /// Selected machine policy
    pub route: Box<LabelRoute>,
    /// App installation if present
    pub installation_id: Option<InstallationId>,
    /// Authorized sender
    pub sender: GithubLogin,
}

/// Result before calling GitHub
#[derive(Debug, PartialEq, Eq)]
pub enum QueuedWebhookDecision {
    /// Skip the delivery
    Ignore(IgnoreReason),
    /// Query the workflow API
    VerifyRun(MatchedJob),
}

fn route<'a>(
    config: &'a GithubActionsConfig,
    payload: &WorkflowJobPayload,
) -> Result<(&'a RunnerLabel, &'a LabelRoute), IgnoreReason> {
    if !config.allowed_repos.contains(&payload.repository.full_name) {
        return Err(IgnoreReason::RepoNotAllowed);
    }
    let mut matches = payload
        .workflow_job
        .labels
        .iter()
        .filter_map(|s| config.labels.get_key_value(&RunnerLabel::parse(s).ok()?));
    let first = matches.next().ok_or(IgnoreReason::NoMatchingLabel)?;
    if matches.any(|(key, _)| key != first.0) {
        return Err(IgnoreReason::AmbiguousLabels);
    }
    Ok(first)
}
fn actor(config: &GithubActionsConfig, who: &ActorRef) -> Option<GithubLogin> {
    GithubLogin::parse(&who.login)
        .ok()
        .filter(|login| config.allowed_actors.contains(login))
}

/// Routes only queued jobs and checks sender before requesting an installation token
pub fn evaluate_queued_webhook(
    config: &GithubActionsConfig,
    payload: &WorkflowJobPayload,
    requires_installation: bool,
) -> QueuedWebhookDecision {
    use QueuedWebhookDecision::{Ignore, VerifyRun};
    if payload.action != WorkflowJobAction::Queued || payload.workflow_job.status != "queued" {
        return Ignore(IgnoreReason::WrongAction);
    }
    let (label, route) = match route(config, payload) {
        Ok(r) => r,
        Err(e) => return Ignore(e),
    };
    if payload.workflow_job.labels.iter().any(|s| {
        !["self-hosted", "linux", "x64", "arm64"]
            .iter()
            .any(|v| v.eq_ignore_ascii_case(s))
            && !label.as_str().eq_ignore_ascii_case(s)
            && !route
                .extra_labels
                .iter()
                .any(|extra| extra.as_str().eq_ignore_ascii_case(s))
    }) {
        return Ignore(IgnoreReason::UnsupportedLabels);
    }
    let Some(sender) = actor(config, &payload.sender) else {
        return Ignore(IgnoreReason::ActorNotAllowed);
    };
    let installation_id = payload.installation.as_ref().map(|i| i.id);
    if requires_installation && installation_id.is_none() {
        return Ignore(IgnoreReason::MissingInstallation);
    }
    let job = &payload.workflow_job;
    VerifyRun(MatchedJob {
        repo: payload.repository.full_name.clone(),
        job_id: job.id,
        run_id: job.run_id,
        head_sha: job.head_sha.clone(),
        matched_label: label.clone(),
        route: Box::new(route.clone()),
        installation_id,
        sender,
    })
}

/// Completion needs no API call or sender authorization
#[derive(Debug, PartialEq, Eq)]
pub enum CompletedWebhookDecision {
    /// Unrelated delivery
    Ignore(IgnoreReason),
    /// Store a tombstone even if the queue event has not arrived
    TrackOrRelease {
        /// Owning repository
        repo: RepoSlug,
        /// Completed job
        job_id: WorkflowJobId,
        /// Registered route
        matched_label: RunnerLabel,
    },
}
/// Routes completions independently of who stopped the job
pub fn evaluate_completed_webhook(
    config: &GithubActionsConfig,
    payload: &WorkflowJobPayload,
) -> CompletedWebhookDecision {
    use CompletedWebhookDecision::{Ignore, TrackOrRelease};
    if payload.action != WorkflowJobAction::Completed {
        return Ignore(IgnoreReason::WrongAction);
    }
    match route(config, payload) {
        Ok((label, _)) => TrackOrRelease {
            repo: payload.repository.full_name.clone(),
            job_id: payload.workflow_job.id,
            matched_label: label.clone(),
        },
        Err(e) => Ignore(e),
    }
}

/// Workflow run returned by GitHub
#[derive(Debug, Deserialize)]
pub struct WorkflowRunDetails {
    /// Workflow identifier
    pub id: WorkflowRunId,
    /// Trigger, including unsupported GitHub events
    pub event: String,
    /// Branch or tag
    pub head_branch: Option<String>,
    /// Revision under test
    pub head_sha: CommitSha,
    /// Workflow status
    pub status: String,
    /// Workflow repository
    pub repository: RepoRef,
    /// Source repository, absent for deleted forks
    pub head_repository: Option<RepoRef>,
    /// Original actor
    pub actor: ActorRef,
    /// Actor requesting a rerun
    pub triggering_actor: Option<ActorRef>,
    /// Associated pull requests
    pub pull_requests: Vec<RunPullRequestRef>,
}
/// Pull request association in a workflow
#[derive(Debug, Deserialize)]
pub struct RunPullRequestRef {
    /// Pull request number
    pub number: PullRequestNumber,
    /// Revision at run creation
    pub head: RunHeadRef,
}
/// A run association only needs the SHA because GitHub returns a partial repository here
#[derive(Debug, Deserialize)]
pub struct RunHeadRef {
    /// Revision at run creation
    pub sha: CommitSha,
}
/// Pull request source
#[derive(Debug, Deserialize)]
pub struct PrHeadRef {
    /// Source revision
    pub sha: CommitSha,
    /// Source repository
    pub repo: Option<RepoRef>,
}
/// Label on a pull request
#[derive(Debug, Deserialize)]
pub struct PrLabelRef {
    /// Label spelling
    pub name: String,
}
/// Live pull request returned by GitHub
#[derive(Debug, Deserialize)]
pub struct PullRequestDetails {
    /// Pull request number
    pub number: PullRequestNumber,
    /// Open or closed
    pub state: String,
    /// Author
    pub user: ActorRef,
    /// Current source
    pub head: PrHeadRef,
    /// Current labels
    pub labels: Vec<PrLabelRef>,
}
/// Why verification failed
#[derive(Debug, PartialEq, Eq)]
pub enum PolicyRejectReason {
    /// Unexpected repository
    RepositoryMismatch,
    /// Wrong workflow or finished run
    RunMismatch,
    /// Unexpected revision
    HeadShaMismatch,
    /// External or missing source
    ForkNotAllowed,
    /// Unsupported or disabled trigger
    EventNotAllowed,
    /// Unapproved account
    ActorNotAllowed,
    /// Push outside the configured refs
    PushRefNotAllowed,
    /// No matching open pull request
    MissingPullRequest,
    /// Opt-in label absent
    MissingPrLabel,
}
/// Next step after verifying the run
#[derive(Debug, PartialEq, Eq)]
pub enum RunPolicyDecision {
    /// Terminal failure
    Reject(PolicyRejectReason),
    /// Fetch this pull request before provisioning
    NeedsPullRequestCheck {
        /// Number from the matching head association
        pr_number: PullRequestNumber,
    },
    /// Non-PR event passed all checks
    Allow,
}
/// Checks the run against the signed job and the current deployment
pub fn evaluate_workflow_run(
    config: &GithubActionsConfig,
    matched: &MatchedJob,
    run: &WorkflowRunDetails,
) -> RunPolicyDecision {
    use PolicyRejectReason as R;
    use RunPolicyDecision::{Allow, NeedsPullRequestCheck, Reject};
    if run.repository.full_name != matched.repo || !config.allowed_repos.contains(&matched.repo) {
        return Reject(R::RepositoryMismatch);
    }
    if run.id != matched.run_id
        || !matches!(
            run.status.as_str(),
            "queued" | "in_progress" | "waiting" | "requested" | "pending"
        )
    {
        return Reject(R::RunMismatch);
    }
    if run.head_sha != matched.head_sha {
        return Reject(R::HeadShaMismatch);
    }
    if run
        .head_repository
        .as_ref()
        .is_none_or(|r| r.full_name != matched.repo)
    {
        return Reject(R::ForkNotAllowed);
    }
    let Ok(event) = AllowedWorkflowEvent::deserialize(StrDeserializer::<Error>::new(&run.event))
    else {
        return Reject(R::EventNotAllowed);
    };
    if !config.allowed_events.contains(&event) {
        return Reject(R::EventNotAllowed);
    }
    if actor(config, &run.actor).is_none()
        || run
            .triggering_actor
            .as_ref()
            .is_some_and(|a| actor(config, a).is_none())
    {
        return Reject(R::ActorNotAllowed);
    }
    match event {
        AllowedWorkflowEvent::PullRequest => run
            .pull_requests
            .iter()
            .find(|p| p.head.sha == matched.head_sha)
            .map_or(Reject(R::MissingPullRequest), |p| NeedsPullRequestCheck {
                pr_number: p.number,
            }),
        AllowedWorkflowEvent::Push
            if config.allowed_push_refs.as_ref().is_some_and(|patterns| {
                run.head_branch
                    .as_ref()
                    .is_none_or(|branch| !patterns.iter().any(|p| p.matches(branch)))
            }) =>
        {
            Reject(R::PushRefNotAllowed)
        }
        _ => Allow,
    }
}

/// Final pull request decision
#[derive(Debug, PartialEq, Eq)]
pub enum PrPolicyDecision {
    /// Terminal failure
    Reject(PolicyRejectReason),
    /// Same-repository opt-in verified
    Allow,
}
/// Checks the live response for the number selected by the run
pub fn evaluate_pull_request(
    config: &GithubActionsConfig,
    matched: &MatchedJob,
    pr: &PullRequestDetails,
) -> PrPolicyDecision {
    use PolicyRejectReason as R;
    use PrPolicyDecision::{Allow, Reject};
    if pr.state != "open" {
        return Reject(R::MissingPullRequest);
    }
    if actor(config, &pr.user).is_none() {
        return Reject(R::ActorNotAllowed);
    }
    if pr
        .head
        .repo
        .as_ref()
        .is_none_or(|r| r.full_name != matched.repo)
    {
        return Reject(R::ForkNotAllowed);
    }
    if pr.head.sha != matched.head_sha {
        return Reject(R::HeadShaMismatch);
    }
    if config
        .required_pr_label
        .as_ref()
        .is_some_and(|label| !pr.labels.iter().any(|l| l.name.eq_ignore_ascii_case(label)))
    {
        return Reject(R::MissingPrLabel);
    }
    Allow
}
