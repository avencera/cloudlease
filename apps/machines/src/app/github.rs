//! Signed workflow job deliveries and single-use GitHub runners

mod client;
#[expect(missing_docs, reason = "worker-rs generates undocumented Wasm exports")]
mod jobs;

use crate::{GATE, GATE_OBJECT};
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
        policy::{
            CompletedWebhookDecision, MatchedJob, PolicyRejectReason, PrPolicyDecision,
            QueuedWebhookDecision, RunPolicyDecision, evaluate_completed_webhook,
            evaluate_pull_request, evaluate_queued_webhook, evaluate_workflow_run,
        },
        types::runner_name,
        webhook::{GithubWebhookEvent, WorkflowJobAction, authenticated_settings, parse_webhook},
    },
    ids::{AppName, ClassName, MachineId, RunId},
    money::MicroUsd,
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
use std::time::Duration;
use worker::{Env, Request, Response};

use super::{
    api::forward,
    settings::{self, GithubActionsSettings, internal},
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
                return match jobs::send(env, "enqueue", &Enqueue::from(&job))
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
                            self.jobs
                                .apply(config, false, |jobs, _| jobs.confirm_delete(reg, result))
                                .await?;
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
            self.jobs
                .apply(config, false, |jobs, at| {
                    jobs.reconcile_ended(key, outcome, at)
                })
                .await?;
        }
        let expired = self
            .jobs
            .apply(config, false, |jobs, at| jobs.expire_stale(at))
            .await?;
        for (id, repo) in expired.deferred {
            self.notify(
                "GitHub queue expired",
                format!("{repo} job {id} expired before pickup"),
                Some(format!("github-expired:{repo}")),
            )
            .await;
        }
        self.cleanup().await?;
        for _ in 0..MAX_PROVISIONS_PER_ALARM {
            let Some(Claim {
                job_id,
                pending,
                run_id,
            }) = self
                .jobs
                .apply(config, false, |jobs, at| jobs.claim(at))
                .await?
            else {
                break;
            };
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
                    self.jobs
                        .apply(config, false, |jobs, at| {
                            jobs.discard(key);
                            match status {
                                LiveJob::Running(a) => {
                                    jobs.in_progress(job.job_id, &job.repo, &a, at);
                                }
                                LiveJob::Completed(a) => jobs.complete(
                                    job.job_id,
                                    &job.repo,
                                    &a,
                                    at,
                                    JobCompletionReason::JobNoLongerQueued,
                                ),
                                LiveJob::Queued | LiveJob::Other => unreachable!(),
                            }
                        })
                        .await
                        .map_err(|_| Stop::Failed)?;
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
        let alert = self
            .jobs
            .apply(&self.settings.config, false, |jobs, at| {
                match reason {
                    Stop::Observed => {}
                    Stop::Rejected(reason) => {
                        worker::console_warn!("GitHub job {id} rejected: {reason:?}");
                        jobs.reject(key, at)
                    }
                    Stop::Api(ref error) | Stop::RegistrationFailed(ref error) => {
                        let detail = error.description();
                        worker::console_error!("GitHub API error for job {id}: {detail}");
                        if matches!(reason, Stop::Api(_)) {
                            jobs.discard(key)
                        }
                        jobs.defer(key, delay, at);
                        return jobs.alert_api_once(key).map(|repo| {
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
                    }
                    Stop::Retry(after) => {
                        jobs.discard(key);
                        jobs.defer(key, delay.max(after), at)
                    }
                    Stop::Uncertain(after) => jobs.defer(key, delay.max(after), at),
                    Stop::Capacity => {
                        jobs.discard(key);
                        jobs.defer(key, delay, at)
                    }
                    Stop::Failed | Stop::Stockout => jobs.defer(key, delay, at),
                }
                None
            })
            .await?;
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
        if !self
            .jobs
            .apply(config, false, |jobs, _| {
                jobs.register(&job, candidate.attempts, jit.runner.id)
            })
            .await?
        {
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
                    self.jobs
                        .apply(config, false, |jobs, _| {
                            jobs.mark_provisioned(key, lease.lease_id)
                        })
                        .await?;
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
                && let Some((class, run)) = self
                    .jobs
                    .apply(config, false, |jobs, _| jobs.next_candidate(key))
                    .await?
            {
                candidate = Candidate {
                    class,
                    run,
                    attempts: candidate.attempts,
                };
                continue;
            }
            return self.stop(key, reason).await;
        }
    }
}
