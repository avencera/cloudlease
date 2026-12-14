//! Performance, reliability and cost metrics for ephemeral GitHub Actions runners
//!
//! The coordinator stores compact per-job ([`JobMetric`]) and per-runner ([`RunnerMetric`])
//! records for [`METRICS_RETENTION_DAYS`] days. `GET /v1/github/metrics` joins those records
//! with each runner's [`RunSummary`] to report:
//!
//! 1. Queue-to-job-start latency
//! 2. Total CI duration (per-job and completed workflow-run wall clock)
//! 3. Cost per successful job including startup, teardown, failed attempts, Spot interruptions
//!    and retries — explicitly separating estimated class ceilings (such as GCP Spot) from
//!    actual provider billing and never mixing partial denominators
//! 4. Breakouts for VM cold start, Spot interruptions, retries, wasted compute time and
//!    webhook-measurable cache step timings, alongside explicit missing-data counts

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use cloudlease_core::time::UnixMillis;
use serde::{Deserialize, Serialize};

use super::{
    jobs::{JobCompletionReason, RunnerKey},
    types::{RepoSlug, RunnerLabel, WorkflowJobId, WorkflowRunId},
    webhook::WorkflowJobStep,
};
use crate::{
    ids::{ClassName, RunId},
    inspect::RunSummary,
    money::{Dollars, MicroUsd},
    provider::ProviderName,
    spend::{IndexEntry, RunAnswer, SpendWindow, UnansweredRun},
    time::Timestamp,
    wire::ReleaseReason,
};

/// Default lookback window for `GET /v1/github/metrics` when `since` is omitted
pub const DEFAULT_METRICS_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// How many days the coordinator retains per-job and per-runner metrics records
pub const METRICS_RETENTION_DAYS: u32 = 30;

/// Retention duration for persisted metrics records
pub const METRICS_RETENTION: Duration =
    Duration::from_secs(METRICS_RETENTION_DAYS as u64 * 24 * 60 * 60);

/// Terminal GitHub job conclusion reported on a `completed` webhook
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobConclusion {
    /// The job passed
    Success,
    /// The job failed
    Failure,
    /// The job was cancelled
    Cancelled,
    /// The job timed out
    TimedOut,
    /// The job was skipped
    Skipped,
    /// The job required manual action
    ActionRequired,
    /// The job finished neutral
    Neutral,
    /// Any other GitHub conclusion string
    Other(String),
}

impl JobConclusion {
    /// Parses a GitHub `workflow_job.conclusion` string, ignoring blank values
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(match trimmed.to_ascii_lowercase().as_str() {
            "success" => Self::Success,
            "failure" => Self::Failure,
            "cancelled" => Self::Cancelled,
            "timed_out" => Self::TimedOut,
            "skipped" => Self::Skipped,
            "action_required" => Self::ActionRequired,
            "neutral" => Self::Neutral,
            _ => Self::Other(trimmed.to_owned()),
        })
    }

    /// Reports whether the job succeeded
    #[must_use]
    pub const fn is_success(&self) -> bool {
        matches!(self, Self::Success)
    }

    /// Reports whether the job failed, timed out or was cancelled
    #[must_use]
    pub const fn is_failed_or_cancelled(&self) -> bool {
        matches!(
            self,
            Self::Failure | Self::Cancelled | Self::TimedOut | Self::ActionRequired
        )
    }
}

/// Cache step timings extracted from a completed `workflow_job` webhook's `steps` array
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct CacheStepSummary {
    /// Whether the completed webhook included at least one step entry
    pub steps_observed: bool,
    /// Total duration of non-skipped cache restore steps in whole seconds, when measured
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_secs: Option<u64>,
    /// Total duration of non-skipped cache save (`Post ...`) steps in whole seconds, when measured
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_secs: Option<u64>,
    /// Number of cache restore steps observed
    pub restore_steps: u16,
    /// Number of cache save steps observed
    pub save_steps: u16,
    /// Number of cache steps whose conclusion was `failure` or `timed_out`
    pub failed_steps: u16,
}

impl CacheStepSummary {
    /// Extracts cache restore and save step durations from `workflow_job.steps`
    #[must_use]
    pub fn from_steps(steps: &[WorkflowJobStep]) -> Self {
        let mut summary = Self {
            steps_observed: !steps.is_empty(),
            restore_secs: None,
            save_secs: None,
            restore_steps: 0,
            save_steps: 0,
            failed_steps: 0,
        };
        let mut restore_total = 0u64;
        let mut restore_measured = false;
        let mut save_total = 0u64;
        let mut save_measured = false;

        for step in steps {
            let lower = step.name.to_ascii_lowercase();
            if !lower.contains("cache") {
                continue;
            }
            let is_save = lower.starts_with("post ")
                || lower.contains("cache/save")
                || lower.contains("save cache");
            let conclusion = step
                .conclusion
                .as_deref()
                .map(|value| value.trim().to_ascii_lowercase());
            if matches!(conclusion.as_deref(), Some("failure" | "timed_out")) {
                summary.failed_steps = summary.failed_steps.saturating_add(1);
            }
            if is_save {
                summary.save_steps = summary.save_steps.saturating_add(1);
            } else {
                summary.restore_steps = summary.restore_steps.saturating_add(1);
            }
            if conclusion.as_deref() == Some("skipped") {
                continue;
            }
            if let (Some(start), Some(end)) = (step.started_at, step.completed_at)
                && let Some(secs) = elapsed_rounded_secs(start.0, end.0)
            {
                if is_save {
                    save_total = save_total.saturating_add(secs);
                    save_measured = true;
                } else {
                    restore_total = restore_total.saturating_add(secs);
                    restore_measured = true;
                }
            }
        }
        if restore_measured {
            summary.restore_secs = Some(restore_total);
        }
        if save_measured {
            summary.save_secs = Some(save_total);
        }
        summary
    }

    /// Reports whether any cache step was observed on this job
    #[must_use]
    pub const fn has_cache_steps(self) -> bool {
        self.restore_steps > 0 || self.save_steps > 0
    }
}

/// Persisted lifecycle metrics for one GitHub Actions workflow job
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct JobMetric {
    /// GitHub workflow job ID
    pub job_id: WorkflowJobId,
    /// Owning repository
    pub repo: RepoSlug,
    /// Parent workflow run ID when known
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_run_id: Option<WorkflowRunId>,
    /// Matched runner label when queued through cloudlease
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<RunnerLabel>,
    /// Primary class configured when the job was queued
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_class: Option<ClassName>,
    /// When cloudlease received the `queued` delivery
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_at: Option<UnixMillis>,
    /// GitHub's `workflow_job.created_at` timestamp
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_created_at: Option<UnixMillis>,
    /// First time the coordinator claimed a runner slot for this job
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_claimed_at: Option<UnixMillis>,
    /// When cloudlease first observed the job running
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<UnixMillis>,
    /// GitHub's `workflow_job.started_at` timestamp
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_started_at: Option<UnixMillis>,
    /// When cloudlease marked the job completed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<UnixMillis>,
    /// GitHub's `workflow_job.completed_at` timestamp
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_completed_at: Option<UnixMillis>,
    /// Terminal GitHub conclusion, when received on a `completed` webhook
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<JobConclusion>,
    /// Why the coordinator marked the job terminal
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_reason: Option<JobCompletionReason>,
    /// The managed runner that actually executed this job, even when cross-assigned
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_runner: Option<RunnerKey>,
    /// Provisioning attempts claimed with this job as seed
    #[serde(default)]
    pub attempts: u16,
    /// Class stockout fallbacks taken for this job
    #[serde(default)]
    pub stockout_fallbacks: u16,
    /// Times this job was re-queued or marked lost after its executor ended
    #[serde(default)]
    pub requeued_after_loss: u16,
    /// Cache step summary parsed from the `completed` webhook's `steps`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheStepSummary>,
    /// Last time this record changed
    pub updated_at: UnixMillis,
}

impl JobMetric {
    fn effective_queued_at(&self) -> Option<UnixMillis> {
        self.github_created_at.or(self.queued_at)
    }

    fn effective_started_at(&self) -> Option<UnixMillis> {
        self.github_started_at.or(self.started_at)
    }

    fn effective_completed_at(&self) -> Option<UnixMillis> {
        self.github_completed_at.or(self.completed_at)
    }

    /// Reports whether the job has reached a terminal state
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        self.completed_at.is_some()
            || self.github_completed_at.is_some()
            || self.completion_reason.is_some()
            || self.conclusion.is_some()
    }

    fn missing_github_timestamps(&self) -> bool {
        let missing_created = self.github_created_at.is_none();
        let missing_started = self.started_at.is_some() && self.github_started_at.is_none();
        let missing_completed = self.is_terminal()
            && self.completion_reason == Some(JobCompletionReason::WebhookCompleted)
            && self.github_completed_at.is_none();
        missing_created || missing_started || missing_completed
    }
}

/// Terminal or active state of one ephemeral runner attempt in metrics storage
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerOutcome {
    /// Currently provisioning, idle or executing a job
    Active,
    /// Served a GitHub job that reached completion
    ServedJob,
    /// Cancelled before serving a job because queue demand disappeared or expired
    CanceledIdle,
    /// Failed before a VM lease was provisioned (auth, API, stockout or provider failure)
    FailedProvision,
    /// Ended while idle (for example boot timeout, heartbeat lapse or Spot interruption)
    ReconciledIdle,
    /// Ended while executing a job (for example Spot interruption or lease deadline)
    ReconciledBusy,
    /// Seed job was rejected by policy before starting a VM
    Rejected,
    /// Provisioning claim timed out before completing
    Expired,
}

/// One candidate machine class attempt that reported out of stock before fallback
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StockoutAttempt {
    /// Machine class that reported out of stock
    pub class: ClassName,
    /// Cloudlease run ID created for that stockout attempt
    pub run_id: RunId,
}

/// Persisted lifecycle metrics for one ephemeral runner attempt
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RunnerMetric {
    /// Seed job ID and attempt number
    pub key: RunnerKey,
    /// Owning repository
    pub repo: RepoSlug,
    /// Requested runner label
    pub label: RunnerLabel,
    /// Current or final machine class for this attempt
    pub class: ClassName,
    /// Current or final cloudlease run ID
    pub run_id: RunId,
    /// Earlier candidate class attempts that ended in stockout before fallback
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stockout_attempts: Vec<StockoutAttempt>,
    /// Whether `RunAction::Create` was reached for `run_id`
    #[serde(default)]
    pub run_created: bool,
    /// When the coordinator claimed this runner attempt
    pub claimed_at: UnixMillis,
    /// When GitHub JIT registration returned a runner ID
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registered_at: Option<UnixMillis>,
    /// When cloudlease committed the provisioned VM lease
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisioned_at: Option<UnixMillis>,
    /// The job GitHub actually assigned to this runner
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_job_id: Option<WorkflowJobId>,
    /// When cloudlease observed GitHub assign a job to this runner
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_at: Option<UnixMillis>,
    /// When the runner left active tracking
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<UnixMillis>,
    /// Current or final outcome
    pub outcome: RunnerOutcome,
    /// Last time this record changed
    pub updated_at: UnixMillis,
}

/// Request sent to `GithubJobs` to read retained metrics records in a window
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MetricsSnapshotRequest {
    /// Earliest timestamp to include
    pub since: UnixMillis,
    /// Optional repository filter
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoSlug>,
    /// Indexed `github-actions` run IDs that may have lived in the window (for teardown lookback)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run_ids: Vec<RunId>,
}

