//! Signed workflow job deliveries and single-use GitHub runners

mod client;
#[expect(missing_docs, reason = "worker-rs generates undocumented Wasm exports")]
mod jobs;

use cloudlease_machines::{
    config::MachinesConfig,
    github::{
        auth::{JitConfigRequest, JitConfigResponse},
        boot::{build_machine_request, build_run_request},
        jobs::{Admission, Assignment, Cleanup, Deletion, JobPhase, Registration, TrackedJob},
        policy::{
            CompletedWebhookDecision, MatchedJob, PrPolicyDecision, QueuedWebhookDecision,
            RunPolicyDecision, evaluate_completed_webhook, evaluate_pull_request,
            evaluate_queued_webhook, evaluate_workflow_run,
        },
        types::WorkflowJobId,
        webhook::{GithubWebhookEvent, WorkflowJobAction, authenticated_settings, parse_webhook},
    },
    ids::{ClassName, MachineId, RunId},
    wire::{
        ApiError, Caller, ErrorCode, LeaseState, ReleaseRunRequest, RunAction, RunCall,
        RunReleaseReason, RunState,
    },
};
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
        WorkflowJobAction::InProgress
            if settings.config.allowed_repos.contains(&delivery.repo)
                && matches!(delivery.assignment, Assignment::Managed(..)) =>
        {
            jobs::send::<()>(env, "in-progress", &delivery)
                .await
                .map_err(internal)?;
            return status(200, "assigned").map_err(internal);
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

struct Pipeline<'a> {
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
    Rejected,
    NoLongerQueued,
    Failed,
    Retry(Duration),
    Stockout,
}
impl From<GithubClientError> for Stop {
    fn from(error: GithubClientError) -> Self {
        match error {
            GithubClientError::Transient(delay) => Self::Retry(delay),
            GithubClientError::Permanent => Self::Failed,
        }
    }
}

struct Candidate {
    class: ClassName,
    run: RunId,
    attempts: u16,
}

