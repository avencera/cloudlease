//! Signed workflow job deliveries and single-use GitHub runners

mod client;
#[expect(missing_docs, reason = "worker-rs generates undocumented Wasm exports")]
mod jobs;

use crate::{BUILD_VERSION, GATE, GATE_OBJECT};
use cloudlease_core::capacity::{AcquireDecision, CapacityLimit, decide_acquire};
use cloudlease_machines::{
    alert::{ALERT_COOLDOWN, Alert, AlertCooldown, Priority},
    config::MachinesConfig,
    github::{
        auth::{JitConfigRequest, JitConfigResponse, LiveJob},
        boot::{build_machine_request, build_run_request},
        jobs::{
            Admission, Assignment, Claim, Cleanup, CleanupFailure, Deletion, JobCompletionReason,
            LeaseOutcome, Registration, RunnerKey, RunnerState, retry_backoff,
        },
        metrics::{
            CacheStepSummary, GithubMetricsReport, JobConclusion, MetricsQuery, MetricsSnapshot,
            MetricsSnapshotRequest, RunnerMetric, RunnerOutcome, StockoutAttempt,
        },
        policy::{
            CompletedWebhookDecision, MatchedJob, PolicyRejectReason, PrPolicyDecision,
            QueuedWebhookDecision, RunPolicyDecision, evaluate_completed_webhook,
            evaluate_pull_request, evaluate_queued_webhook, evaluate_workflow_run,
        },
        types::runner_name,
        webhook::{GithubWebhookEvent, WorkflowJobAction, authenticated_settings, parse_webhook},
    },
    ids::{AppName, ClassName, MachineId, RunId, RunName},
    inspect::{RunSummary, SummaryRequest},
    money::MicroUsd,
    provider::ProviderName,
    spend::{IndexEntry, IndexedRun},
    wire::{
        ApiError, Caller, ErrorCode, LeaseState, ReleaseRunRequest, RunAction, RunCall,
        RunReleaseReason, RunState,
    },
};
use cloudlease_worker::capacity::CapacityClient;
use cloudlease_worker::{http::json_response, runtime::now};
use futures_util::StreamExt;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use worker::{Env, Request, Response};

use super::{
    api::forward,
    fanout::{ask_runs, mark_released},
    index::list_runs,
    inspect::RUN_SUMMARY_PATH,
    settings::{self, GithubActionsSettings, answer, internal},
};
use client::{GithubClient, GithubClientError};
pub use jobs::GithubJobs;
use jobs::{Delivery, Enqueue};

fn status(code: u16, value: &str) -> worker::Result<Response> {
    json_response(code, &json!({"status":value}))
}

