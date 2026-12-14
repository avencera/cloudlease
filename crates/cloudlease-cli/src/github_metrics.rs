//! `cloudlease report github`: GitHub Actions ephemeral runner metrics report

use std::fmt::Write as _;

use clap::Args as ClapArgs;
use cloudlease_core::time::UnixMillis;
use cloudlease_machines::{
    github::{
        metrics::{CostBasis, DurationStats, GithubMetricsReport},
        types::RepoSlug,
    },
    money::Dollars,
    provider::ProviderName,
};
use serde::Serialize;

use crate::{
    CliError,
    config::{Absent, Endpoint, MachinesAccess, MachinesRole},
    http::Reader,
    machines::{
        MachinesOutput, Since, parse_provider, parse_since, read_error, usd, write_unanswered,
    },
    report::{Report, table},
};

/// Arguments for `cloudlease report github`
#[derive(Clone, Debug, ClapArgs)]
pub struct GithubReportArgs {
    /// Start time as RFC 3339 or a duration ago such as 24h or 7d (default 7d)
    #[arg(long, default_value = "7d", value_parser = parse_since)]
    pub since: Since,
    /// Only jobs and runners for this repository (`owner/repo`)
    #[arg(long, value_name = "OWNER/REPO", value_parser = parse_repo)]
    pub repo: Option<RepoSlug>,
    /// Only runners of this provider: digitalocean, phoenixnap, latitude, aws or gcp
    #[arg(long, value_name = "PROVIDER", value_parser = parse_provider)]
    pub provider: Option<ProviderName>,
}

fn parse_repo(raw: &str) -> Result<RepoSlug, String> {
    RepoSlug::parse(raw).map_err(|error| format!("invalid repository {raw:?}: {error}"))
}

#[derive(Serialize)]
pub(crate) struct GithubMetricsOutput {
    endpoint: Endpoint,
    #[serde(flatten)]
    report: GithubMetricsReport,
}

pub(crate) fn read(
    args: &GithubReportArgs,
    access: &MachinesAccess,
    now: UnixMillis,
) -> Result<MachinesOutput, CliError> {
    let endpoint = &access.endpoint;
    let token = match access.tokens.operator() {
        Ok(token) => token,
        Err(Absent::Broken(error)) => return Err(CliError::usage(error.clone())),
        Err(Absent::Unset) => {
            return Err(CliError::usage(format!(
                "`cloudlease report github` reads GET /v1/github/metrics on {endpoint}, which \
                 needs the machines operator token, and only a client token is configured: set \
                 CLOUDLEASE_MACHINES_OPERATOR_TOKEN or operator_token_file under [machines]."
            )));
        }
    };
    let since = args.since.resolve(now);
    let mut url = endpoint
        .join("/v1/github/metrics")
        .map_err(CliError::internal)?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("since", &since.to_rfc3339());
        if let Some(repo) = &args.repo {
            pairs.append_pair("repo", repo.as_str());
        }
        if let Some(provider) = args.provider {
            pairs.append_pair("provider", provider.as_str());
        }
    }
    let reader = Reader::new().map_err(CliError::internal)?;
    let report: GithubMetricsReport = reader.get_json(url, Some(token)).map_err(|failure| {
        read_error(
            endpoint,
            "/v1/github/metrics",
            MachinesRole::Operator,
            &failure,
        )
    })?;
    Ok(MachinesOutput::GithubMetrics(Box::new(
        GithubMetricsOutput {
            endpoint: endpoint.clone(),
            report,
        },
    )))
}