/// Persisted job and runner records returned by `GithubJobs`
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct MetricsSnapshot {
    /// Job records updated in or overlapping the window
    pub jobs: Vec<JobMetric>,
    /// Runner records updated in or overlapping the window
    pub runners: Vec<RunnerMetric>,
}

/// Parsed query for `GET /v1/github/metrics`
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetricsQuery {
    window: SpendWindow,
    repo: Option<RepoSlug>,
    provider: Option<ProviderName>,
}

impl MetricsQuery {
    /// Parses `since`, optional `repo` (`owner/name`) and optional `provider` at `now`
    pub fn parse(
        since: Option<&str>,
        repo: Option<&str>,
        provider: Option<&str>,
        now: UnixMillis,
    ) -> Result<Self, String> {
        let since = match since {
            Some(raw) => Timestamp::parse(raw)?.0,
            None => UnixMillis::new(now.as_millis().saturating_sub(
                u64::try_from(DEFAULT_METRICS_WINDOW.as_millis()).unwrap_or(u64::MAX),
            ))
            .unwrap_or(UnixMillis::EPOCH),
        };
        let window = SpendWindow::new(since, now).map_err(|error| error.to_string())?;
        let repo = repo
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|raw| {
                RepoSlug::parse(raw).map_err(|error| format!("invalid repo {raw:?}: {error}"))
            })
            .transpose()?;
        let provider = provider
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(parse_provider)
            .transpose()?;
        Ok(Self {
            window,
            repo,
            provider,
        })
    }

    /// Returns the closed query window
    #[must_use]
    pub const fn window(&self) -> SpendWindow {
        self.window
    }

    /// Returns the repository filter, if set
    #[must_use]
    pub const fn repo(&self) -> Option<&RepoSlug> {
        self.repo.as_ref()
    }

    /// Returns the provider filter, if set
    #[must_use]
    pub const fn provider(&self) -> Option<ProviderName> {
        self.provider
    }
}

fn parse_provider(raw: &str) -> Result<ProviderName, String> {
    match raw {
        "digitalocean" => Ok(ProviderName::DigitalOcean),
        "phoenixnap" => Ok(ProviderName::PhoenixNap),
        "latitude" => Ok(ProviderName::Latitude),
        "aws" => Ok(ProviderName::Aws),
        "gcp" => Ok(ProviderName::Gcp),
        _ => Err(format!(
            "provider must be digitalocean, phoenixnap, latitude, aws or gcp, not {raw:?}"
        )),
    }
}

/// Summary statistics over a set of durations in whole seconds
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct DurationStats {
    /// Measured samples included in the percentiles
    pub samples: u64,
    /// Eligible items whose duration could not be measured
    pub missing: u64,
    /// Median (50th percentile) in seconds
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50_secs: Option<u64>,
    /// 90th percentile in seconds
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p90_secs: Option<u64>,
    /// 95th percentile in seconds
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_secs: Option<u64>,
    /// Maximum observed duration in seconds
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_secs: Option<u64>,
    /// Arithmetic mean rounded to the nearest second
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_secs: Option<u64>,
}

impl DurationStats {
    /// Builds percentile and mean statistics from `samples` in seconds
    #[must_use]
    pub fn from_samples(samples: &[u64], missing: u64) -> Self {
        if samples.is_empty() {
            return Self {
                samples: 0,
                missing,
                ..Self::default()
            };
        }
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let sum: u128 = sorted.iter().map(|&value| u128::from(value)).sum();
        let len = sorted.len() as u128;
        let mean = u64::try_from((sum + len / 2) / len).unwrap_or(u64::MAX);
        Self {
            samples: sorted.len() as u64,
            missing,
            p50_secs: Some(percentile(&sorted, 50)),
            p90_secs: Some(percentile(&sorted, 90)),
            p95_secs: Some(percentile(&sorted, 95)),
            max_secs: sorted.last().copied(),
            mean_secs: Some(mean),
        }
    }
}

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    let idx = (sorted.len() * pct)
        .div_ceil(100)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

/// Queueing and end-to-end CI duration metrics
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct TimingSummary {
    /// End-to-end wait from GitHub job creation (or webhook arrival) until job execution started
    pub queue_to_job_start: DurationStats,
    /// Time spent waiting in cloudlease's queue before claiming a runner slot
    pub coordinator_queue_wait: DurationStats,
    /// Delay between GitHub's job `created_at` and cloudlease receiving the `queued` webhook
    pub webhook_ingest_delay: DurationStats,
    /// Total duration per completed job from queue creation to completion
    pub job_total_duration: DurationStats,
    /// Active execution time per completed job from start to completion
    pub job_execution_duration: DurationStats,
    /// Wall-clock duration of completed workflow runs (`max(completed_at) - min(queued_at)`)
    pub workflow_run_wall_clock: DurationStats,
    /// Workflow runs in the window where every tracked job has completed
    pub completed_workflow_runs: u64,
    /// Workflow runs in the window that still have active or waiting tracked jobs
    pub in_progress_workflow_runs: u64,
}

/// VM cold-start waterfall from coordinator claim to GitHub job pickup
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ColdStartSummary {
    /// Time from coordinator claim to provisioned VM lease (GitHub auth, JIT token, provider create)
    pub claim_to_provisioned: DurationStats,
    /// Time from VM lease creation until the machine's first lease heartbeat
    pub vm_create_to_first_heartbeat: DurationStats,
    /// Time from VM lease creation until GitHub started executing a job on that VM
    pub vm_create_to_job_pickup: DurationStats,
    /// End-to-end provisioning plus VM boot from coordinator claim to job start
    pub claim_to_job_pickup: DurationStats,
}

/// Whether reported costs come from configured ceilings, actual provider prices, or both
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CostBasis {
    /// No priced runs answered in this window
    NoPricedRuns,
    /// Every priced run uses configured class ceiling prices (for example GCP Spot)
    EstimatedCeilingOnly,
    /// Every priced run has actual provider pricing (for example finalized AWS Spot)
    ActualOnly,
    /// Some runs have actual pricing while others only have configured ceilings
    MixedActualAndEstimated,
}

/// Cost rollup and cost per successful job, separating estimated ceilings from actual billing
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CostSummary {
    /// Source of the prices in this report
    pub pricing_basis: CostBasis,
    /// Plain-English explanation of what is estimated versus actual
    pub basis_note: String,
    /// Total estimated cost at configured class ceilings across all answered tracked runner runs
    pub total_estimated_ceiling_usd: Dollars,
    /// Total actual cost; present only when every answered tracked run has actual pricing and none are unanswered
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_actual_usd: Option<Dollars>,
    /// Total estimated ceiling cost divided by `successful_jobs`, including startup, teardown, failures, interruptions and retries
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_successful_job_estimated_usd: Option<Dollars>,
    /// Total actual cost divided by `successful_jobs`, when `total_actual_usd` is known and `successful_jobs > 0`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_successful_job_actual_usd: Option<Dollars>,
    /// Whether every tracked runner run answered and at least one job succeeded
    pub cost_per_successful_job_complete: bool,
    /// Estimated ceiling spend on runs whose assigned job succeeded (including their startup and teardown)
    pub successful_job_runs_estimated_usd: Dollars,
    /// Estimated ceiling spend on runs whose assigned job failed, timed out or was cancelled
    pub failed_or_cancelled_job_runs_estimated_usd: Dollars,
    /// Estimated ceiling spend on runs terminated by a provider Spot interruption
    pub spot_interrupted_runs_estimated_usd: Dollars,
    /// Estimated ceiling spend on runs that failed to boot or were cancelled idle before pickup
    pub boot_failed_or_idle_runs_estimated_usd: Dollars,
    /// Estimated ceiling spend on runs still in progress or with other outcomes
    pub in_progress_or_other_runs_estimated_usd: Dollars,
}

/// Accounting of every VM second across answered non-stockout runner runs
///
/// The six disjoint buckets (`productive_success_secs`, `failed_or_cancelled_job_secs`,
/// `in_progress_or_other_secs`, `startup_overhead_secs`, `teardown_overhead_secs`,
/// `spot_interrupted_secs`, `boot_or_provision_failed_secs`, `idle_unassigned_secs`) sum
/// exactly to `total_vm_secs`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ComputeTimeBreakdown {
    /// Total elapsed VM seconds across answered non-stockout tracked runs
    pub total_vm_secs: u64,
    /// Execution seconds on VMs for jobs that succeeded
    pub productive_success_secs: u64,
    /// Execution seconds on VMs for jobs that failed, timed out or were cancelled
    pub failed_or_cancelled_job_secs: u64,
    /// Execution seconds on VMs for jobs still in progress or with other conclusions
    pub in_progress_or_other_secs: u64,
    /// VM seconds spent booting before job pickup on VMs that served a job
    pub startup_overhead_secs: u64,
    /// VM seconds spent tearing down after job completion until the VM was confirmed gone
    pub teardown_overhead_secs: u64,
    /// Entire VM lifetime lost to provider Spot interruptions
    pub spot_interrupted_secs: u64,
    /// VM seconds spent on runners that failed to boot or provision before pickup
    pub boot_or_provision_failed_secs: u64,
    /// VM seconds spent on runners that booted but were cancelled idle without picking up a job
    pub idle_unassigned_secs: u64,
    /// Sum of infrastructure overhead and waste (`startup + teardown + spot_interrupted + boot_failed + idle`)
    pub wasted_infra_secs: u64,
    /// Share of `total_vm_secs` spent in `productive_success_secs`, in basis points (`0..=10000`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub productive_share_bps: Option<u16>,
    /// Share of `total_vm_secs` spent in `wasted_infra_secs`, in basis points (`0..=10000`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wasted_infra_share_bps: Option<u16>,
}

/// Job outcomes, Spot interruptions and retry counts
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReliabilitySummary {
    /// Total tracked jobs in the window
    pub total_jobs: u64,
    /// Jobs completed with `success`
    pub successful_jobs: u64,
    /// Jobs completed with `failure` or `timed_out`
    pub failed_jobs: u64,
    /// Jobs completed with `cancelled`
    pub cancelled_jobs: u64,
    /// Completed jobs with another conclusion or no GitHub conclusion
    pub other_completed_jobs: u64,
    /// Jobs still running
    pub in_progress_jobs: u64,
    /// Jobs waiting for a runner
    pub waiting_jobs: u64,
    /// Jobs rejected by policy before starting a VM
    pub policy_rejected_jobs: u64,
    /// Jobs whose queue wait expired before pickup
    pub queue_expired_jobs: u64,
    /// Total runner provisioning attempts recorded in the window
    pub total_runner_attempts: u64,
    /// Answered non-stockout runner VMs in the window
    pub answered_runner_vms: u64,
    /// Answered runner VMs ended by a provider Spot interruption (`ReleaseReason::Interrupted`)
    pub spot_interruptions: u64,
    /// `spot_interruptions / answered_runner_vms` in basis points (`0..=10000`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spot_interruption_rate_bps: Option<u16>,
    /// Jobs that required more than one claim, a stockout fallback, or re-queue after executor loss
    pub jobs_with_retries: u64,
    /// Additional provisioning claims beyond the first claim per job
    pub total_retry_attempts: u64,
    /// Class stockout fallbacks plus out-of-stock VM attempts
    pub stockout_fallbacks: u64,
    /// Times a job was re-queued or marked lost after its runner lease ended
    pub requeued_after_executor_loss: u64,
    /// Runners that failed provisioning or lapsed heartbeat before pickup
    pub boot_or_provision_failures: u64,
    /// Runners cancelled idle before serving a job
    pub idle_canceled_runners: u64,
}