pub(super) async fn webhook(request: &mut Request, env: &Env) -> Result<Response, ApiError> {
    if !settings::github_configured(env) {
        return Err(ApiError::new(ErrorCode::NotFound, "no such route"));
    }
    let Ok(secret) = settings::github_secret(env) else {
        return status(503, "unavailable").map_err(internal);
    };
    let invalid = || ApiError::new(ErrorCode::InvalidRequest, "invalid GitHub webhook");
    let mut raw = Vec::new();
    if let Ok(mut stream) = request.stream() {
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|_| invalid())?;
            if raw.len() + bytes.len() > 512 * 1024 {
                return Err(invalid());
            }
            raw.extend_from_slice(&bytes);
        }
    }
    let header = |name| request.headers().get(name).map_err(|_| invalid());
    let settings = authenticated_settings(
        &secret,
        header("X-Hub-Signature-256")?.as_deref(),
        &raw,
        || {
            let machines = settings::config(env).ok()?;
            settings::github_actions(env, &machines)?.ok()
        },
    )
    .map_err(|_| ApiError::new(ErrorCode::Unauthorized, "invalid GitHub signature"))?;
    let Some(settings) = settings else {
        return status(503, "unavailable").map_err(internal);
    };
    let event = parse_webhook(
        header("X-GitHub-Event")?.as_deref(),
        header("X-GitHub-Delivery")?.as_deref(),
        &raw,
    )
    .map_err(|_| invalid())?;
    let payload = match event {
        GithubWebhookEvent::Ping { .. } => return status(200, "pong").map_err(internal),
        GithubWebhookEvent::Unsupported { .. } => {
            return json_response(
                202,
                &json!({"status":"ignored","reason":"unsupported_event"}),
            )
            .map_err(internal);
        }
        GithubWebhookEvent::WorkflowJob(payload) => payload,
    };
    let delivery = Delivery {
        id: payload.workflow_job.id,
        repo: payload.repository.full_name.clone(),
        assignment: Assignment::parse(
            payload.workflow_job.runner_name.as_deref(),
            payload.workflow_job.runner_id,
        ),
        workflow_run_id: Some(payload.workflow_job.run_id),
        conclusion: payload
            .workflow_job
            .conclusion
            .as_deref()
            .and_then(JobConclusion::parse),
        github_created_at: payload.workflow_job.created_at,
        github_started_at: payload.workflow_job.started_at,
        github_completed_at: payload.workflow_job.completed_at,
        cache: matches!(payload.action, WorkflowJobAction::Completed)
            .then(|| CacheStepSummary::from_steps(&payload.workflow_job.steps)),
    };
    match payload.action {
        WorkflowJobAction::InProgress if settings.config.allowed_repos.contains(&delivery.repo) => {
            let tracked = jobs::send::<bool>(env, "in-progress", &delivery)
                .await
                .map_err(internal)?;
            return if tracked {
                status(200, "assigned")
            } else {
                status(202, "ignored")
            }
            .map_err(internal);
        }
        WorkflowJobAction::Completed => {
            if let CompletedWebhookDecision::TrackOrRelease { .. } =
                evaluate_completed_webhook(&settings.config, &payload)
            {
                jobs::send::<()>(env, "completed", &delivery)
                    .await
                    .map_err(internal)?;
                return status(200, "completed").map_err(internal);
            }
        }
        WorkflowJobAction::Queued => {
            let requires_installation = settings.credentials.requires_installation();
            if let QueuedWebhookDecision::VerifyRun(job) =
                evaluate_queued_webhook(&settings.config, &payload, requires_installation)
            {
                return match jobs::send(
                    env,
                    "enqueue",
                    &Enqueue::from_matched(&job, payload.workflow_job.created_at),
                )
                .await
                .map_err(internal)?
                {
                    Admission::Duplicate | Admission::AlreadyCompleted => status(200, "duplicate"),
                    Admission::Enqueued => status(202, "enqueued"),
                    Admission::QueueFull => status(202, "queue_full"),
                }
                .map_err(internal);
            }
        }
        _ => {}
    }
    status(202, "ignored").map_err(internal)
}

pub(super) async fn metrics(request: &Request, env: &Env) -> Result<Response, ApiError> {
    if !settings::github_configured(env) {
        return Err(ApiError::new(ErrorCode::NotFound, "no such route"));
    }
    let machines = settings::config(env)?;
    let github_config = settings::github_policy(env, &machines).map_err(internal)?;
    let url = request.url().map_err(internal)?;
    let param = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    let since = param("since");
    let repo = param("repo");
    let provider = param("provider");
    let query = MetricsQuery::parse(
        since.as_deref(),
        repo.as_deref(),
        provider.as_deref(),
        now(),
    )
    .map_err(|message| ApiError::new(ErrorCode::InvalidRequest, message))?;

    let indexed_github_runs: Vec<IndexEntry> = list_runs(env, query.window())
        .await
        .map_err(internal)?
        .into_iter()
        .filter(|entry| entry.run.app == github_config.app)
        .collect();
    let indexed_run_ids: Vec<RunId> = indexed_github_runs
        .iter()
        .map(|entry| entry.run.run_id.clone())
        .collect();

    let snapshot: MetricsSnapshot = jobs::send(
        env,
        "metrics",
        &MetricsSnapshotRequest {
            since: query.window().since(),
            repo: query.repo().cloned(),
            run_ids: indexed_run_ids,
        },
    )
    .await
    .map_err(internal)?;

    let class_providers: BTreeMap<ClassName, ProviderName> = machines
        .classes()
        .iter()
        .map(|(name, class)| (name.clone(), class.provider.name()))
        .collect();
    let label_primary_classes: BTreeMap<_, ClassName> = github_config
        .labels
        .iter()
        .map(|(label, route)| (label.clone(), route.class.clone()))
        .collect();

    let snapshot_run_ids: BTreeSet<RunId> = snapshot
        .runners
        .iter()
        .flat_map(|runner| {
            std::iter::once(runner.run_id.clone()).chain(
                runner
                    .stockout_attempts
                    .iter()
                    .map(|attempt| attempt.run_id.clone()),
            )
        })
        .collect();
    let mut entries: Vec<IndexEntry> = indexed_github_runs
        .into_iter()
        .filter(|entry| {
            query
                .provider()
                .is_none_or(|provider| entry.run.provider == provider)
                && (query.repo().is_none() || snapshot_run_ids.contains(&entry.run.run_id))
        })
        .collect();
    let mut indexed_ids: BTreeSet<RunId> = entries
        .iter()
        .map(|entry| entry.run.run_id.clone())
        .collect();
    // ensure every created tracked runner run is asked even if its index entry fell outside list_runs
    for runner in &snapshot.runners {
        if (runner.run_created || runner.provisioned_at.is_some())
            && indexed_ids.insert(runner.run_id.clone())
            && let Some(&provider) = class_providers.get(&runner.class)
            && query.provider().is_none_or(|wanted| provider == wanted)
            && let Ok(name) = RunName::parse(format!("gh-{}", runner.key.0))
        {
            entries.push(IndexEntry {
                run: IndexedRun {
                    run_id: runner.run_id.clone(),
                    app: github_config.app.clone(),
                    name,
                    class: runner.class.clone(),
                    provider,
                    created_at: runner.claimed_at,
                    deadline_at: query.window().until(),
                },
                ended_at: runner.ended_at,
            });
        }
    }

    let summary_request = SummaryRequest {
        as_of: query.window().until(),
    };
    let answers =
        ask_runs::<_, RunSummary>(env, entries, RUN_SUMMARY_PATH, Some(&summary_request)).await;
    mark_released(env, "github-metrics", &answers).await;

    let report = GithubMetricsReport::build(
        BUILD_VERSION.to_owned(),
        &query,
        &snapshot,
        &class_providers,
        &label_primary_classes,
        answers,
    );
    answer(200, &report)
}

