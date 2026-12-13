//! SQLite is the sole owner of job transitions, including those made by the alarm

use super::Pipeline;
use crate::{GITHUB_JOBS, GITHUB_JOBS_OBJECT, app::settings};
use cloudlease_core::{alarm::Alarm, time::UnixMillis};
use cloudlease_machines::{
    github::{
        config::GithubActionsConfig,
        jobs::{
            ClaimResult, GithubJobs as Coordinator, JobCompletionReason, JobPhase, ProvisionResult,
            TrackedJob,
        },
        policy::MatchedJob,
        types::{
            CommitSha, GithubLogin, InstallationId, RepoSlug, RunnerLabel, WorkflowJobId,
            WorkflowRunId,
        },
    },
    ids::{ClassName, MachineId, RunId},
};
use cloudlease_worker::{
    alarm::ObjectAlarm,
    http::{call_json, json_response},
    runtime::now,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{collections::BTreeMap, time::Duration};
use worker::{
    DurableObject, Env, Method, Request, Response, SqlStorageValue, State, Stub, durable_object,
};

/// Global admission and retry coordinator for ephemeral runners
#[durable_object(alarm)]
pub struct GithubJobs {
    state: State,
    env: Env,
}

#[derive(Deserialize)]
struct Row {
    job_id: String,
    phase: String,
}

pub(super) enum Jobs<'a> {
    Remote(Stub),
    Local(&'a GithubJobs, &'a GithubActionsConfig),
}

impl Jobs<'_> {
    pub fn remote(env: &Env) -> worker::Result<Self> {
        Ok(Self::Remote(
            env.durable_object(GITHUB_JOBS)?
                .get_by_name(GITHUB_JOBS_OBJECT)?,
        ))
    }

    pub async fn send<C: Command>(&self, cmd: C) -> worker::Result<C::Output> {
        match self {
            Self::Local(object, config) => object.apply(config, cmd).await,
            Self::Remote(stub) => Ok(call_json(
                stub,
                "GithubJobs",
                Method::Post,
                &format!("https://github/github/jobs/{}", C::PATH),
                Some(&cmd),
            )
            .await?),
        }
    }
}

pub(super) trait Command: Serialize + DeserializeOwned {
    const PATH: &'static str;
    type Output: Serialize + DeserializeOwned;
    fn apply(
        self,
        jobs: &mut Coordinator<'_>,
        config: &GithubActionsConfig,
        now: UnixMillis,
    ) -> Self::Output;
}

#[derive(Serialize, Deserialize)]
pub(super) struct Claim {
    job_id: WorkflowJobId,
    repo: RepoSlug,
    run_id: WorkflowRunId,
    head_sha: CommitSha,
    matched_label: RunnerLabel,
    sender: GithubLogin,
    installation_id: Option<InstallationId>,
}