/// Cache step performance measurable from GitHub `workflow_job` webhooks
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CachePerformance {
    /// Completed jobs whose webhook included `steps`
    pub jobs_with_step_data: u64,
    /// Completed jobs missing `steps` data
    pub jobs_missing_step_data: u64,
    /// Completed jobs that ran at least one cache step
    pub jobs_with_cache_steps: u64,
    /// Duration of cache restore steps across jobs with measured restore timings
    pub restore_duration: DurationStats,
    /// Duration of cache save (`Post ...`) steps across jobs with measured save timings
    pub save_duration: DurationStats,
    /// Cache steps whose conclusion was `failure` or `timed_out`
    pub failed_cache_steps: u64,
    /// Whether cache hit/miss ratio can be measured from GitHub webhooks (always `false`)
    pub hit_rate_measurable: bool,
    /// Explanation of what is measured and what is unavailable
    pub note: String,
}

/// Per-class breakdown across runner attempts in the window
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClassMetrics {
    /// Cloud provider
    pub provider: ProviderName,
    /// Machine class name
    pub class: ClassName,
    /// Runner attempts recorded for this class
    pub runner_attempts: u64,
    /// Completed jobs with `success` executed by this class
    pub successful_jobs: u64,
    /// Spot interruptions observed on this class
    pub spot_interruptions: u64,
    /// Stockout refusals or fallbacks observed on this class
    pub stockouts: u64,
    /// Boot or provision failures on this class
    pub boot_or_provision_failures: u64,
    /// Estimated ceiling spend across answered runs of this class
    pub estimated_ceiling_usd: Dollars,
    /// Actual spend when every answered run of this class has actual pricing
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_usd: Option<Dollars>,
    /// Total elapsed VM seconds across answered non-stockout runs of this class
    pub total_vm_secs: u64,
    /// Wasted infrastructure VM seconds on this class
    pub wasted_infra_secs: u64,
    /// VM creation to first lease heartbeat on this class
    pub vm_create_to_first_heartbeat: DurationStats,
    /// VM creation to GitHub job pickup on this class
    pub vm_create_to_job_pickup: DurationStats,
}

/// Explicit accounting of every gap or estimation in the report
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct MissingDataSummary {
    /// Tracked or indexed runs whose run object did not answer
    pub unanswered_runs: u64,
    /// Indexed `github-actions` runs in the window with no per-job metrics record (for example runs created before metrics tracking was deployed)
    pub legacy_untracked_runs: u64,
    /// Estimated ceiling spend of answered `legacy_untracked_runs`, kept separate from tracked `cost_per_successful_job`
    pub legacy_untracked_estimated_usd: Dollars,
    /// Completed successful jobs whose runner has no metrics record (excluded from the cost/job denominator)
    #[serde(default)]
    pub jobs_without_runner_metrics: u64,
    /// Answered non-stockout runners with no `first_renewed_at` timestamp (booted before tracking or died before first heartbeat)
    pub runners_missing_first_heartbeat: u64,
    /// Tracked jobs missing one or more GitHub timestamps (`created_at`, `started_at`, `completed_at`)
    pub jobs_missing_github_timestamps: u64,
    /// Completed tracked jobs missing webhook `steps` data
    pub jobs_missing_step_data: u64,
    /// Answered tracked runs with no actual provider billing (estimated ceilings only)
    pub runs_without_actual_billing: u64,
    /// Coordinator metrics retention window in days
    pub retention_days: u32,
}

impl Default for Dollars {
    fn default() -> Self {
        Self(MicroUsd::ZERO)
    }
}

/// `GET /v1/github/metrics`: prioritized GitHub Actions runner performance, reliability and cost report
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GithubMetricsReport {
    /// The Worker's build version
    pub version: String,
    /// Start of the window
    pub since: Timestamp,
    /// End of the window (when the report was assembled)
    pub as_of: Timestamp,
    /// Optional repository filter applied
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoSlug>,
    /// Optional provider filter applied
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderName>,
    /// Whether every run object asked for this report answered
    pub complete: bool,
    /// Queue-to-start and total CI duration metrics
    pub timing: TimingSummary,
    /// VM cold-start waterfall
    pub cold_start: ColdStartSummary,
    /// Cost summary and cost per successful job
    pub cost: CostSummary,
    /// Compute-time breakdown between productive execution, overhead and waste
    pub compute_time: ComputeTimeBreakdown,
    /// Job outcomes, Spot interruptions and retry counts
    pub reliability: ReliabilitySummary,
    /// Webhook-measurable cache restore and save timings
    pub cache: CachePerformance,
    /// Per-class metrics breakdown
    pub by_class: Vec<ClassMetrics>,
    /// Explicit counts of missing, legacy or estimated data
    pub missing_data: MissingDataSummary,
    /// Run objects that did not answer, newest first
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unanswered: Vec<UnansweredRun>,
}