const MAX_PROVISIONS_PER_ALARM: usize = 4;

struct Pipeline<'a> {
    client: GithubClient<'a>,
    runs: Runs<'a>,
    env: &'a Env,
    machines: &'a MachinesConfig,
    settings: &'a GithubActionsSettings,
    jobs: &'a GithubJobs,
}

#[derive(Deserialize)]
struct Run {
    state: RunState,
    machines: Vec<Lease>,
}
#[derive(Deserialize)]
struct Lease {
    lease_id: MachineId,
    state: LeaseState,
    release: Option<Release>,
}
#[derive(Deserialize)]
struct Release {
    out_of_stock: bool,
}
#[derive(Deserialize)]
struct Failure {
    error: FailureCode,
}
#[derive(Deserialize)]
struct FailureCode {
    code: ErrorCode,
}

enum Stop {
    Rejected(PolicyRejectReason),
    Api(GithubClientError),
    RegistrationFailed(GithubClientError),
    Capacity,
    Observed,
    Uncertain(Duration),
    Failed,
    Retry(Duration),
    Stockout,
}
impl From<GithubClientError> for Stop {
    fn from(error: GithubClientError) -> Self {
        match error {
            GithubClientError::Transient(delay) => Self::Retry(delay),
            error => Self::Api(error),
        }
    }
}

struct Candidate {
    class: ClassName,
    run: RunId,
    attempts: u16,
}

struct Runs<'a> {
    env: &'a Env,
    app: &'a AppName,
}
impl Runs<'_> {
    async fn run<T: DeserializeOwned>(
        &self,
        id: &RunId,
        action: RunAction,
    ) -> Result<T, ErrorCode> {
        let call = RunCall {
            run: id.clone(),
            caller: Caller::Client(self.app.clone()),
            action,
        };
        let mut response = forward(self.env, &call)
            .await
            .map_err(|_| ErrorCode::Internal)?;
        let bytes = response.bytes().await.map_err(|_| ErrorCode::Internal)?;
        if !(200..300).contains(&response.status_code()) {
            return Err(serde_json::from_slice::<Failure>(&bytes)
                .map_or(ErrorCode::Internal, |f| f.error.code));
        }
        serde_json::from_slice(&bytes).map_err(|_| ErrorCode::Internal)
    }

    async fn release(&self, id: &RunId) -> Result<(), ErrorCode> {
        match self
            .run::<Run>(
                id,
                RunAction::Release(ReleaseRunRequest {
                    reason: RunReleaseReason::Requested,
                }),
            )
            .await
        {
            Ok(_) | Err(ErrorCode::RunNotFound | ErrorCode::RunEnded) => Ok(()),
            Err(code) => Err(code),
        }
    }
}

