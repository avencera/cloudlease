//! SQLite is the sole owner of job transitions, including those made by the alarm

use super::{Pipeline, Runs, client::GithubClient};
use crate::{GITHUB_JOBS, GITHUB_JOBS_OBJECT, app::settings};
use cloudlease_core::{alarm::Alarm, time::UnixMillis};
use cloudlease_machines::github::{
    config::GithubActionsConfig,
    jobs::{
        Admission, Assignment, Cleanup, CleanupItem, GithubJobs as Coordinator,
        JobCompletionReason, JobRecord, RunnerKey, RunnerRecord,
    },
    metrics::{
        CacheStepSummary, JobConclusion, JobMetric, METRICS_RETENTION, MetricsSnapshot,
        MetricsSnapshotRequest, RunnerMetric, RunnerOutcome,
    },
    policy::MatchedJob,
    types::{
        CommitSha, GithubLogin, InstallationId, RepoSlug, RunnerLabel, WorkflowJobId, WorkflowRunId,
    },
};
use cloudlease_machines::{ids::AppName, time::Timestamp};
use cloudlease_worker::{
    alarm::ObjectAlarm,
    http::{call_json, json_response},
    runtime::now,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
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
    #[serde(default)]
    pub workflow_run_id: Option<WorkflowRunId>,
    #[serde(default)]
    pub conclusion: Option<JobConclusion>,
    #[serde(default)]
    pub github_created_at: Option<Timestamp>,
    #[serde(default)]
    pub github_started_at: Option<Timestamp>,
    #[serde(default)]
    pub github_completed_at: Option<Timestamp>,
    #[serde(default)]
    pub cache: Option<CacheStepSummary>,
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
    #[serde(default)]
    github_created_at: Option<Timestamp>,
}

impl Enqueue {
    pub(super) fn from_matched(job: &MatchedJob, github_created_at: Option<Timestamp>) -> Self {
        Self {
            job_id: job.job_id,
            repo: job.repo.clone(),
            run_id: job.run_id,
            head_sha: job.head_sha.clone(),
            matched_label: job.matched_label.clone(),
            sender: job.sender.clone(),
            installation_id: job.installation_id,
            github_created_at,
        }
    }

    fn matched(
        self,
        config: &GithubActionsConfig,
    ) -> worker::Result<(MatchedJob, Option<Timestamp>)> {
        let route = config
            .labels
            .get(&self.matched_label)
            .ok_or("missing GitHub route")?;
        Ok((
            MatchedJob {
                job_id: self.job_id,
                repo: self.repo,
                run_id: self.run_id,
                head_sha: self.head_sha,
                matched_label: self.matched_label,
                sender: self.sender,
                installation_id: self.installation_id,
                route: Box::new(route.clone()),
            },
            self.github_created_at,
        ))
    }
}

#[derive(Deserialize)]
struct MetricRow {
    record: String,
}

#[derive(Deserialize)]
struct Work {
    items: String,
}

impl GithubJobs {
    fn ensure_metrics_tables(&self) -> worker::Result<()> {
        let sql = self.state.storage().sql();
        sql.exec(
            "CREATE TABLE IF NOT EXISTS github_job_metrics (job_id TEXT PRIMARY KEY, updated_at INTEGER NOT NULL, active INTEGER NOT NULL, record TEXT NOT NULL)",
            None,
        )?;
        sql.exec(
            "CREATE TABLE IF NOT EXISTS github_runner_metrics (runner_key TEXT PRIMARY KEY, updated_at INTEGER NOT NULL, active INTEGER NOT NULL, record TEXT NOT NULL)",
            None,
        )?;
        Ok(())
    }

    pub(super) fn job_metric_exists(&self, job_id: WorkflowJobId) -> worker::Result<bool> {
        self.ensure_metrics_tables()?;
        let sql = self.state.storage().sql();
        let rows = sql
            .exec(
                "SELECT record FROM github_job_metrics WHERE job_id=?",
                vec![SqlStorageValue::from(job_id.to_string())],
            )?
            .to_array::<MetricRow>()?;
        Ok(!rows.is_empty())
    }