impl GithubMetricsReport {
    /// Aggregates coordinator job/runner records and run summaries into a [`GithubMetricsReport`]
    #[must_use]
    pub fn build(
        version: String,
        query: &MetricsQuery,
        snapshot: &MetricsSnapshot,
        class_providers: &BTreeMap<ClassName, ProviderName>,
        label_primary_classes: &BTreeMap<RunnerLabel, ClassName>,
        run_answers: Vec<(IndexEntry, RunAnswer<RunSummary>)>,
    ) -> Self {
        let since = query.window().since();
        let until = query.window().until();
        let repo_filter = query.repo();
        let provider_filter = query.provider();

        // index answered summaries and unanswered errors by run_id
        let mut answered_runs: BTreeMap<RunId, RunSummary> = BTreeMap::new();
        let mut unanswered_by_id: BTreeMap<RunId, UnansweredRun> = BTreeMap::new();
        let mut indexed_entries: Vec<IndexEntry> = Vec::with_capacity(run_answers.len());
        for (entry, answer) in run_answers {
            let run_id = entry.run.run_id.clone();
            indexed_entries.push(entry.clone());
            match answer {
                RunAnswer::Answered(summary) if summary.run_id() == &run_id => {
                    answered_runs.insert(run_id, summary);
                }
                RunAnswer::Answered(summary) => {
                    let error = format!("the run object answered for {}", summary.run_id());
                    unanswered_by_id.insert(run_id, UnansweredRun::of(entry, error));
                }
                RunAnswer::Unanswered(error) => {
                    unanswered_by_id.insert(run_id, UnansweredRun::of(entry, error));
                }
            }
        }

        // mark every run_id referenced by any runner in the snapshot as tracked (including prior stockout runs)
        let mut tracked_run_ids: BTreeSet<RunId> = BTreeSet::new();
        for runner in &snapshot.runners {
            tracked_run_ids.insert(runner.run_id.clone());
            for attempt in &runner.stockout_attempts {
                tracked_run_ids.insert(attempt.run_id.clone());
            }
        }

        // filter runners to the requested window and repo first so stockouts on earlier classes
        // remain visible even when provider_filter selects the stocked-out provider
        let resolve_runner_provider = |runner: &RunnerMetric| -> Option<ProviderName> {
            answered_runs
                .get(&runner.run_id)
                .map(|summary| summary.spend.provider)
                .or_else(|| class_providers.get(&runner.class).copied())
        };
        let repo_runners: Vec<&RunnerMetric> = snapshot
            .runners
            .iter()
            .filter(|runner| {
                runner_in_window(runner, answered_runs.get(&runner.run_id), since, until)
                    && repo_filter.is_none_or(|repo| &runner.repo == repo)
            })
            .collect();
        let runners: Vec<&RunnerMetric> = repo_runners
            .iter()
            .copied()
            .filter(|runner| {
                provider_filter
                    .is_none_or(|provider| resolve_runner_provider(runner) == Some(provider))
            })
            .collect();
        let runner_by_key: BTreeMap<RunnerKey, &RunnerMetric> = runners
            .iter()
            .copied()
            .map(|runner| (runner.key, runner))
            .collect();
        let included_runner_jobs: BTreeSet<WorkflowJobId> = runners
            .iter()
            .filter_map(|runner| runner.assigned_job_id)
            .collect();

        // filter jobs to the requested window, repo and provider
        let jobs: Vec<&JobMetric> = snapshot
            .jobs
            .iter()
            .filter(|job| {
                if !job_in_window(job, &runner_by_key, since, until) {
                    return false;
                }
                if repo_filter.is_some_and(|repo| &job.repo != repo) {
                    return false;
                }
                if let Some(provider) = provider_filter {
                    if let Some(key) = job.assigned_runner {
                        return runner_by_key.contains_key(&key);
                    }
                    if included_runner_jobs.contains(&job.job_id) {
                        return true;
                    }
                    let inferred = job
                        .initial_class
                        .as_ref()
                        .or_else(|| {
                            job.label
                                .as_ref()
                                .and_then(|label| label_primary_classes.get(label))
                        })
                        .and_then(|class| class_providers.get(class).copied());
                    return inferred == Some(provider);
                }
                true
            })
            .collect();
        let job_by_id: BTreeMap<WorkflowJobId, &JobMetric> =
            jobs.iter().copied().map(|job| (job.job_id, job)).collect();

        // collect unanswered runs relevant to this report
        let mut unanswered: Vec<UnansweredRun> = Vec::new();
        let mut seen_unanswered: BTreeSet<RunId> = BTreeSet::new();
        let mut missing_unasked_runs = 0u64;
        for runner in &runners {
            if let Some(entry) = unanswered_by_id.get(&runner.run_id)
                && seen_unanswered.insert(runner.run_id.clone())
            {
                unanswered.push(entry.clone());
            } else if (runner.run_created || runner.provisioned_at.is_some())
                && !answered_runs.contains_key(&runner.run_id)
                && seen_unanswered.insert(runner.run_id.clone())
            {
                missing_unasked_runs += 1;
            }
        }

        // count legacy untracked runs (indexed github-actions runs with no runner metric record)
        let mut legacy_untracked_runs = 0u64;
        let mut legacy_untracked_micros = MicroUsd::ZERO;
        if repo_filter.is_none() {
            for entry in &indexed_entries {
                if tracked_run_ids.contains(&entry.run.run_id) {
                    continue;
                }
                if provider_filter.is_some_and(|provider| entry.run.provider != provider) {
                    continue;
                }
                if let Some(summary) = answered_runs.get(&entry.run.run_id) {
                    // the index lists a run until a report marks it released; skip runs already ended before since
                    if summary.spend.ended_at.is_some_and(|ended| ended.0 < since) {
                        continue;
                    }
                    legacy_untracked_runs += 1;
                    legacy_untracked_micros =
                        legacy_untracked_micros.saturating_add(summary.spend.accrued_usd.0);
                } else {
                    legacy_untracked_runs += 1;
                    if let Some(unanswered_entry) = unanswered_by_id.get(&entry.run.run_id)
                        && seen_unanswered.insert(entry.run.run_id.clone())
                    {
                        unanswered.push(unanswered_entry.clone());
                    }
                }
            }
        }

        // 1. Job-level timing, reliability and cache metrics
        let mut queue_to_start_samples = Vec::new();
        let mut queue_to_start_missing = 0u64;
        let mut coord_queue_samples = Vec::new();
        let mut coord_queue_missing = 0u64;
        let mut ingest_delay_samples = Vec::new();
        let mut ingest_delay_missing = 0u64;
        let mut job_total_samples = Vec::new();
        let mut job_total_missing = 0u64;
        let mut job_exec_samples = Vec::new();
        let mut job_exec_missing = 0u64;

        let mut reliability = ReliabilitySummary {
            total_jobs: jobs.len() as u64,
            total_runner_attempts: runners.len() as u64,
            ..ReliabilitySummary::default()
        };
        let mut jobs_missing_github_timestamps = 0u64;
        let mut jobs_without_runner_metrics = 0u64;
        let mut costed_successful_jobs = 0u64;

        // cache metrics
        let mut jobs_with_step_data = 0u64;
        let mut jobs_missing_step_data = 0u64;
        let mut jobs_with_cache_steps = 0u64;
        let mut cache_restore_samples = Vec::new();
        let mut cache_restore_missing = 0u64;
        let mut cache_save_samples = Vec::new();
        let mut cache_save_missing = 0u64;
        let mut failed_cache_steps = 0u64;

        // workflow run grouping for wall-clock duration
        struct WorkflowGroup {
            all_terminal: bool,
            min_queued: Option<UnixMillis>,
            max_completed: Option<UnixMillis>,
            missing_bounds: bool,
        }
        let mut workflows: BTreeMap<(RepoSlug, WorkflowRunId), WorkflowGroup> = BTreeMap::new();

        for job in &jobs {
            if job.missing_github_timestamps() {
                jobs_missing_github_timestamps += 1;
            }
            if job.attempts > 1 || job.stockout_fallbacks > 0 || job.requeued_after_loss > 0 {
                reliability.jobs_with_retries += 1;
            }
            reliability.total_retry_attempts += u64::from(job.attempts.saturating_sub(1));
            reliability.requeued_after_executor_loss += u64::from(job.requeued_after_loss);

            // classify job outcome
            match (job.completion_reason, &job.conclusion) {
                (Some(JobCompletionReason::PolicyRejected), _) => {
                    reliability.policy_rejected_jobs += 1;
                }
                (Some(JobCompletionReason::QueueExpired), _) => {
                    reliability.queue_expired_jobs += 1;
                }
                (_, Some(JobConclusion::Success)) => {
                    reliability.successful_jobs += 1;
                    if job
                        .assigned_runner
                        .is_some_and(|key| runner_by_key.contains_key(&key))
                    {
                        costed_successful_jobs += 1;
                    } else {
                        jobs_without_runner_metrics += 1;
                    }
                }
                (_, Some(JobConclusion::Failure | JobConclusion::TimedOut)) => {
                    reliability.failed_jobs += 1;
                }
                (_, Some(JobConclusion::Cancelled)) => reliability.cancelled_jobs += 1,
                (_, _) if job.is_terminal() => reliability.other_completed_jobs += 1,
                _ if job.effective_started_at().is_some() => reliability.in_progress_jobs += 1,
                _ => reliability.waiting_jobs += 1,
            }

            // queue-to-job-start (eligible whenever a job started)
            let queued = job.effective_queued_at();
            let started = job.effective_started_at();
            if let Some(start) = started {
                if let Some(secs) = queued.and_then(|q| elapsed_rounded_secs(q, start)) {
                    queue_to_start_samples.push(secs);
                } else {
                    queue_to_start_missing += 1;
                }
            }

            // coordinator queue wait (queued webhook -> first claim)
            if let Some(claimed) = job.first_claimed_at {
                if let Some(secs) = job.queued_at.and_then(|q| elapsed_rounded_secs(q, claimed)) {
                    coord_queue_samples.push(secs);
                } else {
                    coord_queue_missing += 1;
                }
            }

            // webhook ingest delay (GitHub created_at -> coordinator queued_at)
            if let Some(q) = job.queued_at {
                if let Some(secs) = job
                    .github_created_at
                    .and_then(|gh| elapsed_rounded_secs(gh, q))
                {
                    ingest_delay_samples.push(secs);
                } else {
                    ingest_delay_missing += 1;
                }
            }

            // completed job durations and cache steps (excluding policy-rejected jobs)
            let is_non_rejected_completed = job.is_terminal()
                && job.completion_reason != Some(JobCompletionReason::PolicyRejected);
            if is_non_rejected_completed {
                let completed = job.effective_completed_at();
                if let Some(secs) = queued
                    .zip(completed)
                    .and_then(|(q, c)| elapsed_rounded_secs(q, c))
                {
                    job_total_samples.push(secs);
                } else {
                    job_total_missing += 1;
                }
                if let Some(start) = started {
                    if let Some(secs) = completed.and_then(|c| elapsed_rounded_secs(start, c)) {
                        job_exec_samples.push(secs);
                    } else {
                        job_exec_missing += 1;
                    }
                }
                match job.cache {
                    Some(cache) if cache.steps_observed => {
                        jobs_with_step_data += 1;
                        if cache.has_cache_steps() {
                            jobs_with_cache_steps += 1;
                            failed_cache_steps += u64::from(cache.failed_steps);
                            if cache.restore_steps > 0 {
                                if let Some(secs) = cache.restore_secs {
                                    cache_restore_samples.push(secs);
                                } else {
                                    cache_restore_missing += 1;
                                }
                            }
                            if cache.save_steps > 0 {
                                if let Some(secs) = cache.save_secs {
                                    cache_save_samples.push(secs);
                                } else {
                                    cache_save_missing += 1;
                                }
                            }
                        }
                    }
                    _ => {
                        jobs_missing_step_data += 1;
                    }
                }
            }

            // workflow run wall clock aggregation
            if let Some(workflow_run_id) = job.workflow_run_id
                && job.completion_reason != Some(JobCompletionReason::PolicyRejected)
            {
                let group = workflows
                    .entry((job.repo.clone(), workflow_run_id))
                    .or_insert(WorkflowGroup {
                        all_terminal: true,
                        min_queued: None,
                        max_completed: None,
                        missing_bounds: false,
                    });
                if !job.is_terminal() {
                    group.all_terminal = false;
                }
                match queued {
                    Some(q) => {
                        group.min_queued = Some(group.min_queued.map_or(q, |cur| cur.min(q)));
                    }
                    None => group.missing_bounds = true,
                }
                if job.is_terminal() {
                    match job.effective_completed_at() {
                        Some(c) => {
                            group.max_completed =
                                Some(group.max_completed.map_or(c, |cur| cur.max(c)));
                        }
                        None => group.missing_bounds = true,
                    }
                }
            }
        }

        let mut workflow_wall_samples = Vec::new();
        let mut workflow_wall_missing = 0u64;
        let mut completed_workflow_runs = 0u64;
        let mut in_progress_workflow_runs = 0u64;
        for group in workflows.into_values() {
            if group.all_terminal {
                completed_workflow_runs += 1;
                if !group.missing_bounds
                    && let Some(secs) = group
                        .min_queued
                        .zip(group.max_completed)
                        .and_then(|(start, end)| elapsed_rounded_secs(start, end))
                {
                    workflow_wall_samples.push(secs);
                } else {
                    workflow_wall_missing += 1;
                }
            } else {
                in_progress_workflow_runs += 1;
            }
        }

        // 2. Runner-level cold start, Spot interruptions, cost, compute waste and class breakdown
        let mut claim_to_prov_samples = Vec::new();
        let mut claim_to_prov_missing = 0u64;
        let mut vm_to_hb_samples = Vec::new();
        let mut vm_to_hb_missing = 0u64;
        let mut vm_to_pickup_samples = Vec::new();
        let mut vm_to_pickup_missing = 0u64;
        let mut claim_to_pickup_samples = Vec::new();
        let mut claim_to_pickup_missing = 0u64;

        let mut total_estimated = MicroUsd::ZERO;
        let mut total_actual = MicroUsd::ZERO;
        let mut priced_runs_with_actual = 0u64;
        let mut priced_runs_without_actual = 0u64;
        let mut successful_runs_cost = MicroUsd::ZERO;
        let mut failed_runs_cost = MicroUsd::ZERO;
        let mut spot_runs_cost = MicroUsd::ZERO;
        let mut boot_or_idle_runs_cost = MicroUsd::ZERO;
        let mut other_runs_cost = MicroUsd::ZERO;

        let mut compute = ComputeTimeBreakdown::default();
        let mut runners_missing_first_heartbeat = 0u64;
        let mut runs_without_actual_billing = 0u64;

        struct ClassAccum {
            runner_attempts: u64,
            successful_jobs: u64,
            spot_interruptions: u64,
            stockouts: u64,
            boot_or_provision_failures: u64,
            estimated_usd: MicroUsd,
            actual_usd: MicroUsd,
            all_have_actual: bool,
            any_answered: bool,
            total_vm_secs: u64,
            wasted_infra_secs: u64,
            hb_samples: Vec<u64>,
            hb_missing: u64,
            pickup_samples: Vec<u64>,
            pickup_missing: u64,
        }
        let mut classes: BTreeMap<(ProviderName, ClassName), ClassAccum> = BTreeMap::new();
        let new_class_accum = || ClassAccum {
            runner_attempts: 0,
            successful_jobs: 0,
            spot_interruptions: 0,
            stockouts: 0,
            boot_or_provision_failures: 0,
            estimated_usd: MicroUsd::ZERO,
            actual_usd: MicroUsd::ZERO,
            all_have_actual: true,
            any_answered: false,
            total_vm_secs: 0,
            wasted_infra_secs: 0,
            hb_samples: Vec::new(),
            hb_missing: 0,
            pickup_samples: Vec::new(),
            pickup_missing: 0,
        };

        // attribute prior stockout fallbacks to the stocked-out class before provider filtering
        for runner in &repo_runners {
            for attempt in &runner.stockout_attempts {
                let attempt_provider = answered_runs
                    .get(&attempt.run_id)
                    .map(|summary| summary.spend.provider)
                    .or_else(|| class_providers.get(&attempt.class).copied());
                if provider_filter.is_some_and(|wanted| attempt_provider != Some(wanted)) {
                    continue;
                }
                reliability.stockout_fallbacks += 1;
                reliability.total_runner_attempts += 1;
                if let Some(p) = attempt_provider {
                    let acc = classes
                        .entry((p, attempt.class.clone()))
                        .or_insert_with(new_class_accum);
                    acc.runner_attempts += 1;
                    acc.stockouts += 1;
                }
            }
        }

        for runner in &runners {
            let summary = answered_runs.get(&runner.run_id);
            let provider = summary
                .map(|s| s.spend.provider)
                .or_else(|| class_providers.get(&runner.class).copied());

            if let Some(p) = provider {
                let acc = classes
                    .entry((p, runner.class.clone()))
                    .or_insert_with(new_class_accum);
                acc.runner_attempts += 1;
            }

            if let Some(prov_at) = runner.provisioned_at {
                if let Some(secs) = elapsed_rounded_secs(runner.claimed_at, prov_at) {
                    claim_to_prov_samples.push(secs);
                } else {
                    claim_to_prov_missing += 1;
                }
            } else if runner.run_created {
                claim_to_prov_missing += 1;
            }

            // only credit a job's latest GitHub timestamps/conclusion to the runner that owns it
            let current_owner_job = runner
                .assigned_job_id
                .and_then(|job_id| job_by_id.get(&job_id).copied())
                .filter(|job| job.assigned_runner == Some(runner.key));
            let pickup_at = current_owner_job
                .and_then(JobMetric::effective_started_at)
                .or(runner.assigned_at);

            if runner.assigned_job_id.is_some() {
                if let Some(secs) =
                    pickup_at.and_then(|at| elapsed_rounded_secs(runner.claimed_at, at))
                {
                    claim_to_pickup_samples.push(secs);
                } else {
                    claim_to_pickup_missing += 1;
                }
            }

            if runner.outcome == RunnerOutcome::CanceledIdle {
                reliability.idle_canceled_runners += 1;
            }
            let mut counted_boot_failure = false;
            if runner.outcome == RunnerOutcome::FailedProvision {
                reliability.boot_or_provision_failures += 1;
                counted_boot_failure = true;
                if let Some(p) = provider {
                    classes
                        .get_mut(&(p, runner.class.clone()))
                        .unwrap()
                        .boot_or_provision_failures += 1;
                }
            }

            let Some(summary) = summary else {
                continue;
            };

            let run_cost_est = summary.spend.accrued_usd.0;
            total_estimated = total_estimated.saturating_add(run_cost_est);
            match summary.spend.actual_accrued_usd {
                Some(actual) => {
                    total_actual = total_actual.saturating_add(actual.0);
                    priced_runs_with_actual += 1;
                }
                None => {
                    priced_runs_without_actual += 1;
                    runs_without_actual_billing += 1;
                }
            }

            let stockout_only = !summary.machines.is_empty()
                && summary.machines.iter().all(|machine| machine.out_of_stock);
            if stockout_only {
                reliability.stockout_fallbacks += 1;
                if let Some(p) = provider {
                    let acc = classes.get_mut(&(p, runner.class.clone())).unwrap();
                    acc.stockouts += 1;
                    acc.any_answered = true;
                    acc.estimated_usd = acc.estimated_usd.saturating_add(run_cost_est);
                    match summary.spend.actual_accrued_usd {
                        Some(actual) => acc.actual_usd = acc.actual_usd.saturating_add(actual.0),
                        None => acc.all_have_actual = false,
                    }
                }
                other_runs_cost = other_runs_cost.saturating_add(run_cost_est);
                continue;
            }

            // primary non-stockout machine (GitHub runner runs launch 1 VM per run)
            let non_stockout: Vec<_> = summary
                .machines
                .iter()
                .filter(|machine| !machine.out_of_stock)
                .collect();
            let interrupted = non_stockout
                .iter()
                .any(|machine| machine.release_reason == Some(ReleaseReason::Interrupted));
            let still_starting = runner.assigned_job_id.is_none()
                && runner.outcome == RunnerOutcome::Active
                && !non_stockout.is_empty()
                && non_stockout
                    .iter()
                    .all(|machine| machine.release_reason.is_none() && machine.gone_at.is_none());
            let boot_lapsed_without_pickup = runner.assigned_job_id.is_none()
                && !still_starting
                && non_stockout.iter().any(|machine| {
                    matches!(
                        machine.release_reason,
                        Some(ReleaseReason::HeartbeatLapsed | ReleaseReason::CreateFailed)
                    ) || (machine.release_reason.is_some()
                        && machine.first_renewed_at.is_none()
                        && machine.release_reason != Some(ReleaseReason::Interrupted)
                        && runner.outcome != RunnerOutcome::CanceledIdle)
                });

            if !non_stockout.is_empty() {
                reliability.answered_runner_vms += 1;
            }
            if interrupted {
                reliability.spot_interruptions += 1;
            }
            let newly_counted_boot_failure =
                boot_lapsed_without_pickup && !interrupted && !counted_boot_failure;
            if newly_counted_boot_failure {
                reliability.boot_or_provision_failures += 1;
            }

            // cold-start metrics from the machine lifecycle
            let mut run_vm_secs = 0u64;
            let mut run_wasted_infra_secs = 0u64;
            for machine in &non_stockout {
                let vm_secs = machine.elapsed_secs;
                run_vm_secs = run_vm_secs.saturating_add(vm_secs);
                compute.total_vm_secs = compute.total_vm_secs.saturating_add(vm_secs);
                let machine_still_starting = runner.assigned_job_id.is_none()
                    && runner.outcome == RunnerOutcome::Active
                    && machine.release_reason.is_none()
                    && machine.gone_at.is_none();

                if let Some(hb) = machine.first_renewed_at {
                    if let Some(secs) = elapsed_rounded_secs(machine.created_at.0, hb.0) {
                        vm_to_hb_samples.push(secs);
                        if let Some(p) = provider {
                            classes
                                .get_mut(&(p, runner.class.clone()))
                                .unwrap()
                                .hb_samples
                                .push(secs);
                        }
                    } else {
                        vm_to_hb_missing += 1;
                        if let Some(p) = provider {
                            classes
                                .get_mut(&(p, runner.class.clone()))
                                .unwrap()
                                .hb_missing += 1;
                        }
                    }
                } else if !machine_still_starting {
                    runners_missing_first_heartbeat += 1;
                    vm_to_hb_missing += 1;
                    if let Some(p) = provider {
                        classes
                            .get_mut(&(p, runner.class.clone()))
                            .unwrap()
                            .hb_missing += 1;
                    }
                }

                if runner.assigned_job_id.is_some() {
                    if let Some(secs) =
                        pickup_at.and_then(|at| elapsed_rounded_secs(machine.created_at.0, at))
                    {
                        vm_to_pickup_samples.push(secs);
                        if let Some(p) = provider {
                            classes
                                .get_mut(&(p, runner.class.clone()))
                                .unwrap()
                                .pickup_samples
                                .push(secs);
                        }
                    } else {
                        vm_to_pickup_missing += 1;
                        if let Some(p) = provider {
                            classes
                                .get_mut(&(p, runner.class.clone()))
                                .unwrap()
                                .pickup_missing += 1;
                        }
                    }
                }

                // mutually exclusive VM-second accounting
                if machine.release_reason == Some(ReleaseReason::Interrupted) {
                    compute.spot_interrupted_secs =
                        compute.spot_interrupted_secs.saturating_add(vm_secs);
                    run_wasted_infra_secs = run_wasted_infra_secs.saturating_add(vm_secs);
                } else if runner.assigned_job_id.is_none() {
                    if machine_still_starting {
                        compute.in_progress_or_other_secs =
                            compute.in_progress_or_other_secs.saturating_add(vm_secs);
                    } else if matches!(
                        machine.release_reason,
                        Some(ReleaseReason::HeartbeatLapsed | ReleaseReason::CreateFailed)
                    ) || runner.outcome == RunnerOutcome::FailedProvision
                        || (machine.release_reason.is_some()
                            && machine.first_renewed_at.is_none()
                            && runner.outcome != RunnerOutcome::CanceledIdle)
                    {
                        compute.boot_or_provision_failed_secs = compute
                            .boot_or_provision_failed_secs
                            .saturating_add(vm_secs);
                        run_wasted_infra_secs = run_wasted_infra_secs.saturating_add(vm_secs);
                    } else {
                        compute.idle_unassigned_secs =
                            compute.idle_unassigned_secs.saturating_add(vm_secs);
                        run_wasted_infra_secs = run_wasted_infra_secs.saturating_add(vm_secs);
                    }
                } else {
                    let vm_start = machine.created_at.0;
                    // guard against a run admitted moments after `until` so clamp never panics
                    let vm_end = machine
                        .gone_at
                        .map_or(until, |t| t.0)
                        .min(until)
                        .max(vm_start);
                    let startup_secs = pickup_at
                        .map(|at| at.clamp(vm_start, vm_end))
                        .and_then(|at| elapsed_rounded_secs(vm_start, at))
                        .unwrap_or(0)
                        .min(vm_secs);
                    let remaining_after_startup = vm_secs.saturating_sub(startup_secs);
                    let teardown_secs = current_owner_job
                        .and_then(JobMetric::effective_completed_at)
                        .map(|done| {
                            let floor = pickup_at.unwrap_or(vm_start).clamp(vm_start, vm_end);
                            let done_clamped = done.clamp(floor, vm_end);
                            elapsed_rounded_secs(done_clamped, vm_end).unwrap_or(0)
                        })
                        .unwrap_or(0)
                        .min(remaining_after_startup);
                    let exec_secs = remaining_after_startup.saturating_sub(teardown_secs);

                    compute.startup_overhead_secs =
                        compute.startup_overhead_secs.saturating_add(startup_secs);
                    compute.teardown_overhead_secs =
                        compute.teardown_overhead_secs.saturating_add(teardown_secs);
                    run_wasted_infra_secs = run_wasted_infra_secs
                        .saturating_add(startup_secs)
                        .saturating_add(teardown_secs);

                    match current_owner_job.and_then(|job| job.conclusion.as_ref()) {
                        Some(conclusion) if conclusion.is_success() => {
                            compute.productive_success_secs =
                                compute.productive_success_secs.saturating_add(exec_secs);
                        }
                        Some(conclusion) if conclusion.is_failed_or_cancelled() => {
                            compute.failed_or_cancelled_job_secs = compute
                                .failed_or_cancelled_job_secs
                                .saturating_add(exec_secs);
                        }
                        _ if current_owner_job.is_some_and(|job| {
                            job.completion_reason == Some(JobCompletionReason::LeaseEnded)
                        }) || runner.outcome == RunnerOutcome::ReconciledBusy =>
                        {
                            compute.failed_or_cancelled_job_secs = compute
                                .failed_or_cancelled_job_secs
                                .saturating_add(exec_secs);
                        }
                        _ => {
                            compute.in_progress_or_other_secs =
                                compute.in_progress_or_other_secs.saturating_add(exec_secs);
                        }
                    }
                }
            }

            // mutually exclusive run cost bucket
            let job_succeeded = current_owner_job
                .and_then(|job| job.conclusion.as_ref())
                .is_some_and(JobConclusion::is_success);
            let job_failed_or_cancelled = current_owner_job.is_some_and(|job| {
                job.conclusion
                    .as_ref()
                    .is_some_and(JobConclusion::is_failed_or_cancelled)
                    || job.completion_reason == Some(JobCompletionReason::LeaseEnded)
            }) || runner.outcome == RunnerOutcome::ReconciledBusy;

            if interrupted {
                spot_runs_cost = spot_runs_cost.saturating_add(run_cost_est);
            } else if still_starting {
                other_runs_cost = other_runs_cost.saturating_add(run_cost_est);
            } else if runner.assigned_job_id.is_none() {
                boot_or_idle_runs_cost = boot_or_idle_runs_cost.saturating_add(run_cost_est);
            } else if job_succeeded {
                successful_runs_cost = successful_runs_cost.saturating_add(run_cost_est);
            } else if job_failed_or_cancelled {
                failed_runs_cost = failed_runs_cost.saturating_add(run_cost_est);
            } else {
                other_runs_cost = other_runs_cost.saturating_add(run_cost_est);
            }

            if let Some(p) = provider {
                let acc = classes.get_mut(&(p, runner.class.clone())).unwrap();
                acc.any_answered = true;
                if job_succeeded {
                    acc.successful_jobs += 1;
                }
                if interrupted {
                    acc.spot_interruptions += 1;
                }
                if newly_counted_boot_failure {
                    acc.boot_or_provision_failures += 1;
                }
                acc.estimated_usd = acc.estimated_usd.saturating_add(run_cost_est);
                match summary.spend.actual_accrued_usd {
                    Some(actual) => acc.actual_usd = acc.actual_usd.saturating_add(actual.0),
                    None => acc.all_have_actual = false,
                }
                acc.total_vm_secs = acc.total_vm_secs.saturating_add(run_vm_secs);
                acc.wasted_infra_secs = acc.wasted_infra_secs.saturating_add(run_wasted_infra_secs);
            }
        }

        compute.wasted_infra_secs = compute
            .startup_overhead_secs
            .saturating_add(compute.teardown_overhead_secs)
            .saturating_add(compute.spot_interrupted_secs)
            .saturating_add(compute.boot_or_provision_failed_secs)
            .saturating_add(compute.idle_unassigned_secs);
        compute.productive_share_bps =
            rate_bps(compute.productive_success_secs, compute.total_vm_secs);
        compute.wasted_infra_share_bps = rate_bps(compute.wasted_infra_secs, compute.total_vm_secs);
        reliability.spot_interruption_rate_bps = rate_bps(
            reliability.spot_interruptions,
            reliability.answered_runner_vms,
        );

        unanswered.sort_by(|left, right| {
            (right.created_at, &right.run_id).cmp(&(left.created_at, &left.run_id))
        });
        let unanswered_count = unanswered.len() as u64 + missing_unasked_runs;
        let complete = unanswered_count == 0;

        let (pricing_basis, basis_note) = match (priced_runs_with_actual, priced_runs_without_actual)
        {
            (0, 0) => (
                CostBasis::NoPricedRuns,
                "No answered tracked runner runs in this window.".to_owned(),
            ),
            (_, 0) => (
                CostBasis::ActualOnly,
                "Every answered tracked runner run has actual provider pricing.".to_owned(),
            ),
            (0, _) => (
                CostBasis::EstimatedCeilingOnly,
                "Estimated from configured class hourly ceilings (for GCP Spot, ceilings are ~2x live Spot rates; live GCP billing is not queried).".to_owned(),
            ),
            (_, _) => (
                CostBasis::MixedActualAndEstimated,
                "Some runs have actual provider pricing while others (such as GCP Spot) use configured class hourly ceilings; total_actual_usd is omitted to avoid partial sums.".to_owned(),
            ),
        };
        let total_actual_usd = if complete && pricing_basis == CostBasis::ActualOnly {
            Some(Dollars(total_actual))
        } else {
            None
        };
        let cost_per_successful_job_estimated_usd =
            divide_usd(total_estimated, costed_successful_jobs).map(Dollars);
        let cost_per_successful_job_actual_usd = total_actual_usd
            .and_then(|actual| divide_usd(actual.0, costed_successful_jobs))
            .map(Dollars);

        let by_class = classes
            .into_iter()
            .map(|((provider, class), acc)| ClassMetrics {
                provider,
                class,
                runner_attempts: acc.runner_attempts,
                successful_jobs: acc.successful_jobs,
                spot_interruptions: acc.spot_interruptions,
                stockouts: acc.stockouts,
                boot_or_provision_failures: acc.boot_or_provision_failures,
                estimated_ceiling_usd: Dollars(acc.estimated_usd),
                actual_usd: (acc.any_answered && acc.all_have_actual)
                    .then_some(Dollars(acc.actual_usd)),
                total_vm_secs: acc.total_vm_secs,
                wasted_infra_secs: acc.wasted_infra_secs,
                vm_create_to_first_heartbeat: DurationStats::from_samples(
                    &acc.hb_samples,
                    acc.hb_missing,
                ),
                vm_create_to_job_pickup: DurationStats::from_samples(
                    &acc.pickup_samples,
                    acc.pickup_missing,
                ),
            })
            .collect();

        Self {
            version,
            since: Timestamp(since),
            as_of: Timestamp(until),
            repo: repo_filter.cloned(),
            provider: provider_filter,
            complete,
            timing: TimingSummary {
                queue_to_job_start: DurationStats::from_samples(
                    &queue_to_start_samples,
                    queue_to_start_missing,
                ),
                coordinator_queue_wait: DurationStats::from_samples(
                    &coord_queue_samples,
                    coord_queue_missing,
                ),
                webhook_ingest_delay: DurationStats::from_samples(
                    &ingest_delay_samples,
                    ingest_delay_missing,
                ),
                job_total_duration: DurationStats::from_samples(
                    &job_total_samples,
                    job_total_missing,
                ),
                job_execution_duration: DurationStats::from_samples(
                    &job_exec_samples,
                    job_exec_missing,
                ),
                workflow_run_wall_clock: DurationStats::from_samples(
                    &workflow_wall_samples,
                    workflow_wall_missing,
                ),
                completed_workflow_runs,
                in_progress_workflow_runs,
            },
            cold_start: ColdStartSummary {
                claim_to_provisioned: DurationStats::from_samples(
                    &claim_to_prov_samples,
                    claim_to_prov_missing,
                ),
                vm_create_to_first_heartbeat: DurationStats::from_samples(
                    &vm_to_hb_samples,
                    vm_to_hb_missing,
                ),
                vm_create_to_job_pickup: DurationStats::from_samples(
                    &vm_to_pickup_samples,
                    vm_to_pickup_missing,
                ),
                claim_to_job_pickup: DurationStats::from_samples(
                    &claim_to_pickup_samples,
                    claim_to_pickup_missing,
                ),
            },
            cost: CostSummary {
                pricing_basis,
                basis_note,
                total_estimated_ceiling_usd: Dollars(total_estimated),
                total_actual_usd,
                cost_per_successful_job_estimated_usd,
                cost_per_successful_job_actual_usd,
                cost_per_successful_job_complete: complete
                    && jobs_without_runner_metrics == 0
                    && costed_successful_jobs > 0,
                successful_job_runs_estimated_usd: Dollars(successful_runs_cost),
                failed_or_cancelled_job_runs_estimated_usd: Dollars(failed_runs_cost),
                spot_interrupted_runs_estimated_usd: Dollars(spot_runs_cost),
                boot_failed_or_idle_runs_estimated_usd: Dollars(boot_or_idle_runs_cost),
                in_progress_or_other_runs_estimated_usd: Dollars(other_runs_cost),
            },
            compute_time: compute,
            reliability,
            cache: CachePerformance {
                jobs_with_step_data,
                jobs_missing_step_data,
                jobs_with_cache_steps,
                restore_duration: DurationStats::from_samples(
                    &cache_restore_samples,
                    cache_restore_missing,
                ),
                save_duration: DurationStats::from_samples(&cache_save_samples, cache_save_missing),
                failed_cache_steps,
                hit_rate_measurable: false,
                note: "Derived from completed workflow_job webhook steps (e.g. rust-cache, actions/cache, sccache). Cache hit/miss ratio is not exposed in GitHub webhooks.".to_owned(),
            },
            by_class,
            missing_data: MissingDataSummary {
                unanswered_runs: unanswered_count,
                legacy_untracked_runs,
                legacy_untracked_estimated_usd: Dollars(legacy_untracked_micros),
                jobs_without_runner_metrics,
                runners_missing_first_heartbeat,
                jobs_missing_github_timestamps,
                jobs_missing_step_data,
                runs_without_actual_billing,
                retention_days: METRICS_RETENTION_DAYS,
            },
            unanswered,
        }
    }
}