impl From<&MatchedJob> for Claim {
    fn from(job: &MatchedJob) -> Self {
        Self {
            job_id: job.job_id,
            repo: job.repo.clone(),
            run_id: job.run_id,
            head_sha: job.head_sha.clone(),
            matched_label: job.matched_label.clone(),
            sender: job.sender.clone(),
            installation_id: job.installation_id,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) enum Admission {
    Claimed { run_id: RunId, attempts: u16 },
    Duplicate,
    Deferred,
    QueueFull,
    Ignored,
}
impl Command for Claim {
    const PATH: &'static str = "claim";
    type Output = Admission;
    fn apply(
        self,
        jobs: &mut Coordinator<'_>,
        config: &GithubActionsConfig,
        now: UnixMillis,
    ) -> Admission {
        let Some(route) = config.labels.get(&self.matched_label) else {
            return Admission::Ignored;
        };
        let job = MatchedJob {
            job_id: self.job_id,
            repo: self.repo,
            run_id: self.run_id,
            head_sha: self.head_sha,
            matched_label: self.matched_label,
            sender: self.sender,
            installation_id: self.installation_id,
            route: Box::new(route.clone()),
        };
        match jobs.claim_or_defer(&job, now) {
            ClaimResult::Claimed { run_id, attempts } => Admission::Claimed { run_id, attempts },
            ClaimResult::AlreadyCompleted | ClaimResult::Duplicate => Admission::Duplicate,
            ClaimResult::Deferred => Admission::Deferred,
            ClaimResult::QueueFull => Admission::QueueFull,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct NextCandidate(pub WorkflowJobId);
impl Command for NextCandidate {
    const PATH: &'static str = "next-candidate";
    type Output = Option<(ClassName, RunId)>;
    fn apply(
        self,
        jobs: &mut Coordinator<'_>,
        _: &GithubActionsConfig,
        _: UnixMillis,
    ) -> Self::Output {
        jobs.next_candidate(self.0)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Provisioned(pub WorkflowJobId, pub MachineId, pub UnixMillis);
impl Command for Provisioned {
    const PATH: &'static str = "provisioned";
    type Output = bool;
    fn apply(self, jobs: &mut Coordinator<'_>, _: &GithubActionsConfig, now: UnixMillis) -> bool {
        matches!(
            jobs.mark_provisioned(self.0, self.1, self.2, now),
            ProvisionResult::Active
        )
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Completed(pub WorkflowJobId);
impl Command for Completed {
    const PATH: &'static str = "completed";
    type Output = Option<RunId>;
    fn apply(
        self,
        jobs: &mut Coordinator<'_>,
        _: &GithubActionsConfig,
        now: UnixMillis,
    ) -> Self::Output {
        jobs.mark_completed(self.0, now)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct PolicyRejected(pub WorkflowJobId);
impl Command for PolicyRejected {
    const PATH: &'static str = "policy-rejected";
    type Output = ();
    fn apply(self, jobs: &mut Coordinator<'_>, _: &GithubActionsConfig, now: UnixMillis) {
        jobs.mark_policy_rejected(self.0, now)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Failed(pub WorkflowJobId);
impl Command for Failed {
    const PATH: &'static str = "provision-failed";
    type Output = ();
    fn apply(self, jobs: &mut Coordinator<'_>, _: &GithubActionsConfig, now: UnixMillis) {
        jobs.mark_provision_failed(self.0, now)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Deferred(pub WorkflowJobId, pub Duration);
#[derive(Serialize, Deserialize)]
pub(super) enum RetryResult {
    Deferred,
    QueueFull,
    Completed,
}
impl Command for Deferred {
    const PATH: &'static str = "provision-deferred";
    type Output = RetryResult;
    fn apply(
        self,
        jobs: &mut Coordinator<'_>,
        _: &GithubActionsConfig,
        now: UnixMillis,
    ) -> RetryResult {
        jobs.mark_provision_deferred(self.0, self.1, now);
        match jobs.get(self.0) {
            Some(JobPhase::Deferred { .. }) => RetryResult::Deferred,
            Some(JobPhase::Completed {
                reason: JobCompletionReason::QueueFull,
                ..
            }) => RetryResult::QueueFull,
            _ => RetryResult::Completed,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct ListActive;
impl Command for ListActive {
    const PATH: &'static str = "list-active";
    type Output = Vec<(WorkflowJobId, RunId)>;
    fn apply(
        self,
        jobs: &mut Coordinator<'_>,
        _: &GithubActionsConfig,
        _: UnixMillis,
    ) -> Self::Output {
        jobs.iter()
            .filter_map(|(id, p)| match p {
                JobPhase::Active { run_id, .. } => Some((id, run_id.clone())),
                _ => None,
            })
            .collect()
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Reconcile(pub Vec<WorkflowJobId>);
impl Command for Reconcile {
    const PATH: &'static str = "reconcile-step";
    type Output = Vec<RunId>;
    fn apply(
        self,
        jobs: &mut Coordinator<'_>,
        _: &GithubActionsConfig,
        now: UnixMillis,
    ) -> Self::Output {
        for id in self.0 {
            jobs.reconcile_active(id, true, now);
        }
        jobs.expire_stale(now)
            .provisioning
            .into_iter()
            .map(|(_, run)| run)
            .collect()
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Drain;
impl Command for Drain {
    const PATH: &'static str = "drain";
    type Output = Option<TrackedJob>;
    fn apply(
        self,
        jobs: &mut Coordinator<'_>,
        _: &GithubActionsConfig,
        now: UnixMillis,
    ) -> Self::Output {
        jobs.next_deferred_to_claim(now)
    }
}

impl GithubJobs {
    async fn apply<C: Command>(
        &self,
        config: &GithubActionsConfig,
        cmd: C,
    ) -> worker::Result<C::Output> {
        let storage = self.state.storage();
        let sql = storage.sql();
        sql.exec(
            "CREATE TABLE IF NOT EXISTS github_jobs (job_id TEXT PRIMARY KEY, phase TEXT NOT NULL)",
            None,
        )?;
        let mut before = BTreeMap::new();
        for row in sql
            .exec("SELECT job_id,phase FROM github_jobs", None)?
            .to_array::<Row>()?
        {
            before.insert(
                serde_json::from_str::<WorkflowJobId>(&row.job_id)?,
                serde_json::from_str::<JobPhase>(&row.phase)?,
            );
        }
        let mut jobs = Coordinator::restore(
            config,
            before.iter().map(|(&job_id, phase)| TrackedJob {
                job_id,
                phase: phase.clone(),
            }),
        );
        let now = now();
        let result = cmd.apply(&mut jobs, config, now);
        // synchronous SQLite writes share one implicit transaction before the first await
        for (id, phase) in jobs.iter() {
            if before.remove(&id).as_ref() != Some(phase) {
                sql.exec(
                    "INSERT OR REPLACE INTO github_jobs(job_id,phase) VALUES (?,?)",
                    vec![
                        SqlStorageValue::from(id.to_string()),
                        SqlStorageValue::from(serde_json::to_string(phase)?),
                    ],
                )?;
            }
        }
        for id in before.keys() {
            sql.exec(
                "DELETE FROM github_jobs WHERE job_id=?",
                vec![SqlStorageValue::from(id.to_string())],
            )?;
        }
        let alarm = ObjectAlarm(&storage);
        match jobs.next_alarm(now) {
            Some(at) => {
                // a runner can release its own lease well before the hard deadline
                let waiting = jobs
                    .iter()
                    .any(|(_, p)| matches!(p, JobPhase::Deferred { .. }));
                let at = if waiting {
                    at.min(now.saturating_add(Duration::from_secs(30)))
                } else {
                    at
                };
                alarm
                    .set(at.max(now.saturating_add(Duration::from_secs(1))))
                    .await?;
            }
            None => alarm.delete().await?,
        }
        Ok(result)
    }

    async fn dispatch<C: Command>(
        &self,
        config: &GithubActionsConfig,
        request: &mut Request,
    ) -> worker::Result<Response> {
        let command = serde_json::from_slice::<C>(&request.bytes().await?)?;
        json_response(200, &self.apply(config, command).await?)
    }
}

impl DurableObject for GithubJobs {
    fn new(state: State, env: Env) -> Self {
        Self { state, env }
    }
    async fn fetch(&self, mut request: Request) -> worker::Result<Response> {
        let machines = settings::config(&self.env).map_err(|_| "invalid machine settings")?;
        let config = settings::github_policy(&self.env, &machines)?;
        if request.method() != Method::Post {
            return Response::error("Not found", 404);
        }
        match request.path().strip_prefix("/github/jobs/") {
            Some(Claim::PATH) => self.dispatch::<Claim>(&config, &mut request).await,
            Some(NextCandidate::PATH) => {
                self.dispatch::<NextCandidate>(&config, &mut request).await
            }
            Some(Provisioned::PATH) => self.dispatch::<Provisioned>(&config, &mut request).await,
            Some(PolicyRejected::PATH) => {
                self.dispatch::<PolicyRejected>(&config, &mut request).await
            }
            Some(Failed::PATH) => self.dispatch::<Failed>(&config, &mut request).await,
            Some(Deferred::PATH) => self.dispatch::<Deferred>(&config, &mut request).await,
            Some(Completed::PATH) => self.dispatch::<Completed>(&config, &mut request).await,
            Some(ListActive::PATH) => self.dispatch::<ListActive>(&config, &mut request).await,
            Some(Reconcile::PATH) => self.dispatch::<Reconcile>(&config, &mut request).await,
            Some(Drain::PATH) => self.dispatch::<Drain>(&config, &mut request).await,
            _ => Response::error("Not found", 404),
        }
    }
    async fn alarm(&self) -> worker::Result<Response> {
        let Ok(machines) = settings::config(&self.env) else {
            worker::console_error!("GitHub alarm: invalid machine settings");
            return Response::empty();
        };
        let Some(Ok(settings)) = settings::github_actions(&self.env, &machines) else {
            worker::console_error!("GitHub alarm: runner settings unavailable");
            return Response::empty();
        };
        let pipeline = Pipeline {
            env: &self.env,
            machines: &machines,
            settings: &settings,
            jobs: Jobs::Local(self, &settings.config),
        };
        pipeline.reconcile().await?;
        pipeline.drain().await?;
        Response::empty()
    }
}