impl Pipeline<'_> {
    async fn run<T: DeserializeOwned>(
        &self,
        id: &RunId,
        action: RunAction,
    ) -> Result<T, ErrorCode> {
        let call = RunCall {
            run: id.clone(),
            caller: Caller::Client(self.settings.config.app.clone()),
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

    async fn release(&self, id: &RunId) -> worker::Result<()> {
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
            Err(_) => Err("GitHub run release failed".into()),
        }
    }

    async fn delete(&self, registration: &Registration) -> Result<Deletion, GithubClientError> {
        let client = GithubClient(&self.settings.api_base);
        let token = client
            .resolve_token(
                &self.settings.credentials,
                &registration.repo,
                registration.installation_id,
                now(),
            )
            .await?;
        client
            .delete_runner(&token, &registration.repo, registration.id)
            .await
    }

    async fn cleanup(&self, failed: &mut Vec<Cleanup>) -> worker::Result<()> {
        let config = &self.settings.config;
        loop {
            let work = self
                .jobs
                .apply(config, false, |jobs, at| {
                    jobs.cleanup()
                        .iter()
                        .filter(|item| item.retry_at() <= at && !failed.contains(item))
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .await?;
            if work.is_empty() {
                break;
            }
            for item in work {
                match &item {
                    Cleanup::Release(run) => {
                        if self.release(run).await.is_err() {
                            failed.push(item);
                            continue;
                        }
                        self.jobs
                            .apply(config, false, |jobs, _| jobs.confirm_release(run))
                            .await?;
                    }
                    Cleanup::Unregister(reg) | Cleanup::CheckIdle(_, _, reg) => {
                        let result = match self.delete(reg).await {
                            Ok(result) => result,
                            Err(GithubClientError::Transient(delay)) => {
                                self.jobs
                                    .apply(config, false, |jobs, at| {
                                        jobs.defer_delete(reg, at.saturating_add(delay))
                                    })
                                    .await?;
                                continue;
                            }
                            Err(GithubClientError::Permanent) => {
                                failed.push(item);
                                continue;
                            }
                        };
                        self.jobs
                            .apply(config, false, |jobs, _| jobs.confirm_delete(reg, result))
                            .await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn alarm(&self) -> worker::Result<()> {
        let config = &self.settings.config;
        let mut failed = Vec::new();
        self.cleanup(&mut failed).await?;
        let active = self
            .jobs
            .apply(config, false, |jobs, _| {
                jobs.runners()
                    .map(|(id, r)| {
                        (
                            id,
                            r.clone(),
                            matches!(jobs.get(id), Some(JobPhase::Active { .. })),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .await?;
        for (id, runner, waiting) in active {
            if runner.recheck_at > now() {
                continue;
            }
            let run = &runner.run_id;
            let ended = match self.run::<Run>(run, RunAction::Read).await {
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
            let pending = &runner.pending;
            let queued = if waiting && !runner.assigned && now() < pending.expires_at {
                let client = GithubClient(&self.settings.api_base);
                let current = async {
                    let token = client
                        .resolve_token(
                            &self.settings.credentials,
                            &pending.repo,
                            pending.installation_id,
                            now(),
                        )
                        .await?;
                    client.get_workflow_job(&token, &pending.repo, id).await
                }
                .await;
                match current {
                    Ok(job) => job.is_queued(id),
                    Err(GithubClientError::Transient(delay)) => {
                        self.jobs
                            .apply(config, false, |jobs, at| {
                                jobs.defer_recheck(id, run, at.saturating_add(delay))
                            })
                            .await?;
                        continue;
                    }
                    Err(GithubClientError::Permanent) => false,
                }
            } else {
                false
            };
            self.jobs
                .apply(config, false, |jobs, at| {
                    jobs.reconcile_ended(id, run, queued, at)
                })
                .await?;
        }
        self.jobs
            .apply(config, false, |jobs, at| jobs.expire_stale(at))
            .await?;
        self.cleanup(&mut failed).await?;
        while let Some(TrackedJob {
            job_id,
            phase: JobPhase::Provisioning {
                pending, run_id, ..
            },
        }) = self
            .jobs
            .apply(config, false, |jobs, at| jobs.next_deferred_to_claim(at))
            .await?
        {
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
                self.stop(job_id, Stop::Rejected).await?;
            }
            self.cleanup(&mut failed).await?;
        }
        Ok(())
    }

    async fn authorize(&self, job: &MatchedJob, attempt: u16) -> Result<JitConfigResponse, Stop> {
        let client = GithubClient(&self.settings.api_base);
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
        if run.triggering_actor.is_none() {
            return Err(Stop::Rejected);
        }
        match evaluate_workflow_run(config, job, &run) {
            RunPolicyDecision::Reject(_) => return Err(Stop::Rejected),
            RunPolicyDecision::NeedsPullRequestCheck { pr_number } => {
                let pr = client
                    .get_pull_request(&token, &job.repo, pr_number)
                    .await?;
                if pr.number != pr_number
                    || evaluate_pull_request(config, job, &pr) != PrPolicyDecision::Allow
                {
                    return Err(Stop::Rejected);
                }
            }
            RunPolicyDecision::Allow => {}
        }
        {
            let current = client
                .get_workflow_job(&token, &job.repo, job.job_id)
                .await?;
            if !current.is_queued(job.job_id) {
                return Err(Stop::NoLongerQueued);
            }
        }
        client
            .generate_jit_config(
                &token,
                &job.repo,
                &JitConfigRequest::new(config, job, attempt),
            )
            .await
            .map_err(Into::into)
    }

    async fn stop(&self, id: WorkflowJobId, reason: Stop) -> worker::Result<()> {
        self.jobs
            .apply(&self.settings.config, false, |jobs, at| match reason {
                Stop::Rejected | Stop::NoLongerQueued => jobs.mark_policy_rejected(id, at),
                Stop::Failed => jobs.mark_provision_failed(id, at),
                Stop::Retry(delay) => jobs.mark_provision_deferred(id, delay, at),
                Stop::Stockout => jobs.mark_provision_deferred(id, Duration::from_secs(60), at),
            })
            .await
    }

    async fn provision(&self, job: MatchedJob, mut candidate: Candidate) -> worker::Result<()> {
        let id = job.job_id;
        let config = &self.settings.config;
        let jit = match self.authorize(&job, candidate.attempts).await {
            Ok(jit) => jit,
            Err(reason) => return self.stop(id, reason).await,
        };
        if !self
            .jobs
            .apply(config, false, |jobs, _| {
                jobs.register(&job, &candidate.run, jit.runner.id)
            })
            .await?
        {
            return Ok(());
        }
        let class = self
            .machines
            .class_for(&config.app, &candidate.class)
            .map_err(|_| "invalid GitHub route")?;
        // the payload is provider independent, and Run preflights it for each candidate
        let Ok(machine) =
            build_machine_request(config, &job, jit.encoded_jit_config, &class.provider)
        else {
            return self.stop(id, Stop::Failed).await;
        };
        loop {
            let run = &candidate.run;
            let create =
                build_run_request(config, &job, &candidate.class, candidate.attempts, now());
            let result = match self.run::<Run>(run, RunAction::Create(create)).await {
                Ok(_) => {
                    self.run::<Lease>(run, RunAction::CreateMachine(machine.clone()))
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
                            jobs.mark_provisioned(id, lease.lease_id)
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
                    Stop::Retry(Duration::from_secs(30))
                }
                _ => Stop::Failed,
            };
            if matches!(reason, Stop::Stockout)
                && self.release(run).await.is_ok()
                && let Some((class, run)) = self
                    .jobs
                    .apply(config, false, |jobs, _| jobs.next_candidate(id))
                    .await?
            {
                candidate = Candidate {
                    class,
                    run,
                    attempts: candidate.attempts,
                };
                continue;
            }
            return self.stop(id, reason).await;
        }
    }
}