fn runner_in_window(
    runner: &RunnerMetric,
    summary: Option<&RunSummary>,
    since: UnixMillis,
    until: UnixMillis,
) -> bool {
    if runner.claimed_at > until {
        return false;
    }
    if runner.outcome == RunnerOutcome::Active {
        return true;
    }
    if let Some(summary) = summary
        && summary.spend.ended_at.is_none_or(|ended| ended.0 >= since)
    {
        return true;
    }
    let end = runner.ended_at.unwrap_or(runner.updated_at);
    end >= since || runner.updated_at >= since
}

fn job_in_window(
    job: &JobMetric,
    runners: &BTreeMap<RunnerKey, &RunnerMetric>,
    since: UnixMillis,
    until: UnixMillis,
) -> bool {
    let start = job.effective_queued_at().unwrap_or(job.updated_at);
    if start > until {
        return false;
    }
    if !job.is_terminal() {
        return true;
    }
    if job
        .assigned_runner
        .is_some_and(|key| runners.contains_key(&key))
    {
        return true;
    }
    let end = job.effective_completed_at().unwrap_or(job.updated_at);
    end >= since || job.updated_at >= since
}

fn elapsed_rounded_secs(start: UnixMillis, end: UnixMillis) -> Option<u64> {
    if end < start {
        return None;
    }
    let ms = end.as_millis().saturating_sub(start.as_millis());
    Some(ms.saturating_add(500) / 1_000)
}