    pub(super) fn update_job_metric(
        &self,
        job_id: WorkflowJobId,
        repo: &RepoSlug,
        at: UnixMillis,
        update: impl FnOnce(&mut JobMetric),
    ) -> worker::Result<()> {
        self.ensure_metrics_tables()?;
        let sql = self.state.storage().sql();
        let mut metric = sql
            .exec(
                "SELECT record FROM github_job_metrics WHERE job_id=?",
                vec![SqlStorageValue::from(job_id.to_string())],
            )?
            .to_array::<MetricRow>()?
            .pop()
            .map(|row| serde_json::from_str::<JobMetric>(&row.record))
            .transpose()?
            .unwrap_or_else(|| JobMetric {
                job_id,
                repo: repo.clone(),
                workflow_run_id: None,
                label: None,
                initial_class: None,
                queued_at: None,
                github_created_at: None,
                first_claimed_at: None,
                started_at: None,
                github_started_at: None,
                completed_at: None,
                github_completed_at: None,
                conclusion: None,
                completion_reason: None,
                assigned_runner: None,
                attempts: 0,
                stockout_fallbacks: 0,
                requeued_after_loss: 0,
                cache: None,
                updated_at: at,
            });
        update(&mut metric);
        metric.updated_at = at;
        let active = i64::from(!metric.is_terminal());
        sql.exec(
            "INSERT OR REPLACE INTO github_job_metrics(job_id, updated_at, active, record) VALUES (?,?,?,?)",
            vec![
                SqlStorageValue::from(job_id.to_string()),
                SqlStorageValue::from(i64::try_from(at.as_millis()).unwrap_or(i64::MAX)),
                SqlStorageValue::from(active),
                SqlStorageValue::from(serde_json::to_string(&metric)?),
            ],
        )?;
        Ok(())
    }

    pub(super) fn close_existing_job_metric(
        &self,
        job_id: WorkflowJobId,
        at: UnixMillis,
        reason: JobCompletionReason,
    ) -> worker::Result<()> {
        self.ensure_metrics_tables()?;
        let sql = self.state.storage().sql();
        let Some(row) = sql
            .exec(
                "SELECT record FROM github_job_metrics WHERE job_id=?",
                vec![SqlStorageValue::from(job_id.to_string())],
            )?
            .to_array::<MetricRow>()?
            .pop()
        else {
            return Ok(());
        };
        let mut metric: JobMetric = serde_json::from_str(&row.record)?;
        metric.completed_at.get_or_insert(at);
        metric.completion_reason.get_or_insert(reason);
        metric.updated_at = at;
        sql.exec(
            "INSERT OR REPLACE INTO github_job_metrics(job_id, updated_at, active, record) VALUES (?,?,?,?)",
            vec![
                SqlStorageValue::from(job_id.to_string()),
                SqlStorageValue::from(i64::try_from(at.as_millis()).unwrap_or(i64::MAX)),
                SqlStorageValue::from(0i64),
                SqlStorageValue::from(serde_json::to_string(&metric)?),
            ],
        )?;
        Ok(())
    }

    pub(super) fn upsert_runner_metric(&self, metric: &RunnerMetric) -> worker::Result<()> {
        self.ensure_metrics_tables()?;
        let sql = self.state.storage().sql();
        let active = i64::from(metric.outcome == RunnerOutcome::Active);
        sql.exec(
            "INSERT OR REPLACE INTO github_runner_metrics(runner_key, updated_at, active, record) VALUES (?,?,?,?)",
            vec![
                SqlStorageValue::from(serde_json::to_string(&metric.key)?),
                SqlStorageValue::from(
                    i64::try_from(metric.updated_at.as_millis()).unwrap_or(i64::MAX),
                ),
                SqlStorageValue::from(active),
                SqlStorageValue::from(serde_json::to_string(metric)?),
            ],
        )?;
        Ok(())
    }

    pub(super) fn update_runner_metric(
        &self,
        key: RunnerKey,
        at: UnixMillis,
        update: impl FnOnce(&mut RunnerMetric),
    ) -> worker::Result<()> {
        self.ensure_metrics_tables()?;
        let sql = self.state.storage().sql();
        let encoded_key = serde_json::to_string(&key)?;
        let Some(row) = sql
            .exec(
                "SELECT record FROM github_runner_metrics WHERE runner_key=?",
                vec![SqlStorageValue::from(encoded_key.clone())],
            )?
            .to_array::<MetricRow>()?
            .pop()
        else {
            return Ok(());
        };
        let mut metric: RunnerMetric = serde_json::from_str(&row.record)?;
        update(&mut metric);
        metric.updated_at = at;
        let active = i64::from(metric.outcome == RunnerOutcome::Active);
        sql.exec(
            "INSERT OR REPLACE INTO github_runner_metrics(runner_key, updated_at, active, record) VALUES (?,?,?,?)",
            vec![
                SqlStorageValue::from(encoded_key),
                SqlStorageValue::from(i64::try_from(at.as_millis()).unwrap_or(i64::MAX)),
                SqlStorageValue::from(active),
                SqlStorageValue::from(serde_json::to_string(&metric)?),
            ],
        )?;
        Ok(())
    }

