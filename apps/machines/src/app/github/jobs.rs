//! SQLite is the sole owner of job transitions, including those made by the alarm

use super::{Pipeline, Runs, client::GithubClient};
use crate::{GITHUB_JOBS, GITHUB_JOBS_OBJECT, app::settings};
use cloudlease_core::{alarm::Alarm, time::UnixMillis};
use cloudlease_machines::github::{
    config::GithubActionsConfig,
    jobs::{
        Admission, Assignment, Cleanup, CleanupItem, GithubJobs as Coordinator, JobRecord,
        RunnerKey, RunnerRecord,
    },
    policy::MatchedJob,
    types::{
        CommitSha, GithubLogin, InstallationId, RepoSlug, RunnerLabel, WorkflowJobId, WorkflowRunId,
    },
};
use cloudlease_machines::ids::AppName;
use cloudlease_worker::{
    alarm::ObjectAlarm,
    http::{call_json, json_response},
    runtime::now,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{collections::BTreeMap, time::Duration};
use worker::{
    DurableObject, Env, Method, Request, Response, SqlStorageValue, State, durable_object,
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

pub(super) async fn send<T: DeserializeOwned>(
    env: &Env,
    path: &str,
    body: &impl Serialize,
) -> worker::Result<T> {
    let stub = env
        .durable_object(GITHUB_JOBS)?
        .get_by_name(GITHUB_JOBS_OBJECT)?;
    Ok(call_json(
        &stub,
        "GithubJobs",
        Method::Post,
        &format!("https://github/github/jobs/{path}"),
        Some(body),
    )
    .await?)
}

#[derive(Serialize, Deserialize)]
pub(super) struct Delivery {
    pub id: WorkflowJobId,
    pub repo: RepoSlug,
    pub assignment: Assignment,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Enqueue {
    job_id: WorkflowJobId,
    repo: RepoSlug,
    run_id: WorkflowRunId,
    head_sha: CommitSha,
    matched_label: RunnerLabel,
    sender: GithubLogin,
    installation_id: Option<InstallationId>,
}

impl From<&MatchedJob> for Enqueue {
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

impl Enqueue {
    fn matched(self, config: &GithubActionsConfig) -> worker::Result<MatchedJob> {
        let route = config
            .labels
            .get(&self.matched_label)
            .ok_or("missing GitHub route")?;
        Ok(MatchedJob {
            job_id: self.job_id,
            repo: self.repo,
            run_id: self.run_id,
            head_sha: self.head_sha,
            matched_label: self.matched_label,
            sender: self.sender,
            installation_id: self.installation_id,
            route: Box::new(route.clone()),
        })
    }
}

#[derive(Deserialize)]
struct Work {
    items: String,
}

impl GithubJobs {
    fn cleanup_items(&self) -> worker::Result<Vec<CleanupItem>> {
        let sql = self.state.storage().sql();
        sql.exec("CREATE TABLE IF NOT EXISTS github_cleanup (singleton INTEGER PRIMARY KEY, items TEXT NOT NULL)",None)?;
        sql.exec("CREATE TABLE IF NOT EXISTS github_owner (singleton INTEGER PRIMARY KEY, app TEXT NOT NULL)",None)?;
        let work = sql
            .exec("SELECT items FROM github_cleanup WHERE singleton=1", None)?
            .to_array::<Work>()?
            .pop();
        Ok(work
            .map(|row| serde_json::from_str(&row.items))
            .transpose()?
            .unwrap_or_default())
    }

    async fn drain_releases(&self) -> worker::Result<()> {
        let items = self.cleanup_items()?;
        let sql = self.state.storage().sql();
        let app = sql
            .exec(
                "SELECT app AS items FROM github_owner WHERE singleton=1",
                None,
            )?
            .to_array::<Work>()?
            .pop()
            .map(|row| serde_json::from_str::<AppName>(&row.items))
            .transpose()?
            .unwrap_or_else(|| AppName::parse("github-actions").unwrap());
        let runs = Runs {
            env: &self.env,
            app: &app,
        };
        for item in items {
            if let Cleanup::Release(run) = item.action
                && item.retry_at <= now()
                && runs.release(&run).await.is_ok()
            {
                // preserve work added while the run object was answering
                let mut current = self.cleanup_items()?;
                current.retain(|i| !matches!(&i.action,Cleanup::Release(id) if *id==run));
                sql.exec(
                    "UPDATE github_cleanup SET items=? WHERE singleton=1",
                    vec![SqlStorageValue::from(serde_json::to_string(&current)?)],
                )?;
            }
        }
        Ok(())
    }

    pub(super) async fn apply<T>(
        &self,
        config: &GithubActionsConfig,
        immediate: bool,
        change: impl FnOnce(&mut Coordinator<'_>, UnixMillis) -> T,
    ) -> worker::Result<T> {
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
                serde_json::from_str::<JobRecord>(&row.phase)?,
            );
        }
        let cleanup = self.cleanup_items()?;
        sql.exec("CREATE TABLE IF NOT EXISTS github_runners (runner_key TEXT PRIMARY KEY, record TEXT NOT NULL)",None)?;
        let mut runners = BTreeMap::new();
        for row in sql
            .exec(
                "SELECT runner_key AS job_id,record AS phase FROM github_runners",
                None,
            )?
            .to_array::<Row>()?
        {
            runners.insert(
                serde_json::from_str::<RunnerKey>(&row.job_id)?,
                serde_json::from_str::<RunnerRecord>(&row.phase)?,
            );
        }
        let mut jobs =
            Coordinator::restore(config, before.clone(), runners.clone(), cleanup.clone());
        let now = now();
        let result = change(&mut jobs, now);
        if immediate
            && jobs.cleanup() == cleanup
            && jobs.iter().eq(before.iter().map(|(&id, job)| (id, job)))
            && jobs.runners().eq(runners.iter().map(|(&key, r)| (key, r)))
        {
            return Ok(result);
        }
        if jobs.cleanup() != cleanup {
            sql.exec(
                "INSERT OR REPLACE INTO github_owner VALUES(1,?)",
                vec![SqlStorageValue::from(serde_json::to_string(&config.app)?)],
            )?;
            sql.exec(
                "INSERT OR REPLACE INTO github_cleanup VALUES (1,?)",
                vec![SqlStorageValue::from(serde_json::to_string(
                    jobs.cleanup(),
                )?)],
            )?;
        }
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
        for (key, runner) in jobs.runners() {
            if runners.remove(&key).as_ref() != Some(runner) {
                sql.exec(
                    "INSERT OR REPLACE INTO github_runners VALUES (?,?)",
                    vec![
                        SqlStorageValue::from(serde_json::to_string(&key)?),
                        SqlStorageValue::from(serde_json::to_string(runner)?),
                    ],
                )?;
            }
        }
        for key in runners.keys() {
            sql.exec(
                "DELETE FROM github_runners WHERE runner_key=?",
                vec![SqlStorageValue::from(serde_json::to_string(key)?)],
            )?;
        }
        let alarm = ObjectAlarm(&storage);
        match jobs.next_alarm(now) {
            Some(at) => alarm.set(if immediate { now } else { at }).await?,
            None => alarm.delete().await?,
        }
        Ok(result)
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
        let body = request.bytes().await?;
        match request.path().strip_prefix("/github/jobs/") {
            Some("enqueue") => {
                let job = serde_json::from_slice::<Enqueue>(&body)?.matched(&config)?;
                let result: Admission = self
                    .apply(&config, true, |jobs, now| jobs.enqueue(&job, now))
                    .await?;
                json_response(200, &result)
            }
            Some(path @ ("completed" | "in-progress")) => {
                let Delivery {
                    id,
                    repo,
                    assignment,
                } = serde_json::from_slice(&body)?;
                let tracked = self
                    .apply(&config, true, |jobs, now| {
                        if path == "completed" {
                            jobs.mark_completed(id, &repo, &assignment, now);
                            true
                        } else {
                            jobs.in_progress(id, &repo, &assignment, now)
                        }
                    })
                    .await?;
                if path == "completed" {
                    json_response(200, &())
                } else {
                    json_response(200, &tracked)
                }
            }
            _ => Response::error("Not found", 404),
        }
    }
    async fn alarm(&self) -> worker::Result<Response> {
        let Ok(machines) = settings::config(&self.env) else {
            worker::console_error!("GitHub alarm: invalid machine settings");
            ObjectAlarm(&self.state.storage())
                .set(now().saturating_add(Duration::from_secs(60)))
                .await?;
            return Response::empty();
        };
        let Some(Ok(settings)) = settings::github_actions(&self.env, &machines) else {
            worker::console_error!("GitHub alarm: runner settings unavailable");
            self.drain_releases().await?;
            ObjectAlarm(&self.state.storage())
                .set(now().saturating_add(Duration::from_secs(60)))
                .await?;
            return Response::empty();
        };
        let pipeline = Pipeline {
            client: GithubClient::new(&settings.api_base),
            runs: Runs {
                env: &self.env,
                app: &settings.config.app,
            },
            env: &self.env,
            machines: &machines,
            settings: &settings,
            jobs: self,
        };
        pipeline.alarm().await?;
        Response::empty()
    }
}