impl Report for GithubMetricsOutput {
    fn write_text(&self, out: &mut String) {
        let r = &self.report;
        let mut scope_parts = Vec::new();
        if let Some(repo) = &r.repo {
            scope_parts.push(format!("repo={repo}"));
        }
        if let Some(provider) = r.provider {
            scope_parts.push(format!("provider={provider}"));
        }
        let scope = if scope_parts.is_empty() {
            String::new()
        } else {
            format!(" | {}", scope_parts.join(" "))
        };
        let _ = writeln!(
            out,
            "GitHub Actions runner metrics ({} to {}){scope} | worker {}",
            r.since.to_rfc3339(),
            r.as_of.to_rfc3339(),
            r.version
        );
        write_unanswered(out, r.complete, &r.unanswered);

        // Priority 1 & 2: Queue-to-start and Total CI duration
        let _ = writeln!(out, "\nTiming (queue-to-start & total CI duration):");
        let timing_rows = vec![
            vec!["METRIC".into(), "SUMMARY".into()],
            vec![
                "Queue -> job start".into(),
                fmt_stats(&r.timing.queue_to_job_start),
            ],
            vec![
                "  Coordinator queue wait".into(),
                fmt_stats(&r.timing.coordinator_queue_wait),
            ],
            vec![
                "  Webhook ingest delay".into(),
                fmt_stats(&r.timing.webhook_ingest_delay),
            ],
            vec![
                "Total job duration (queue -> complete)".into(),
                fmt_stats(&r.timing.job_total_duration),
            ],
            vec![
                "Job execution (start -> complete)".into(),
                fmt_stats(&r.timing.job_execution_duration),
            ],
            vec![
                format!(
                    "Workflow run wall clock ({} done, {} active)",
                    r.timing.completed_workflow_runs, r.timing.in_progress_workflow_runs
                ),
                fmt_stats(&r.timing.workflow_run_wall_clock),
            ],
        ];
        table(out, &timing_rows);

        // Priority 3: Cost per successful job
        let _ = writeln!(out, "\nCost per successful job:");
        let basis_label = match r.cost.pricing_basis {
            CostBasis::NoPricedRuns => "no priced runs",
            CostBasis::EstimatedCeilingOnly => "ESTIMATED CEILING ONLY",
            CostBasis::ActualOnly => "ACTUAL",
            CostBasis::MixedActualAndEstimated => "MIXED (actual + estimated ceiling)",
        };
        let _ = writeln!(out, "  Pricing basis: {basis_label}");
        let _ = writeln!(out, "  Note: {}", r.cost.basis_note);
        let cost_per_success_est = match r.cost.cost_per_successful_job_estimated_usd {
            Some(amount) => {
                let suffix = if r.cost.cost_per_successful_job_complete {
                    ""
                } else {
                    " (incomplete)"
                };
                format!("{}{suffix}", usd(amount))
            }
            None if r.reliability.successful_jobs > 0 => "- (no costed successful jobs)".to_owned(),
            None => "- (no successful jobs)".to_owned(),
        };
        let cost_per_success_act = match r.cost.cost_per_successful_job_actual_usd {
            Some(amount) => usd(amount),
            None => "- (not available)".to_owned(),
        };
        let cost_rows = vec![
            vec![
                "COST COMPONENT".into(),
                "EST. CEILING".into(),
                "ACTUAL".into(),
            ],
            vec![
                "Cost / successful job (all attempts + waste)".into(),
                cost_per_success_est,
                cost_per_success_act,
            ],
            vec![
                "Total tracked runner spend".into(),
                usd(r.cost.total_estimated_ceiling_usd),
                fmt_opt_usd(r.cost.total_actual_usd),
            ],
            vec![
                "  Successful job runs (incl. startup & teardown)".into(),
                usd(r.cost.successful_job_runs_estimated_usd),
                "-".into(),
            ],
            vec![
                "  Failed or cancelled job runs".into(),
                usd(r.cost.failed_or_cancelled_job_runs_estimated_usd),
                "-".into(),
            ],
            vec![
                "  Spot-interrupted runs".into(),
                usd(r.cost.spot_interrupted_runs_estimated_usd),
                "-".into(),
            ],
            vec![
                "  Boot-failed or idle-cancelled runs".into(),
                usd(r.cost.boot_failed_or_idle_runs_estimated_usd),
                "-".into(),
            ],
            vec![
                "  In-progress or other runs".into(),
                usd(r.cost.in_progress_or_other_runs_estimated_usd),
                "-".into(),
            ],
        ];
        table(out, &cost_rows);

        // VM Cold Start waterfall
        let _ = writeln!(out, "\nVM cold start:");
        let cold_rows = vec![
            vec!["STAGE".into(), "SUMMARY".into()],
            vec![
                "Claim -> VM provisioned".into(),
                fmt_stats(&r.cold_start.claim_to_provisioned),
            ],
            vec![
                "VM create -> first heartbeat".into(),
                fmt_stats(&r.cold_start.vm_create_to_first_heartbeat),
            ],
            vec![
                "VM create -> job pickup".into(),
                fmt_stats(&r.cold_start.vm_create_to_job_pickup),
            ],
            vec![
                "Claim -> job pickup (end-to-end)".into(),
                fmt_stats(&r.cold_start.claim_to_job_pickup),
            ],
        ];
        table(out, &cold_rows);

        // Reliability: Spot interruptions & retries
        let rel = &r.reliability;
        let _ = writeln!(out, "\nReliability, Spot interruptions & retries:");
        let _ = writeln!(
            out,
            "  Jobs: {} total ({} succeeded, {} failed, {} cancelled, {} other done, {} running, {} waiting, {} policy-rejected, {} queue-expired)",
            rel.total_jobs,
            rel.successful_jobs,
            rel.failed_jobs,
            rel.cancelled_jobs,
            rel.other_completed_jobs,
            rel.in_progress_jobs,
            rel.waiting_jobs,
            rel.policy_rejected_jobs,
            rel.queue_expired_jobs,
        );
        let _ = writeln!(
            out,
            "  Spot interruptions: {} / {} answered VMs ({})",
            rel.spot_interruptions,
            rel.answered_runner_vms,
            fmt_bps(rel.spot_interruption_rate_bps),
        );
        let _ = writeln!(
            out,
            "  Retries: {} jobs retried | {} extra claims | {} stockout fallbacks | {} re-queued after executor loss | {} boot/provision failures | {} idle-cancelled",
            rel.jobs_with_retries,
            rel.total_retry_attempts,
            rel.stockout_fallbacks,
            rel.requeued_after_executor_loss,
            rel.boot_or_provision_failures,
            rel.idle_canceled_runners,
        );

        // Wasted compute time
        let ct = &r.compute_time;
        let _ = writeln!(out, "\nCompute time breakdown:");
        let compute_rows = vec![
            vec!["BUCKET".into(), "DURATION".into(), "SHARE".into()],
            vec![
                "Productive (successful job exec)".into(),
                fmt_duration(ct.productive_success_secs),
                fmt_bps(ct.productive_share_bps),
            ],
            vec![
                "Infra overhead & waste (total)".into(),
                fmt_duration(ct.wasted_infra_secs),
                fmt_bps(ct.wasted_infra_share_bps),
            ],
            vec![
                "  Startup overhead (VM create -> pickup)".into(),
                fmt_duration(ct.startup_overhead_secs),
                "-".into(),
            ],
            vec![
                "  Teardown overhead (job end -> VM gone)".into(),
                fmt_duration(ct.teardown_overhead_secs),
                "-".into(),
            ],
            vec![
                "  Spot-interrupted VMs".into(),
                fmt_duration(ct.spot_interrupted_secs),
                "-".into(),
            ],
            vec![
                "  Boot/provision failed VMs".into(),
                fmt_duration(ct.boot_or_provision_failed_secs),
                "-".into(),
            ],
            vec![
                "  Idle unassigned VMs".into(),
                fmt_duration(ct.idle_unassigned_secs),
                "-".into(),
            ],
            vec![
                "Failed or cancelled job exec".into(),
                fmt_duration(ct.failed_or_cancelled_job_secs),
                "-".into(),
            ],
            vec![
                "In-progress or other exec".into(),
                fmt_duration(ct.in_progress_or_other_secs),
                "-".into(),
            ],
            vec![
                "Total VM compute time".into(),
                fmt_duration(ct.total_vm_secs),
                if ct.total_vm_secs > 0 {
                    "100.0%".into()
                } else {
                    "-".into()
                },
            ],
        ];
        table(out, &compute_rows);

        // Cache performance
        let cache = &r.cache;
        let _ = writeln!(out, "\nCache performance:");
        let _ = writeln!(
            out,
            "  Completed jobs with step data: {} ({} with cache steps, {} missing step data) | failed cache steps: {}",
            cache.jobs_with_step_data,
            cache.jobs_with_cache_steps,
            cache.jobs_missing_step_data,
            cache.failed_cache_steps,
        );
        let _ = writeln!(
            out,
            "  Cache restore step: {}",
            fmt_stats(&cache.restore_duration)
        );
        let _ = writeln!(
            out,
            "  Cache save step:    {}",
            fmt_stats(&cache.save_duration)
        );
        let _ = writeln!(
            out,
            "  Cache hit/miss ratio: {}",
            if cache.hit_rate_measurable {
                "measurable"
            } else {
                "not measurable from GitHub webhooks"
            }
        );

        // Per-class breakdown
        if !r.by_class.is_empty() {
            let _ = writeln!(out, "\nBy machine class:");
            let mut rows: Vec<Vec<String>> = vec![vec![
                "PROVIDER".into(),
                "CLASS".into(),
                "ATTEMPTS".into(),
                "OK".into(),
                "SPOT INT".into(),
                "STOCKOUT".into(),
                "EST. CEIL".into(),
                "ACTUAL".into(),
                "VM TIME".into(),
                "INFRA WASTE".into(),
                "BOOT->HB P50".into(),
                "BOOT->JOB P50".into(),
            ]];
            rows.extend(r.by_class.iter().map(|c| {
                vec![
                    c.provider.to_string(),
                    c.class.as_str().to_owned(),
                    c.runner_attempts.to_string(),
                    c.successful_jobs.to_string(),
                    c.spot_interruptions.to_string(),
                    c.stockouts.to_string(),
                    usd(c.estimated_ceiling_usd),
                    fmt_opt_usd(c.actual_usd),
                    fmt_duration(c.total_vm_secs),
                    fmt_duration(c.wasted_infra_secs),
                    fmt_opt_duration(c.vm_create_to_first_heartbeat.p50_secs),
                    fmt_opt_duration(c.vm_create_to_job_pickup.p50_secs),
                ]
            }));
            table(out, &rows);
        }

        // Missing & estimated data
        let md = &r.missing_data;
        let _ = writeln!(out, "\nMissing & estimated data:");
        let _ = writeln!(
            out,
            "  Unanswered run objects:          {}",
            md.unanswered_runs
        );
        let _ = writeln!(
            out,
            "  Legacy pre-metrics runs:         {} (separate est. ceiling {}, excluded from cost/job)",
            md.legacy_untracked_runs,
            usd(md.legacy_untracked_estimated_usd)
        );
        let _ = writeln!(
            out,
            "  Jobs without runner metrics:     {} (excluded from cost/job)",
            md.jobs_without_runner_metrics
        );
        let _ = writeln!(
            out,
            "  Runs without actual billing:     {} (estimated class ceilings only)",
            md.runs_without_actual_billing
        );
        let _ = writeln!(
            out,
            "  Runners missing first heartbeat: {}",
            md.runners_missing_first_heartbeat
        );
        let _ = writeln!(
            out,
            "  Jobs missing GitHub timestamps:  {}",
            md.jobs_missing_github_timestamps
        );
        let _ = writeln!(
            out,
            "  Jobs missing step data:          {}",
            md.jobs_missing_step_data
        );
        let _ = writeln!(
            out,
            "  Coordinator metrics retention:   {} days",
            md.retention_days
        );
    }
}