    pub(super) fn prune_metrics(&self, at: UnixMillis) -> worker::Result<()> {
        self.ensure_metrics_tables()?;
        let retention_ms = u64::try_from(METRICS_RETENTION.as_millis()).unwrap_or(u64::MAX);
        let cutoff = at.as_millis().saturating_sub(retention_ms);
        let cutoff_i64 = i64::try_from(cutoff).unwrap_or(i64::MAX);
        let sql = self.state.storage().sql();
        sql.exec(
            "DELETE FROM github_job_metrics WHERE active = 0 AND updated_at < ?",
            vec![SqlStorageValue::from(cutoff_i64)],
        )?;
        sql.exec(
            "DELETE FROM github_runner_metrics WHERE active = 0 AND updated_at < ?",
            vec![SqlStorageValue::from(cutoff_i64)],
        )?;
        Ok(())
    }

    fn read_metrics(&self, req: &MetricsSnapshotRequest) -> worker::Result<MetricsSnapshot> {
        self.ensure_metrics_tables()?;
        let sql = self.state.storage().sql();
        let since_i64 = i64::try_from(req.since.as_millis()).unwrap_or(i64::MAX);
        let wanted_runs: BTreeSet<_> = req.run_ids.iter().collect();

        let mut runners = Vec::new();
        let mut seen_runners = BTreeSet::new();
        let mut linked_job_ids = BTreeSet::new();
        for row in sql
            .exec(
                "SELECT record FROM github_runner_metrics WHERE active = 1 OR updated_at >= ?",
                vec![SqlStorageValue::from(since_i64)],
            )?
            .to_array::<MetricRow>()?
        {
            let metric: RunnerMetric = serde_json::from_str(&row.record)?;
            if req.repo.as_ref().is_none_or(|repo| &metric.repo == repo)
                && seen_runners.insert(metric.key)
            {
                linked_job_ids.insert(metric.key.0);
                if let Some(job_id) = metric.assigned_job_id {
                    linked_job_ids.insert(job_id);
                }
                runners.push(metric);
            }
        }
        // also include ended runners whose VM teardown overlapped the window
        if !wanted_runs.is_empty() {
            for row in sql
                .exec(
                    "SELECT record FROM github_runner_metrics WHERE active = 0 AND updated_at < ?",
                    vec![SqlStorageValue::from(since_i64)],
                )?
                .to_array::<MetricRow>()?
            {
                let metric: RunnerMetric = serde_json::from_str(&row.record)?;
                let matches_run = wanted_runs.contains(&metric.run_id)
                    || metric
                        .stockout_attempts
                        .iter()
                        .any(|attempt| wanted_runs.contains(&attempt.run_id));
                if matches_run
                    && req.repo.as_ref().is_none_or(|repo| &metric.repo == repo)
                    && seen_runners.insert(metric.key)
                {
                    linked_job_ids.insert(metric.key.0);
                    if let Some(job_id) = metric.assigned_job_id {
                        linked_job_ids.insert(job_id);
                    }
                    runners.push(metric);
                }
            }
        }

        let mut jobs = Vec::new();
        let mut seen_jobs = BTreeSet::new();
        for row in sql
            .exec(
                "SELECT record FROM github_job_metrics WHERE active = 1 OR updated_at >= ?",
                vec![SqlStorageValue::from(since_i64)],
            )?
            .to_array::<MetricRow>()?
        {
            let metric: JobMetric = serde_json::from_str(&row.record)?;
            if req.repo.as_ref().is_none_or(|repo| &metric.repo == repo)
                && seen_jobs.insert(metric.job_id)
            {
                jobs.push(metric);
            }
        }
        for job_id in linked_job_ids {
            if seen_jobs.contains(&job_id) {
                continue;
            }
            if let Some(row) = sql
                .exec(
                    "SELECT record FROM github_job_metrics WHERE job_id=?",
                    vec![SqlStorageValue::from(job_id.to_string())],
                )?
                .to_array::<MetricRow>()?
                .pop()
            {
                let metric: JobMetric = serde_json::from_str(&row.record)?;
                if req.repo.as_ref().is_none_or(|repo| &metric.repo == repo)
                    && seen_jobs.insert(metric.job_id)
                {
                    jobs.push(metric);
                }
            }
        }
        Ok(MetricsSnapshot { jobs, runners })
    }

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
            Some("metrics") => {
                let req: MetricsSnapshotRequest = serde_json::from_slice(&body)?;
                let snapshot = self.read_metrics(&req)?;
                json_response(200, &snapshot)
            }
            Some("enqueue") => {
                let (job, github_created_at) =
                    serde_json::from_slice::<Enqueue>(&body)?.matched(&config)?;
                let (result, at): (Admission, UnixMillis) = self
                    .apply(&config, true, |jobs, now| (jobs.enqueue(&job, now), now))
                    .await?;
                if matches!(result, Admission::Enqueued | Admission::Duplicate) {
                    self.update_job_metric(job.job_id, &job.repo, at, |metric| {
                        metric.workflow_run_id.get_or_insert(job.run_id);
                        metric
                            .label
                            .get_or_insert_with(|| job.matched_label.clone());
                        metric
                            .initial_class
                            .get_or_insert_with(|| job.route.class.clone());
                        metric.queued_at.get_or_insert(at);
                        if let Some(created) = github_created_at {
                            metric.github_created_at.get_or_insert(created.0);
                        }
                    })?;
                }
                json_response(200, &result)
            }
            Some(path @ ("completed" | "in-progress")) => {
                let Delivery {
                    id,
                    repo,
                    assignment,
                    workflow_run_id,
                    conclusion,
                    github_created_at,
                    github_started_at,
                    github_completed_at,
                    cache,
                } = serde_json::from_slice(&body)?;
                let had_metric = self.job_metric_exists(id)?;
                let (tracked, was_active, completed_runner, at) = self
                    .apply(&config, true, |jobs, now| {
                        let was_active = matches!(
                            jobs.get(id),
                            Some(
                                JobRecord::Waiting { .. }
                                    | JobRecord::Running { .. }
                                    | JobRecord::LostExecutor { .. }
                            )
                        );
                        let prior_runner = match jobs.get(id) {
                            Some(JobRecord::Running { runner, .. }) => *runner,
                            _ => None,
                        };
                        if path == "completed" {
                            jobs.mark_completed(id, &repo, &assignment, now);
                            let key = match assignment {
                                Assignment::Managed(seed, attempt, _) => Some((seed, attempt)),
                                _ => prior_runner,
                            };
                            (true, was_active, key, now)
                        } else {
                            let tracked = jobs.in_progress(id, &repo, &assignment, now);
                            let key = match assignment {
                                Assignment::Managed(seed, attempt, _) => Some((seed, attempt)),
                                _ => prior_runner,
                            };
                            (tracked, was_active, key, now)
                        }
                    })
                    .await?;
                let is_managed = matches!(assignment, Assignment::Managed(..));
                if path == "in-progress" && tracked {
                    self.update_job_metric(id, &repo, at, |metric| {
                        if let Some(run_id) = workflow_run_id {
                            metric.workflow_run_id.get_or_insert(run_id);
                        }
                        if let Some(created) = github_created_at {
                            metric.github_created_at.get_or_insert(created.0);
                        }
                        metric.started_at = Some(at);
                        if let Some(started) = github_started_at {
                            metric.github_started_at = Some(started.0);
                        }
                        if let Some(key) = completed_runner {
                            metric.assigned_runner = Some(key);
                        }
                    })?;
                    if let Some(key) = completed_runner {
                        self.update_runner_metric(key, at, |runner| {
                            runner.assigned_job_id = Some(id);
                            runner.assigned_at.get_or_insert(at);
                        })?;
                    }
                } else if path == "completed" && (had_metric || was_active || is_managed) {
                    self.update_job_metric(id, &repo, at, |metric| {
                        if let Some(run_id) = workflow_run_id {
                            metric.workflow_run_id.get_or_insert(run_id);
                        }
                        if let Some(created) = github_created_at {
                            metric.github_created_at.get_or_insert(created.0);
                        }
                        if let Some(started) = github_started_at {
                            metric.github_started_at = Some(started.0);
                        }
                        metric.completed_at.get_or_insert(at);
                        if let Some(done) = github_completed_at {
                            metric.github_completed_at = Some(done.0);
                        }
                        if let Some(conclusion) = conclusion {
                            metric.conclusion = Some(conclusion);
                        }
                        metric
                            .completion_reason
                            .get_or_insert(JobCompletionReason::WebhookCompleted);
                        if let Some(key) = completed_runner {
                            metric.assigned_runner = Some(key);
                        }
                        if let Some(cache) = cache {
                            metric.cache = Some(cache);
                        }
                    })?;
                    if let Some(key) = completed_runner {
                        self.update_runner_metric(key, at, |runner| {
                            runner.assigned_job_id.get_or_insert(id);
                            runner.assigned_at.get_or_insert(at);
                            if runner.outcome == RunnerOutcome::Active {
                                runner.outcome = RunnerOutcome::ServedJob;
                            }
                            runner.ended_at.get_or_insert(at);
                        })?;
                    }
                }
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