impl Pipeline<'_> {
    async fn delete(&self, registration: &Registration) -> Result<Deletion, GithubClientError> {
        let client = &self.client;
        let token = client
            .resolve_token(
                &self.settings.credentials,
                &registration.repo,
                registration.installation_id,
                now(),
            )
            .await?;
        let id = match registration.id {
            Some(id) => id,
            None => {
                let (seed, attempt) = registration.key;
                let Some(id) = client
                    .find_runner_by_name(&token, &registration.repo, &runner_name(seed, attempt))
                    .await?
                else {
                    return Ok(Deletion::NotFound);
                };
                id
            }
        };
        client.delete_runner(&token, &registration.repo, id).await
    }

    async fn cleanup(&self) -> worker::Result<()> {
        let config = &self.settings.config;
        while let Some(item) = self
            .jobs
            .apply(config, false, |jobs, at| {
                jobs.cleanup()
                    .iter()
                    .filter(|item| item.retry_at <= at)
                    .min_by_key(|item| !matches!(item.action, Cleanup::Release(_)))
                    .cloned()
            })
            .await?
        {
            let failure = match &item.action {
                Cleanup::Release(run) => match self.runs.release(run).await {
                    Ok(()) => {
                        self.jobs
                            .apply(config, false, |jobs, _| jobs.confirm_release(run))
                            .await?;
                        continue;
                    }
                    Err(
                        ErrorCode::Unauthorized | ErrorCode::Forbidden | ErrorCode::InvalidRequest,
                    ) => CleanupFailure::Permanent,
                    Err(_) => CleanupFailure::Retry(Duration::ZERO),
                },
                Cleanup::Unregister(reg) | Cleanup::CheckIdle(reg) => {
                    match self.delete(reg).await {
                        Ok(result) => {
                            let at = self
                                .jobs
                                .apply(config, false, |jobs, at| {
                                    jobs.confirm_delete(reg, result);
                                    at
                                })
                                .await?;
                            if matches!(result, Deletion::Deleted | Deletion::NotFound) {
                                self.jobs.update_runner_metric(reg.key, at, |runner| {
                                    if runner.outcome == RunnerOutcome::Active {
                                        runner.outcome = RunnerOutcome::CanceledIdle;
                                    }
                                    runner.ended_at.get_or_insert(at);
                                })?;
                            }
                            continue;
                        }
                        Err(GithubClientError::Transient(delay)) => CleanupFailure::Retry(delay),
                        Err(error) => {
                            worker::console_error!(
                                "GitHub runner cleanup error: {}",
                                error.description()
                            );
                            CleanupFailure::Permanent
                        }
                    }
                }
            };
            if self
                .jobs
                .apply(config, false, |jobs, at| {
                    jobs.cleanup_failed(&item, failure, at)
                })
                .await?
            {
                let (kind, message) = match item.action {
                    Cleanup::Release(_) => (
                        "release",
                        "Run release failed. Check machine permissions. Release will retry hourly.",
                    ),
                    _ => (
                        "unregister",
                        "Check GitHub Actions credentials and remove unused runner registrations.",
                    ),
                };
                self.notify(
                    "GitHub runner cleanup failed",
                    message.into(),
                    Some(format!("github-cleanup:{kind}")),
                )
                .await;
            }
        }
        Ok(())
    }

    async fn alarm(&self) -> worker::Result<()> {
        let config = &self.settings.config;
        let active = self
            .jobs
            .apply(config, false, |jobs, _| {
                jobs.runners()
                    .filter(|(_, r)| !matches!(r.state, RunnerState::Provisioning { .. }))
                    .map(|(key, r)| (key, r.clone()))
                    .collect::<Vec<_>>()
            })
            .await?;
        for (key, runner) in active {
            let run = &runner.run_id;
            let ended = match self.runs.run::<Run>(run, RunAction::Read).await {
                Ok(view) => {
                    view.state != RunState::Open
                        || view.machines.iter().any(|l| {
                            matches!(l.state, LeaseState::Released | LeaseState::Releasing)
                        })
                }
                Err(code) => matches!(code, ErrorCode::RunNotFound | ErrorCode::RunEnded),
            };
            if !ended {
                continue;
            }
            let mut outcome = LeaseOutcome::Ended;
            if let RunnerState::Busy { job_id, .. } = runner.state {
                let live = async {
                    let token = self
                        .client
                        .resolve_token(
                            &self.settings.credentials,
                            &runner.repo,
                            runner.installation_id,
                            now(),
                        )
                        .await?;
                    self.client
                        .get_workflow_job(&token, &runner.repo, job_id)
                        .await?
                        .current(job_id)
                        .ok_or(GithubClientError::InvalidResponse)
                }
                .await;
                match live {
                    Ok(LiveJob::Queued) => outcome = LeaseOutcome::Queued(job_id),
                    Ok(LiveJob::Running(_)) => outcome = LeaseOutcome::StillRunning,
                    Ok(LiveJob::Other) | Err(_) => {
                        worker::console_warn!("Cannot verify ended GitHub job {job_id}");
                        outcome = LeaseOutcome::Unverified;
                    }
                    Ok(LiveJob::Completed(_)) => {}
                }
            }
            let (reconciled, at) = self
                .jobs
                .apply(config, false, |jobs, at| {
                    let existed = jobs.runners().any(|(rk, _)| rk == key);
                    jobs.reconcile_ended(key, outcome, at);
                    (existed, at)
                })
                .await?;
            if reconciled {
                match runner.state {
                    RunnerState::Idle { .. } => {
                        self.jobs.update_runner_metric(key, at, |m| {
                            m.outcome = RunnerOutcome::ReconciledIdle;
                            m.ended_at.get_or_insert(at);
                        })?;
                    }
                    RunnerState::BusyUnknown { .. } => {
                        self.jobs.update_runner_metric(key, at, |m| {
                            m.outcome = RunnerOutcome::ReconciledBusy;
                            m.ended_at.get_or_insert(at);
                        })?;
                    }
                    RunnerState::Busy { job_id, .. } if outcome != LeaseOutcome::Unverified => {
                        self.jobs.update_runner_metric(key, at, |m| {
                            m.outcome = RunnerOutcome::ReconciledBusy;
                            m.ended_at.get_or_insert(at);
                        })?;
                        self.jobs.update_job_metric(
                            job_id,
                            &runner.repo,
                            at,
                            |job| match outcome {
                                LeaseOutcome::Queued(_) | LeaseOutcome::StillRunning => {
                                    job.requeued_after_loss =
                                        job.requeued_after_loss.saturating_add(1);
                                }
                                LeaseOutcome::Ended => {
                                    job.completed_at.get_or_insert(at);
                                    job.completion_reason
                                        .get_or_insert(JobCompletionReason::LeaseEnded);
                                }
                                LeaseOutcome::Unverified => {}
                            },
                        )?;
                    }
                    _ => {}
                }
            }
        }
        let (expired, expired_at) = self
            .jobs
            .apply(config, false, |jobs, at| (jobs.expire_stale(at), at))
            .await?;
        for (id, repo) in &expired.deferred {
            self.jobs.update_job_metric(*id, repo, expired_at, |job| {
                job.completed_at.get_or_insert(expired_at);
                job.completion_reason
                    .get_or_insert(JobCompletionReason::QueueExpired);
            })?;
            self.notify(
                "GitHub queue expired",
                format!("{repo} job {id} expired before pickup"),
                Some(format!("github-expired:{repo}")),
            )
            .await;
        }
        for (id, repo) in &expired.lost {
            self.jobs.update_job_metric(*id, repo, expired_at, |job| {
                job.completed_at.get_or_insert(expired_at);
                job.completion_reason
                    .get_or_insert(JobCompletionReason::LeaseEnded);
            })?;
        }
        for id in expired.stale_running {
            self.jobs
                .close_existing_job_metric(id, expired_at, JobCompletionReason::LeaseEnded)?;
        }
        for key in expired.expired_claims {
            self.jobs.update_runner_metric(key, expired_at, |runner| {
                if runner.outcome == RunnerOutcome::Active {
                    runner.outcome = RunnerOutcome::Expired;
                }
                runner.ended_at.get_or_insert(expired_at);
            })?;
        }
        self.jobs.prune_metrics(expired_at)?;
        self.cleanup().await?;
        for _ in 0..MAX_PROVISIONS_PER_ALARM {
            let Some((
                Claim {
                    job_id,
                    pending,
                    run_id,
                },
                claimed_at,
            )) = self
                .jobs
                .apply(config, false, |jobs, at| {
                    jobs.claim(at).map(|claim| (claim, at))
                })
                .await?
            else {
                break;
            };
            self.jobs
                .update_job_metric(job_id, &pending.repo, claimed_at, |job| {
                    job.workflow_run_id.get_or_insert(pending.workflow_run_id);
                    job.label
                        .get_or_insert_with(|| pending.matched_label.clone());
                    job.initial_class
                        .get_or_insert_with(|| pending.class.clone());
                    job.queued_at.get_or_insert(pending.queued_at);
                    job.first_claimed_at.get_or_insert(claimed_at);
                    job.attempts = job.attempts.max(pending.attempts);
                })?;
            self.jobs.upsert_runner_metric(&RunnerMetric {
                key: (job_id, pending.attempts),
                repo: pending.repo.clone(),
                label: pending.matched_label.clone(),
                class: pending.class.clone(),
                run_id: run_id.clone(),
                stockout_attempts: Vec::new(),
                run_created: false,
                claimed_at,
                registered_at: None,
                provisioned_at: None,
                assigned_job_id: None,
                assigned_at: None,
                ended_at: None,
                outcome: RunnerOutcome::Active,
                updated_at: claimed_at,
            })?;
            if let Some(job) = pending.matched(job_id, config) {
                self.provision(
                    job,
                    Candidate {
                        class: pending.class,
                        run: run_id,
                        attempts: pending.attempts,
                    },
                )
                .await?;
            } else {
                self.stop(
                    (job_id, pending.attempts),
                    Stop::Rejected(PolicyRejectReason::RouteRemoved),
                )
                .await?;
            }
            self.cleanup().await?;
        }
        Ok(())
    }

    async fn notify(&self, title: &str, message: String, cooldown_key: Option<String>) {
        super::alerts::notify(
            self.env,
            &Alert {
                title: title.into(),
                message,
                priority: Priority::Default,
                cooldown: cooldown_key.map(|key| AlertCooldown {
                    key,
                    duration: ALERT_COOLDOWN,
                }),
            },
        )
        .await;
    }

    async fn authorize(&self, job: &MatchedJob, attempt: u16) -> Result<JitConfigResponse, Stop> {
        let client = &self.client;
        let config = &self.settings.config;
        let token = client
            .resolve_token(
                &self.settings.credentials,
                &job.repo,
                job.installation_id,
                now(),
            )
            .await?;
        let run = client
            .get_workflow_run(&token, &job.repo, job.run_id)
            .await?;
        match evaluate_workflow_run(config, job, &run) {
            RunPolicyDecision::Reject(reason) => return Err(Stop::Rejected(reason)),
            RunPolicyDecision::NeedsPullRequestCheck { pr_number } => {
                let pr = client
                    .get_pull_request(&token, &job.repo, pr_number)
                    .await?;
                if pr.number != pr_number {
                    return Err(Stop::Api(GithubClientError::InvalidResponse));
                }
                if let PrPolicyDecision::Reject(reason) = evaluate_pull_request(config, job, &pr) {
                    return Err(Stop::Rejected(reason));
                }
            }
            RunPolicyDecision::Allow => {}
        }
        {
            let current = client
                .get_workflow_job(&token, &job.repo, job.job_id)
                .await?;
            let key = (job.job_id, attempt);
            match current
                .current(job.job_id)
                .ok_or(Stop::Api(GithubClientError::InvalidResponse))?
            {
                LiveJob::Other => return Err(Stop::Retry(Duration::ZERO)),
                LiveJob::Queued => {}
                status => {
                    let at = self
                        .jobs
                        .apply(config, false, |jobs, at| {
                            jobs.discard(key);
                            match &status {
                                LiveJob::Running(a) => {
                                    jobs.in_progress(job.job_id, &job.repo, a, at);
                                }
                                LiveJob::Completed(a) => jobs.complete(
                                    job.job_id,
                                    &job.repo,
                                    a,
                                    at,
                                    JobCompletionReason::JobNoLongerQueued,
                                ),
                                LiveJob::Queued | LiveJob::Other => unreachable!(),
                            }
                            at
                        })
                        .await
                        .map_err(|_| Stop::Failed)?;
                    let _ = self.jobs.update_runner_metric(key, at, |runner| {
                        if runner.outcome == RunnerOutcome::Active {
                            runner.outcome = RunnerOutcome::CanceledIdle;
                        }
                        runner.ended_at.get_or_insert(at);
                    });
                    match status {
                        LiveJob::Running(a) => {
                            let _ = self.jobs.update_job_metric(job.job_id, &job.repo, at, |m| {
                                m.started_at = Some(at);
                                if let Assignment::Managed(seed, attempt, _) = a {
                                    m.assigned_runner = Some((seed, attempt));
                                }
                            });
                            if let Assignment::Managed(seed, attempt, _) = a {
                                let _ =
                                    self.jobs
                                        .update_runner_metric((seed, attempt), at, |runner| {
                                            runner.assigned_job_id = Some(job.job_id);
                                            runner.assigned_at.get_or_insert(at);
                                        });
                            }
                        }
                        LiveJob::Completed(a) => {
                            let _ = self.jobs.update_job_metric(job.job_id, &job.repo, at, |m| {
                                m.completed_at.get_or_insert(at);
                                m.completion_reason
                                    .get_or_insert(JobCompletionReason::JobNoLongerQueued);
                                if let Assignment::Managed(seed, attempt, _) = a {
                                    m.assigned_runner = Some((seed, attempt));
                                }
                            });
                            if let Assignment::Managed(seed, attempt, _) = a {
                                let _ =
                                    self.jobs
                                        .update_runner_metric((seed, attempt), at, |runner| {
                                            runner.assigned_job_id.get_or_insert(job.job_id);
                                            runner.assigned_at.get_or_insert(at);
                                            if runner.outcome == RunnerOutcome::Active {
                                                runner.outcome = RunnerOutcome::ServedJob;
                                            }
                                            runner.ended_at.get_or_insert(at);
                                        });
                            }
                        }
                        LiveJob::Queued | LiveJob::Other => unreachable!(),
                    }
                    return Err(Stop::Observed);
                }
            }
        }
        // the gate still decides admission if capacity changes during registration
        let class = self
            .machines
            .class_for(&config.app, &job.route.class)
            .map_err(|_| Stop::Capacity)?;
        if let Ok(gate) = CapacityClient::connect(self.env, GATE, GATE_OBJECT)
            && let Ok(snapshot) = gate.snapshot().await
            && let Ok(limit) = CapacityLimit::new(snapshot.limit, u16::MAX)
        {
            let held = snapshot
                .permits
                .iter()
                .map(|p| u64::from(p.units.get()))
                .sum();
            if decide_acquire(None, held, class.gate_units, limit) == AcquireDecision::Exhausted {
                return Err(Stop::Capacity);
            }
        }
        client
            .generate_jit_config(
                &token,
                &job.repo,
                &JitConfigRequest::new(config, job, attempt),
            )
            .await
            .map_err(|error| match error {
                GithubClientError::Transient(delay) => Stop::Uncertain(delay),
                error => Stop::RegistrationFailed(error),
            })
    }

    async fn stop(&self, key: RunnerKey, reason: Stop) -> worker::Result<()> {
        let delay = retry_backoff(key.1);
        let id = key.0;
        let (alert, rejected_repo, stopped_at) = self
            .jobs
            .apply(&self.settings.config, false, |jobs, at| {
                let mut rejected_repo = None;
                match &reason {
                    Stop::Observed => {}
                    Stop::Rejected(reason) => {
                        worker::console_warn!("GitHub job {id} rejected: {reason:?}");
                        if let Some(cloudlease_machines::github::jobs::JobRecord::Waiting {
                            pending,
                            ..
                        }) = jobs.get(id)
                        {
                            rejected_repo = Some(pending.repo.clone());
                        }
                        jobs.reject(key, at)
                    }
                    Stop::Api(error) | Stop::RegistrationFailed(error) => {
                        let detail = error.description();
                        worker::console_error!("GitHub API error for job {id}: {detail}");
                        if matches!(reason, Stop::Api(_)) {
                            jobs.discard(key)
                        }
                        jobs.defer(key, delay, at);
                        let alert = jobs.alert_api_once(key).map(|repo| {
                            if error.is_auth() {
                                (
                                    "GitHub runner authorization failed",
                                    format!(
                                        "Check GitHub settings for {repo} job {id} ({detail}). Will retry until queue expiry."
                                    ),
                                    format!("github-api:{repo}:auth"),
                                )
                            } else {
                                (
                                    "GitHub runner API error",
                                    format!(
                                        "GitHub API error for {repo} job {id} ({detail}). Will retry until queue expiry."
                                    ),
                                    format!("github-api:{repo}:error"),
                                )
                            }
                        });
                        return (alert, None, at);
                    }
                    Stop::Retry(after) => {
                        jobs.discard(key);
                        jobs.defer(key, delay.max(*after), at)
                    }
                    Stop::Uncertain(after) => jobs.defer(key, delay.max(*after), at),
                    Stop::Capacity => {
                        jobs.discard(key);
                        jobs.defer(key, delay, at)
                    }
                    Stop::Failed | Stop::Stockout => jobs.defer(key, delay, at),
                }
                (None, rejected_repo, at)
            })
            .await?;
        match reason {
            Stop::Observed => {}
            Stop::Rejected(_) => {
                self.jobs.update_runner_metric(key, stopped_at, |runner| {
                    runner.outcome = RunnerOutcome::Rejected;
                    runner.ended_at.get_or_insert(stopped_at);
                })?;
                if let Some(repo) = rejected_repo {
                    self.jobs.update_job_metric(id, &repo, stopped_at, |job| {
                        job.completed_at.get_or_insert(stopped_at);
                        job.completion_reason
                            .get_or_insert(JobCompletionReason::PolicyRejected);
                    })?;
                }
            }
            _ => {
                self.jobs.update_runner_metric(key, stopped_at, |runner| {
                    if runner.outcome == RunnerOutcome::Active && runner.provisioned_at.is_none() {
                        runner.outcome = RunnerOutcome::FailedProvision;
                        runner.ended_at.get_or_insert(stopped_at);
                    }
                })?;
            }
        }
        if let Some((title, message, cooldown_key)) = alert {
            self.notify(title, message, Some(cooldown_key)).await
        }
        Ok(())
    }

    async fn provision(&self, job: MatchedJob, mut candidate: Candidate) -> worker::Result<()> {
        let key = (job.job_id, candidate.attempts);
        let config = &self.settings.config;
        let class = self
            .machines
            .class_for(&config.app, &candidate.class)
            .map_err(|_| "invalid GitHub route")?;
        let cap = job
            .route
            .spend_cap_cents
            .and_then(|c| MicroUsd::from_cents(c.get()))
            .unwrap_or(self.machines.run_spend_cap);
        if class.needs_raised_cap || class.billing.minimum(class.price_per_hour) > cap {
            return self.stop(key, Stop::Capacity).await;
        }
        let jit = match self.authorize(&job, candidate.attempts).await {
            Ok(jit) => jit,
            Err(reason) => return self.stop(key, reason).await,
        };
        let (registered, reg_at) = self
            .jobs
            .apply(config, false, |jobs, at| {
                (jobs.register(&job, candidate.attempts, jit.runner.id), at)
            })
            .await?;
        self.jobs.update_runner_metric(key, reg_at, |runner| {
            runner.registered_at.get_or_insert(reg_at);
            if !registered {
                runner.outcome = RunnerOutcome::CanceledIdle;
                runner.ended_at.get_or_insert(reg_at);
            }
        })?;
        if !registered {
            return Ok(());
        }
        // the payload is provider independent, and Run preflights it for each candidate
        let Ok(machine) =
            build_machine_request(config, &job, jit.encoded_jit_config, &class.provider)
        else {
            return self.stop(key, Stop::Failed).await;
        };
        loop {
            let run = &candidate.run;
            let create =
                build_run_request(config, &job, &candidate.class, candidate.attempts, now());
            let result = match self.runs.run::<Run>(run, RunAction::Create(create)).await {
                Ok(_) => {
                    self.jobs.update_runner_metric(key, now(), |runner| {
                        runner.run_created = true;
                    })?;
                    self.runs
                        .run::<Lease>(run, RunAction::CreateMachine(machine.clone()))
                        .await
                }
                Err(code) => Err(code),
            };
            let reason = match result {
                Ok(lease)
                    if matches!(lease.state, LeaseState::Provisioning | LeaseState::Running) =>
                {
                    let (committed, prov_at) = self
                        .jobs
                        .apply(config, false, |jobs, at| {
                            (jobs.mark_provisioned(key, lease.lease_id), at)
                        })
                        .await?;
                    self.jobs.update_runner_metric(key, prov_at, |runner| {
                        runner.run_created = true;
                        runner.provisioned_at.get_or_insert(prov_at);
                        if !committed && runner.outcome == RunnerOutcome::Active {
                            runner.outcome = RunnerOutcome::CanceledIdle;
                            runner.ended_at.get_or_insert(prov_at);
                        }
                    })?;
                    return Ok(());
                }
                Ok(lease)
                    if lease
                        .release
                        .as_ref()
                        .is_some_and(|release| release.out_of_stock) =>
                {
                    Stop::Stockout
                }
                Err(ErrorCode::SpendCapReached | ErrorCode::Busy | ErrorCode::Internal) => {
                    Stop::Uncertain(Duration::ZERO)
                }
                _ => Stop::Failed,
            };
            if matches!(reason, Stop::Stockout)
                && self.runs.release(run).await.is_ok()
                && let Some(((class, next_run), fallback_at)) = self
                    .jobs
                    .apply(config, false, |jobs, at| {
                        jobs.next_candidate(key).map(|next| (next, at))
                    })
                    .await?
            {
                let old_class = candidate.class.clone();
                let old_run = candidate.run.clone();
                self.jobs.update_runner_metric(key, fallback_at, |runner| {
                    if !runner
                        .stockout_attempts
                        .iter()
                        .any(|attempt| attempt.run_id == old_run)
                    {
                        runner.stockout_attempts.push(StockoutAttempt {
                            class: old_class,
                            run_id: old_run,
                        });
                    }
                    runner.class = class.clone();
                    runner.run_id = next_run.clone();
                    runner.run_created = false;
                })?;
                self.jobs
                    .update_job_metric(job.job_id, &job.repo, fallback_at, |m| {
                        m.stockout_fallbacks = m.stockout_fallbacks.saturating_add(1);
                    })?;
                candidate = Candidate {
                    class,
                    run: next_run,
                    attempts: candidate.attempts,
                };
                continue;
            }
            return self.stop(key, reason).await;
        }
    }
}
