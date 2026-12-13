//! Signed workflow job deliveries and single-use GitHub runners

mod client;
#[expect(missing_docs, reason = "worker-rs generates undocumented Wasm exports")]
mod jobs;

use cloudlease_machines::{
    config::MachinesConfig,
    github::{
        auth::{EncodedJitConfig, JitConfigRequest},
        boot::{build_machine_request, build_run_request},
        jobs::{JobPhase, TrackedJob},
        policy::{
            CompletedWebhookDecision, MatchedJob, PrPolicyDecision, QueuedWebhookDecision,
            RunPolicyDecision, evaluate_completed_webhook, evaluate_pull_request,
            evaluate_queued_webhook, evaluate_workflow_run,
        },
        types::WorkflowJobId,
        webhook::{GithubWebhookEvent, WorkflowJobAction, parse_webhook, verify_webhook_signature},
    },
    ids::{ClassName, MachineId, RunId},
    time::Timestamp,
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
use jobs::{
    Admission, Claim, Completed, Deferred, Drain, Failed, Jobs, ListActive, NextCandidate,
    PolicyRejected, Provisioned, Reconcile, RetryResult,
};

fn status(code: u16, value: &str) -> worker::Result<Response> {
    json_response(code, &json!({"status":value}))
}

pub(super) async fn webhook(request: &mut Request, env: &Env) -> Result<Response, ApiError> {
    if !settings::github_configured(env) {
        return Err(ApiError::new(ErrorCode::NotFound, "no such route"));
    }
    let Ok(machines) = settings::config(env) else {
        return status(503, "unavailable").map_err(internal);
    };
    let Some(Ok(settings)) = settings::github_actions(env, &machines) else {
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
    verify_webhook_signature(
        &settings.webhook_secret,
        header("X-Hub-Signature-256")?.as_deref(),
        &raw,
    )
    .map_err(|_| ApiError::new(ErrorCode::Unauthorized, "invalid GitHub signature"))?;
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
    let pipeline = Pipeline {
        env,
        machines: &machines,
        settings: &settings,
        jobs: Jobs::remote(env).map_err(internal)?,
    };
    match payload.action {
        WorkflowJobAction::Completed => {
            if let CompletedWebhookDecision::TrackOrRelease { job_id, .. } =
                evaluate_completed_webhook(&settings.config, &payload)
            {
                pipeline.complete(job_id).await.map_err(internal)?;
                return status(200, "completed").map_err(internal);
            }
        }
        WorkflowJobAction::Queued => {
            let requires_installation = settings.credentials.requires_installation();
            if let QueuedWebhookDecision::VerifyRun(job) =
                evaluate_queued_webhook(&settings.config, &payload, requires_installation)
            {
                return pipeline.queue(job).await.map_err(internal);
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
    jobs: Jobs<'a>,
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
    hard_deadline_at: Timestamp,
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
    Retry,
    Stockout,
}
impl From<GithubClientError> for Stop {
    fn from(error: GithubClientError) -> Self {
        match error {
            GithubClientError::Transient => Self::Retry,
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

    async fn reconcile(&self) -> worker::Result<()> {
        let mut ended = Vec::new();
        for (id, run) in self.jobs.send(ListActive).await? {
            let done = match self.run::<Run>(&run, RunAction::Read).await {
                Ok(view) => {
                    view.state != RunState::Open
                        || view.machines.iter().any(|lease| {
                            matches!(lease.state, LeaseState::Released | LeaseState::Releasing)
                        })
                }
                Err(code) => code == ErrorCode::RunNotFound,
            };
            if done {
                ended.push(id)
            }
        }
        for run in self.jobs.send(Reconcile(ended)).await? {
            self.release(&run).await?;
        }
        Ok(())
    }

    async fn drain(&self) -> worker::Result<()> {
        while let Some(TrackedJob {
            job_id,
            phase: JobPhase::Provisioning {
                pending, run_id, ..
            },
        }) = self.jobs.send(Drain).await?
        {
            let Some(job) = pending.matched(job_id, &self.settings.config) else {
                self.jobs.send(PolicyRejected(job_id)).await?;
                continue;
            };
            self.provision(
                job,
                Candidate {
                    class: pending.class,
                    run: run_id,
                    attempts: pending.attempts,
                },
                true,
            )
            .await?;
        }
        Ok(())
    }

    async fn complete(&self, id: WorkflowJobId) -> worker::Result<()> {
        if let Some(run) = self.jobs.send(Completed(id)).await? {
            self.release(&run).await?;
            self.reconcile().await?;
            self.drain().await?;
        }
        Ok(())
    }

    async fn queue(&self, job: MatchedJob) -> worker::Result<Response> {
        self.reconcile().await?;
        match self.jobs.send(Claim::from(&job)).await? {
            Admission::Claimed { run_id, attempts } => {
                let class = job.route.class.clone();
                self.provision(
                    job,
                    Candidate {
                        class,
                        run: run_id,
                        attempts,
                    },
                    false,
                )
                .await
            }
            Admission::Deferred => status(202, "deferred"),
            Admission::QueueFull => status(202, "queue_full"),
            Admission::Duplicate => status(200, "duplicate"),
            Admission::Ignored => status(202, "ignored"),
        }
    }

    async fn authorize(
        &self,
        job: &MatchedJob,
        check_queued: bool,
    ) -> Result<EncodedJitConfig, Stop> {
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
        if check_queued {
            let current = client
                .get_workflow_job(&token, &job.repo, job.job_id)
                .await?;
            if current.id != job.job_id || current.status != "queued" {
                return Err(Stop::NoLongerQueued);
            }
        }
        Ok(client
            .generate_jit_config(&token, &job.repo, &JitConfigRequest::new(config, job))
            .await?
            .encoded_jit_config)
    }

    async fn stop(&self, id: WorkflowJobId, reason: Stop) -> worker::Result<Response> {
        match reason {
            Stop::Rejected => {
                self.jobs.send(PolicyRejected(id)).await?;
                status(202, "rejected")
            }
            Stop::NoLongerQueued => {
                self.jobs.send(Completed(id)).await?;
                status(200, "completed")
            }
            Stop::Failed => {
                self.jobs.send(Failed(id)).await?;
                status(202, "failed")
            }
            Stop::Retry | Stop::Stockout => {
                let seconds = if matches!(reason, Stop::Stockout) {
                    60
                } else {
                    30
                };
                match self
                    .jobs
                    .send(Deferred(id, Duration::from_secs(seconds)))
                    .await?
                {
                    RetryResult::Deferred => status(202, "deferred"),
                    RetryResult::QueueFull => status(202, "queue_full"),
                    RetryResult::Completed => status(200, "completed"),
                }
            }
        }
    }

    async fn provision(
        &self,
        job: MatchedJob,
        mut candidate: Candidate,
        check_queued: bool,
    ) -> worker::Result<Response> {
        let id = job.job_id;
        let config = &self.settings.config;
        let jit = match self.authorize(&job, check_queued).await {
            Ok(jit) => jit,
            Err(reason) => return self.stop(id, reason).await,
        };
        let class = self
            .machines
            .class_for(&config.app, &candidate.class)
            .map_err(|_| "invalid GitHub route")?;
        // the payload is provider independent, and Run preflights it for each candidate
        let Ok(machine) = build_machine_request(config, &job, jit, &class.provider) else {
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
                    if !self
                        .jobs
                        .send(Provisioned(id, lease.lease_id, lease.hard_deadline_at.0))
                        .await?
                    {
                        self.release(run).await?;
                        return status(200, "completed");
                    }
                    return status(200, "provisioned");
                }
                Ok(lease)
                    if lease
                        .release
                        .as_ref()
                        .is_some_and(|release| release.out_of_stock) =>
                {
                    Stop::Stockout
                }
                Err(ErrorCode::SpendCapReached | ErrorCode::Busy) => Stop::Retry,
                _ => Stop::Failed,
            };
            self.release(run).await?;
            if matches!(reason, Stop::Stockout)
                && let Some((class, run)) = self.jobs.send(NextCandidate(id)).await?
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