fn rate_bps(numerator: u64, denominator: u64) -> Option<u16> {
    if denominator == 0 {
        return None;
    }
    let num = u128::from(numerator);
    let den = u128::from(denominator);
    let bps = (num * 10_000 + den / 2) / den;
    Some(u16::try_from(bps.min(10_000)).unwrap_or(10_000))
}

fn divide_usd(total: MicroUsd, count: u64) -> Option<MicroUsd> {
    if count == 0 {
        return None;
    }
    let total = u128::from(total.micros());
    let count = u128::from(count);
    let per = (total + count / 2) / count;
    Some(MicroUsd::new(u64::try_from(per).unwrap_or(u64::MAX)))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, num::NonZeroU64};

    use cloudlease_core::time::UnixMillis;

    use super::{
        CacheStepSummary, CostBasis, DurationStats, GithubMetricsReport, JobConclusion, JobMetric,
        MetricsQuery, MetricsSnapshot, RunnerMetric, RunnerOutcome, StockoutAttempt,
    };
    use crate::{
        github::{
            jobs::JobCompletionReason,
            types::{RepoSlug, RunnerLabel, WorkflowJobId, WorkflowRunId},
            webhook::WorkflowJobStep,
        },
        ids::{AppName, ClassName, RunId, RunName},
        inspect::{MachineLifecycle, RunSummary},
        money::{Dollars, MicroUsd},
        provider::ProviderName,
        spend::{IndexEntry, IndexedRun, RunAnswer, RunSpend},
        time::Timestamp,
        wire::{ReleaseReason, RunState},
    };

    const BASE: u64 = 1_795_572_000_000;

    fn at(secs: u64) -> UnixMillis {
        UnixMillis::new(BASE + secs * 1_000).unwrap()
    }

    fn job_id(n: u64) -> WorkflowJobId {
        WorkflowJobId(NonZeroU64::new(n).unwrap())
    }

    fn workflow_run_id(n: u64) -> WorkflowRunId {
        WorkflowRunId(NonZeroU64::new(n).unwrap())
    }

    fn run_id(n: u8) -> RunId {
        RunId::parse(&format!("run_{n:024x}")).unwrap()
    }

    fn make_entry(
        id: &RunId,
        class: &str,
        provider: ProviderName,
        created_secs: u64,
    ) -> IndexEntry {
        IndexEntry {
            run: IndexedRun {
                run_id: id.clone(),
                app: AppName::parse("github-actions").unwrap(),
                name: RunName::parse("gh-warpspec-1").unwrap(),
                class: ClassName::parse(class).unwrap(),
                provider,
                created_at: at(created_secs),
                deadline_at: at(created_secs + 3600),
            },
            ended_at: None,
        }
    }

    fn make_summary(
        entry: &IndexEntry,
        accrued_micros: u64,
        actual_micros: Option<u64>,
        machine: MachineLifecycle,
    ) -> RunSummary {
        RunSummary {
            cpu_checks: Default::default(),
            machines: vec![machine],
            spend: RunSpend {
                run_id: entry.run.run_id.clone(),
                app: entry.run.app.clone(),
                name: entry.run.name.clone(),
                class: entry.run.class.clone(),
                provider: entry.run.provider,
                state: RunState::Released,
                created_at: Timestamp(entry.run.created_at),
                ended_at: machine.gone_at,
                accrued_usd: Dollars(MicroUsd::new(accrued_micros)),
                per_hour_usd: Dollars(MicroUsd::ZERO),
                actual_accrued_usd: actual_micros.map(|m| Dollars(MicroUsd::new(m))),
                actual_per_hour_usd: None,
            },
            deadline_at: Timestamp(entry.run.deadline_at),
            max_machines: 1,
            live_machines: 0,
            spend_cap_usd: Dollars(MicroUsd::new(25_000_000)),
        }
    }

    #[test]
    fn cache_steps_parse_restore_save_skipped_and_failures() {
        let steps = vec![
            WorkflowJobStep {
                name: "Set up job".into(),
                conclusion: Some("success".into()),
                started_at: Some(Timestamp(at(0))),
                completed_at: Some(Timestamp(at(2))),
            },
            WorkflowJobStep {
                name: "Run Swatinem/rust-cache@d1527c8f".into(),
                conclusion: Some("success".into()),
                started_at: Some(Timestamp(at(10))),
                completed_at: Some(Timestamp(at(28))),
            },
            WorkflowJobStep {
                name: "Run cargo test".into(),
                conclusion: Some("success".into()),
                started_at: Some(Timestamp(at(28))),
                completed_at: Some(Timestamp(at(120))),
            },
            WorkflowJobStep {
                name: "Post Run Swatinem/rust-cache@d1527c8f".into(),
                conclusion: Some("failure".into()),
                started_at: Some(Timestamp(at(120))),
                completed_at: Some(Timestamp(at(134))),
            },
            WorkflowJobStep {
                name: "Run actions/cache@v4".into(),
                conclusion: Some("skipped".into()),
                started_at: Some(Timestamp(at(134))),
                completed_at: Some(Timestamp(at(134))),
            },
        ];
        let parsed = CacheStepSummary::from_steps(&steps);
        assert!(parsed.steps_observed);
        assert_eq!(parsed.restore_steps, 2);
        assert_eq!(parsed.save_steps, 1);
        assert_eq!(parsed.failed_steps, 1);
        assert_eq!(parsed.restore_secs, Some(18));
        assert_eq!(parsed.save_secs, Some(14));
    }

    #[test]
    fn duration_stats_computes_percentiles_and_mean() {
        let stats = DurationStats::from_samples(&[10, 20, 30, 40, 100], 2);
        assert_eq!(stats.samples, 5);
        assert_eq!(stats.missing, 2);
        assert_eq!(stats.p50_secs, Some(30));
        assert_eq!(stats.p90_secs, Some(100));
        assert_eq!(stats.p95_secs, Some(100));
        assert_eq!(stats.max_secs, Some(100));
        assert_eq!(stats.mean_secs, Some(40));
    }

    #[test]
    fn report_accounts_for_spot_interruption_retries_cold_start_and_cost_per_success() {
        let repo = RepoSlug::parse("praveenperera/warpspec").unwrap();
        let label = RunnerLabel::parse("cloudlease-8c").unwrap();
        let class_8c = ClassName::parse("gcp-8c").unwrap();
        let class_16c = ClassName::parse("gcp-16c").unwrap();
        let run_interrupted = run_id(1);
        let run_success = run_id(2);
        let run_legacy = run_id(3);

        let mut class_providers = BTreeMap::new();
        class_providers.insert(class_8c.clone(), ProviderName::Gcp);
        class_providers.insert(class_16c.clone(), ProviderName::Gcp);
        let mut label_primary = BTreeMap::new();
        label_primary.insert(label.clone(), class_8c.clone());

        // Job 100: first attempt (100,1) interrupted by Spot at t=150s; second attempt (100,2)
        // succeeds at t=360s with cache restore 12s and save 8s.
        let job_100 = JobMetric {
            job_id: job_id(100),
            repo: repo.clone(),
            workflow_run_id: Some(workflow_run_id(500)),
            label: Some(label.clone()),
            initial_class: Some(class_8c.clone()),
            queued_at: Some(at(2)),
            github_created_at: Some(at(0)),
            first_claimed_at: Some(at(5)),
            started_at: Some(at(240)),
            github_started_at: Some(at(240)),
            completed_at: Some(at(360)),
            github_completed_at: Some(at(360)),
            conclusion: Some(JobConclusion::Success),
            completion_reason: Some(JobCompletionReason::WebhookCompleted),
            assigned_runner: Some((job_id(100), 2)),
            attempts: 2,
            stockout_fallbacks: 1,
            requeued_after_loss: 1,
            cache: Some(CacheStepSummary {
                steps_observed: true,
                restore_secs: Some(12),
                save_secs: Some(8),
                restore_steps: 1,
                save_steps: 1,
                failed_steps: 0,
            }),
            updated_at: at(360),
        };

        let runner_1 = RunnerMetric {
            key: (job_id(100), 1),
            repo: repo.clone(),
            label: label.clone(),
            class: class_8c.clone(),
            run_id: run_interrupted.clone(),
            stockout_attempts: vec![StockoutAttempt {
                class: class_16c.clone(),
                run_id: run_id(99),
            }],
            run_created: true,
            claimed_at: at(5),
            registered_at: Some(at(8)),
            provisioned_at: Some(at(15)),
            assigned_job_id: Some(job_id(100)),
            assigned_at: Some(at(50)),
            ended_at: Some(at(150)),
            outcome: RunnerOutcome::ReconciledBusy,
            updated_at: at(150),
        };

        let runner_2 = RunnerMetric {
            key: (job_id(100), 2),
            repo: repo.clone(),
            label: label.clone(),
            class: class_8c.clone(),
            run_id: run_success.clone(),
            stockout_attempts: vec![],
            run_created: true,
            claimed_at: at(170),
            registered_at: Some(at(173)),
            provisioned_at: Some(at(185)),
            assigned_job_id: Some(job_id(100)),
            assigned_at: Some(at(240)),
            ended_at: Some(at(360)),
            outcome: RunnerOutcome::ServedJob,
            updated_at: at(360),
        };

        let entry_1 = make_entry(&run_interrupted, "gcp-8c", ProviderName::Gcp, 10);
        let summary_1 = make_summary(
            &entry_1,
            20_000, // $0.020000 ceiling
            None,
            MachineLifecycle {
                created_at: Timestamp(at(10)),
                first_renewed_at: Some(Timestamp(at(40))), // 30s to heartbeat
                release_reason: Some(ReleaseReason::Interrupted),
                released_at: Some(Timestamp(at(150))),
                gone_at: Some(Timestamp(at(150))),
                out_of_stock: false,
                elapsed_secs: 140,
            },
        );
        let entry_2 = make_entry(&run_success, "gcp-8c", ProviderName::Gcp, 180);
        let summary_2 = make_summary(
            &entry_2,
            30_000, // $0.030000 ceiling
            None,
            MachineLifecycle {
                created_at: Timestamp(at(180)),
                first_renewed_at: Some(Timestamp(at(220))), // 40s to heartbeat
                release_reason: Some(ReleaseReason::Done),
                released_at: Some(Timestamp(at(365))),
                gone_at: Some(Timestamp(at(375))), // 15s teardown after job completed at 360
                out_of_stock: false,
                elapsed_secs: 195, // 60s startup (180..240) + 120s exec (240..360) + 15s teardown (360..375)
            },
        );
        let entry_legacy = make_entry(&run_legacy, "gcp-8c", ProviderName::Gcp, 1);
        let summary_legacy = make_summary(
            &entry_legacy,
            50_000, // $0.050000 pre-deploy run
            None,
            MachineLifecycle {
                created_at: Timestamp(at(1)),
                first_renewed_at: None,
                release_reason: Some(ReleaseReason::Done),
                released_at: Some(Timestamp(at(90))),
                gone_at: Some(Timestamp(at(100))),
                out_of_stock: false,
                elapsed_secs: 99,
            },
        );

        let query = MetricsQuery::parse(
            Some(&Timestamp(at(0)).to_rfc3339()),
            None,
            Some("gcp"),
            at(500),
        )
        .unwrap();
        let snapshot = MetricsSnapshot {
            jobs: vec![job_100],
            runners: vec![runner_1, runner_2],
        };
        let report = GithubMetricsReport::build(
            "0.4.0+test".into(),
            &query,
            &snapshot,
            &class_providers,
            &label_primary,
            vec![
                (entry_1, RunAnswer::Answered(summary_1)),
                (entry_2, RunAnswer::Answered(summary_2)),
                (entry_legacy, RunAnswer::Answered(summary_legacy)),
            ],
        );

        assert!(report.complete);
        // Priority 1: queue-to-job-start (0 -> 240 = 240s)
        assert_eq!(report.timing.queue_to_job_start.p50_secs, Some(240));
        assert_eq!(report.timing.coordinator_queue_wait.p50_secs, Some(3));
        assert_eq!(report.timing.webhook_ingest_delay.p50_secs, Some(2));
        // Priority 2: total CI duration (0 -> 360 = 360s, workflow run wall clock = 360s)
        assert_eq!(report.timing.job_total_duration.p50_secs, Some(360));
        assert_eq!(report.timing.job_execution_duration.p50_secs, Some(120));
        assert_eq!(report.timing.workflow_run_wall_clock.p50_secs, Some(360));
        assert_eq!(report.timing.completed_workflow_runs, 1);

        // Priority 3: cost per successful job includes BOTH interrupted ($0.02) and successful ($0.03) = $0.05
        // and does NOT mix the $0.05 legacy pre-deploy run into the tracked denominator
        assert_eq!(report.cost.pricing_basis, CostBasis::EstimatedCeilingOnly);
        assert_eq!(
            report.cost.total_estimated_ceiling_usd.0,
            MicroUsd::new(50_000)
        );
        assert_eq!(report.cost.total_actual_usd, None);
        assert_eq!(
            report.cost.cost_per_successful_job_estimated_usd,
            Some(Dollars(MicroUsd::new(50_000)))
        );
        assert_eq!(
            report.cost.spot_interrupted_runs_estimated_usd.0,
            MicroUsd::new(20_000)
        );
        assert_eq!(
            report.cost.successful_job_runs_estimated_usd.0,
            MicroUsd::new(30_000)
        );
        assert!(report.cost.cost_per_successful_job_complete);

        // Cold start: heartbeats 30s and 40s
        assert_eq!(report.cold_start.vm_create_to_first_heartbeat.samples, 2);
        assert_eq!(
            report.cold_start.vm_create_to_first_heartbeat.p50_secs,
            Some(30)
        );
        assert_eq!(
            report.cold_start.vm_create_to_first_heartbeat.max_secs,
            Some(40)
        );

        // Reliability & retries
        assert_eq!(report.reliability.successful_jobs, 1);
        assert_eq!(report.reliability.spot_interruptions, 1);
        assert_eq!(report.reliability.answered_runner_vms, 2);
        assert_eq!(report.reliability.spot_interruption_rate_bps, Some(5_000));
        assert_eq!(report.reliability.jobs_with_retries, 1);
        assert_eq!(report.reliability.total_retry_attempts, 1);
        assert_eq!(report.reliability.stockout_fallbacks, 1);
        assert_eq!(report.reliability.requeued_after_executor_loss, 1);

        // Compute time accounting: 140s interrupted + (60s startup + 120s productive + 15s teardown) = 335s
        assert_eq!(report.compute_time.total_vm_secs, 335);
        assert_eq!(report.compute_time.productive_success_secs, 120);
        assert_eq!(report.compute_time.spot_interrupted_secs, 140);
        assert_eq!(report.compute_time.startup_overhead_secs, 60);
        assert_eq!(report.compute_time.teardown_overhead_secs, 15);
        assert_eq!(report.compute_time.wasted_infra_secs, 215);
        assert_eq!(
            report.compute_time.productive_success_secs + report.compute_time.wasted_infra_secs,
            report.compute_time.total_vm_secs
        );

        // Cache & missing data
        assert_eq!(report.cache.jobs_with_cache_steps, 1);
        assert_eq!(report.cache.restore_duration.p50_secs, Some(12));
        assert_eq!(report.cache.save_duration.p50_secs, Some(8));
        assert!(!report.cache.hit_rate_measurable);
        assert_eq!(report.missing_data.legacy_untracked_runs, 1);
        assert_eq!(
            report.missing_data.legacy_untracked_estimated_usd.0,
            MicroUsd::new(50_000)
        );
        assert_eq!(report.missing_data.runs_without_actual_billing, 2);
    }

    #[test]
    fn unanswered_run_marks_report_and_cost_per_success_incomplete() {
        let repo = RepoSlug::parse("praveenperera/warpspec").unwrap();
        let label = RunnerLabel::parse("cloudlease-8c").unwrap();
        let class_8c = ClassName::parse("gcp-8c").unwrap();
        let id = run_id(9);
        let mut class_providers = BTreeMap::new();
        class_providers.insert(class_8c.clone(), ProviderName::Gcp);

        let job = JobMetric {
            job_id: job_id(200),
            repo: repo.clone(),
            workflow_run_id: Some(workflow_run_id(600)),
            label: Some(label.clone()),
            initial_class: Some(class_8c.clone()),
            queued_at: Some(at(0)),
            github_created_at: None,
            first_claimed_at: Some(at(2)),
            started_at: Some(at(30)),
            github_started_at: None,
            completed_at: Some(at(90)),
            github_completed_at: None,
            conclusion: Some(JobConclusion::Success),
            completion_reason: Some(JobCompletionReason::WebhookCompleted),
            assigned_runner: Some((job_id(200), 1)),
            attempts: 1,
            stockout_fallbacks: 0,
            requeued_after_loss: 0,
            cache: None,
            updated_at: at(90),
        };
        let runner = RunnerMetric {
            key: (job_id(200), 1),
            repo,
            label,
            class: class_8c,
            run_id: id.clone(),
            stockout_attempts: vec![],
            run_created: true,
            claimed_at: at(2),
            registered_at: Some(at(4)),
            provisioned_at: Some(at(10)),
            assigned_job_id: Some(job_id(200)),
            assigned_at: Some(at(30)),
            ended_at: Some(at(90)),
            outcome: RunnerOutcome::ServedJob,
            updated_at: at(90),
        };
        let entry = make_entry(&id, "gcp-8c", ProviderName::Gcp, 5);
        let query =
            MetricsQuery::parse(Some(&Timestamp(at(0)).to_rfc3339()), None, None, at(120)).unwrap();
        let report = GithubMetricsReport::build(
            "0.4.0+test".into(),
            &query,
            &MetricsSnapshot {
                jobs: vec![job],
                runners: vec![runner],
            },
            &class_providers,
            &BTreeMap::new(),
            vec![(entry, RunAnswer::Unanswered("timeout".into()))],
        );

        assert!(!report.complete);
        assert!(!report.cost.cost_per_successful_job_complete);
        assert_eq!(report.missing_data.unanswered_runs, 1);
        assert_eq!(report.missing_data.jobs_missing_github_timestamps, 1);
        assert_eq!(report.missing_data.jobs_missing_step_data, 1);
        assert_eq!(report.unanswered.len(), 1);
    }

    #[test]
    fn uncosted_pre_deploy_success_never_reports_zero_complete_cost() {
        let repo = RepoSlug::parse("praveenperera/warpspec").unwrap();
        let label = RunnerLabel::parse("cloudlease-8c").unwrap();
        let class_8c = ClassName::parse("gcp-8c").unwrap();
        let legacy_run = run_id(21);
        let mut class_providers = BTreeMap::new();
        class_providers.insert(class_8c.clone(), ProviderName::Gcp);

        // Completed job whose runner started before metrics tracking was deployed
        let job = JobMetric {
            job_id: job_id(300),
            repo,
            workflow_run_id: Some(workflow_run_id(700)),
            label: Some(label),
            initial_class: Some(class_8c),
            queued_at: None,
            github_created_at: Some(at(0)),
            first_claimed_at: None,
            started_at: None,
            github_started_at: Some(at(20)),
            completed_at: Some(at(90)),
            github_completed_at: Some(at(90)),
            conclusion: Some(JobConclusion::Success),
            completion_reason: Some(JobCompletionReason::WebhookCompleted),
            assigned_runner: Some((job_id(300), 1)),
            attempts: 0,
            stockout_fallbacks: 0,
            requeued_after_loss: 0,
            cache: None,
            updated_at: at(90),
        };
        let entry = make_entry(&legacy_run, "gcp-8c", ProviderName::Gcp, 1);
        let summary = make_summary(
            &entry,
            25_000,
            None,
            MachineLifecycle {
                created_at: Timestamp(at(1)),
                first_renewed_at: None,
                release_reason: Some(ReleaseReason::Done),
                released_at: Some(Timestamp(at(90))),
                gone_at: Some(Timestamp(at(95))),
                out_of_stock: false,
                elapsed_secs: 94,
            },
        );
        let query =
            MetricsQuery::parse(Some(&Timestamp(at(0)).to_rfc3339()), None, None, at(120)).unwrap();
        let report = GithubMetricsReport::build(
            "0.4.0+test".into(),
            &query,
            &MetricsSnapshot {
                jobs: vec![job],
                runners: vec![],
            },
            &class_providers,
            &BTreeMap::new(),
            vec![(entry, RunAnswer::Answered(summary))],
        );

        assert_eq!(report.reliability.successful_jobs, 1);
        assert_eq!(report.missing_data.jobs_without_runner_metrics, 1);
        assert_eq!(report.missing_data.legacy_untracked_runs, 1);
        assert_eq!(report.cost.cost_per_successful_job_estimated_usd, None);
        assert!(!report.cost.cost_per_successful_job_complete);
    }

    #[test]
    fn healthy_starting_vm_and_cross_provider_stockout_are_attributed_accurately() {
        let repo = RepoSlug::parse("praveenperera/warpspec").unwrap();
        let label = RunnerLabel::parse("cloudlease-32c").unwrap();
        let gcp_class = ClassName::parse("gcp-spot").unwrap();
        let aws_class = ClassName::parse("spot").unwrap();
        let gcp_stockout_run = run_id(31);
        let aws_active_run = run_id(32);

        let mut class_providers = BTreeMap::new();
        class_providers.insert(gcp_class.clone(), ProviderName::Gcp);
        class_providers.insert(aws_class.clone(), ProviderName::Aws);

        let runner = RunnerMetric {
            key: (job_id(400), 1),
            repo: repo.clone(),
            label,
            class: aws_class.clone(),
            run_id: aws_active_run.clone(),
            stockout_attempts: vec![StockoutAttempt {
                class: gcp_class.clone(),
                run_id: gcp_stockout_run,
            }],
            run_created: true,
            claimed_at: at(10),
            registered_at: Some(at(12)),
            provisioned_at: Some(at(20)),
            assigned_job_id: None,
            assigned_at: None,
            ended_at: None,
            outcome: RunnerOutcome::Active,
            updated_at: at(20),
        };
        let aws_entry = make_entry(&aws_active_run, "spot", ProviderName::Aws, 15);
        let aws_summary = make_summary(
            &aws_entry,
            10_000,
            None,
            MachineLifecycle {
                created_at: Timestamp(at(15)),
                first_renewed_at: None,
                release_reason: None,
                released_at: None,
                gone_at: None,
                out_of_stock: false,
                elapsed_secs: 25,
            },
        );
        // window starts AFTER runner.updated_at (t=30) while runner is still active!
        let query_all =
            MetricsQuery::parse(Some(&Timestamp(at(30)).to_rfc3339()), None, None, at(40)).unwrap();
        let report_all = GithubMetricsReport::build(
            "0.4.0+test".into(),
            &query_all,
            &MetricsSnapshot {
                jobs: vec![],
                runners: vec![runner.clone()],
            },
            &class_providers,
            &BTreeMap::new(),
            vec![(aws_entry.clone(), RunAnswer::Answered(aws_summary.clone()))],
        );

        // healthy starting VM is NOT a boot failure and NOT wasted infra
        assert_eq!(report_all.reliability.boot_or_provision_failures, 0);
        assert_eq!(report_all.compute_time.boot_or_provision_failed_secs, 0);
        assert_eq!(report_all.compute_time.wasted_infra_secs, 0);
        assert_eq!(report_all.compute_time.in_progress_or_other_secs, 25);
        assert_eq!(
            report_all.cost.boot_failed_or_idle_runs_estimated_usd.0,
            MicroUsd::ZERO
        );
        assert_eq!(
            report_all.cost.in_progress_or_other_runs_estimated_usd.0,
            MicroUsd::new(10_000)
        );
        assert_eq!(report_all.missing_data.runners_missing_first_heartbeat, 0);

        // stockout credited to gcp-spot, NOT aws spot
        let gcp_row = report_all
            .by_class
            .iter()
            .find(|c| c.class == gcp_class)
            .unwrap();
        let aws_row = report_all
            .by_class
            .iter()
            .find(|c| c.class == aws_class)
            .unwrap();
        assert_eq!(gcp_row.stockouts, 1);
        assert_eq!(aws_row.stockouts, 0);

        // --provider gcp still shows the GCP stockout!
        let query_gcp = MetricsQuery::parse(
            Some(&Timestamp(at(30)).to_rfc3339()),
            None,
            Some("gcp"),
            at(40),
        )
        .unwrap();
        let report_gcp = GithubMetricsReport::build(
            "0.4.0+test".into(),
            &query_gcp,
            &MetricsSnapshot {
                jobs: vec![],
                runners: vec![runner],
            },
            &class_providers,
            &BTreeMap::new(),
            vec![(aws_entry, RunAnswer::Answered(aws_summary))],
        );
        assert_eq!(report_gcp.reliability.stockout_fallbacks, 1);
        assert_eq!(report_gcp.by_class.len(), 1);
        assert_eq!(report_gcp.by_class[0].class, gcp_class);
        assert_eq!(report_gcp.by_class[0].stockouts, 1);
    }
}