fn fmt_opt_usd(amount: Option<Dollars>) -> String {
    amount.map_or_else(|| "-".to_owned(), usd)
}

fn fmt_bps(bps: Option<u16>) -> String {
    match bps {
        Some(value) => format!("{}.{}%", value / 100, (value % 100) / 10),
        None => "-".to_owned(),
    }
}

fn fmt_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        let m = secs / 60;
        let s = secs % 60;
        if s == 0 {
            format!("{m}m")
        } else {
            format!("{m}m{s}s")
        }
    } else {
        let h = secs / 3_600;
        let m = (secs % 3_600) / 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{m}m")
        }
    }
}

fn fmt_opt_duration(secs: Option<u64>) -> String {
    secs.map_or_else(|| "-".to_owned(), fmt_duration)
}

fn fmt_stats(stats: &DurationStats) -> String {
    if stats.samples == 0 {
        return if stats.missing > 0 {
            format!("no data ({} missing)", stats.missing)
        } else {
            "no data".to_owned()
        };
    }
    let missing_note = if stats.missing > 0 {
        format!(", {} missing", stats.missing)
    } else {
        String::new()
    };
    format!(
        "p50 {} | p90 {} | p95 {} | max {} | mean {} ({} samples{missing_note})",
        fmt_opt_duration(stats.p50_secs),
        fmt_opt_duration(stats.p90_secs),
        fmt_opt_duration(stats.p95_secs),
        fmt_opt_duration(stats.max_secs),
        fmt_opt_duration(stats.mean_secs),
        stats.samples,
    )
}
