//! Saved Linux host checks, scoped to a run and an individual lease

use std::{collections::BTreeMap, fmt::Write as _};

use cloudlease_machines::{
    cpu::CpuCheck,
    ids::{AppName, ClassName, MachineId, RunId, RunName},
    inspect::{AccessScope, ClassesReport, RunFilter},
    provider::ProviderName,
    spend::UnansweredRun,
    time::Timestamp,
    wire::RunState,
};
use serde::Serialize;

use crate::{
    CliError,
    config::MachinesAccess,
    http::Reader,
    machines::{MachinesOutput, read_classes, read_runs, write_unanswered},
    report::Report,
};

mod sizing;
use sizing::Advice;

const EMPTY: &str = "No saved checks in this window. Try a longer --since or run cloudlease report usage --seconds 30 --save during a leased job.";

#[derive(Clone, Copy, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum View {
    History,
    Sizing,
}

#[derive(Serialize)]
pub(crate) struct Saved {
    scope: View,
    auth_scope: AccessScope,
    since: Timestamp,
    as_of: Timestamp,
    complete: bool,
    unanswered: Vec<UnansweredRun>,
    runs_answered: usize,
    runs_with_checks: usize,
    possibly_truncated_runs: Vec<RunId>,
    check_count: usize,
    leases: Vec<Lease>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_step: Option<&'static str>,
}

#[derive(Serialize)]
struct Lease {
    run_id: RunId,
    name: RunName,
    app: AppName,
    class: ClassName,
    provider: ProviderName,
    state: RunState,
    lease_id: MachineId,
    checks: Vec<CpuCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sizing: Option<Advice>,
}

pub(crate) fn read(
    access: &MachinesAccess,
    since: Timestamp,
    view: View,
) -> Result<MachinesOutput, CliError> {
    let reader = Reader::new().map_err(CliError::internal)?;
    let filter = RunFilter::All { since };
    let report = read_runs(&reader, access, filter)?;
    if report.filter != filter || report.as_of < since {
        return Err(CliError::Unavailable {
            message: "Machines returned a different time window. Retry the report.".into(),
        });
    }
    let complete = report.complete && report.unanswered.is_empty();
    let mut saved = Saved {
        scope: view,
        auth_scope: report.scope,
        since,
        as_of: report.as_of,
        complete,
        unanswered: report.unanswered,
        runs_answered: report.runs.len(),
        runs_with_checks: 0,
        possibly_truncated_runs: Vec::new(),
        check_count: 0,
        leases: Vec::new(),
        next_step: None,
    };
    for run in report.runs {
        let job = run.spend;
        let checks = run.cpu_checks.checks();
        if checks.len() >= 200 {
            saved.possibly_truncated_runs.push(job.run_id.clone());
        }
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for check in checks
            .iter()
            .filter(|c| (since..=report.as_of).contains(&c.recorded_at))
        {
            if check.lease_id.run != job.run_id {
                return Err(CliError::Unavailable {
                    message: "Saved check belongs to a different run".into(),
                });
            }
            groups
                .entry(check.lease_id.clone())
                .or_default()
                .push(check.clone());
        }
        saved.runs_with_checks += usize::from(!groups.is_empty());
        for (lease_id, checks) in groups {
            saved.check_count += checks.len();
            saved.leases.push(Lease {
                run_id: job.run_id.clone(),
                name: job.name.clone(),
                app: job.app.clone(),
                class: job.class.clone(),
                provider: job.provider,
                state: job.state,
                lease_id,
                checks,
                sizing: None,
            });
        }
    }
    if saved.leases.is_empty() {
        saved.next_step = Some(EMPTY);
    } else if view == View::Sizing {
        // only the AWS catalog supplies both CPU and memory bounds
        let catalog: Option<ClassesReport> =
            if saved.leases.iter().any(|l| l.provider == ProviderName::Aws) {
                read_classes(&reader, access)
                    .ok()
                    .filter(|c| c.scope == saved.auth_scope)
            } else {
                None
            };
        for lease in &mut saved.leases {
            let truncated = saved.possibly_truncated_runs.contains(&lease.run_id);
            lease.sizing = Some(Advice::new(lease, complete, truncated, catalog.as_ref()));
        }
    }
    Ok(MachinesOutput::Saved(saved))
}

impl Report for Saved {
    fn write_text(&self, out: &mut String) {
        let _ = writeln!(
            out,
            "{} to {} | {} checks on {} leases | {} of {} answered runs have checks",
            self.since.to_rfc3339(),
            self.as_of.to_rfc3339(),
            self.check_count,
            self.leases.len(),
            self.runs_with_checks,
            self.runs_answered
        );
        write_unanswered(out, self.complete, &self.unanswered);
        for run in &self.possibly_truncated_runs {
            let _ = writeln!(
                out,
                "{run} reached the 200-check limit. Earlier checks may be missing."
            );
        }
        if let Some(message) = self.next_step {
            let _ = writeln!(out, "{message}");
        }
        for lease in &self.leases {
            let _ = writeln!(
                out,
                "\n{} ({}) app={} class={} provider={} lease={}",
                lease.run_id,
                lease.name.as_str(),
                lease.app.as_str(),
                lease.class.as_str(),
                lease.provider,
                lease.lease_id
            );
            if let Some(advice) = &lease.sizing {
                advice.write_text(out);
            } else {
                for check in &lease.checks {
                    let r = check.window.reading();
                    let _ = writeln!(
                        out,
                        "  {} | {} samples | {} CPUs | avg {:.3} p90 {:.3} peak {:.3} busy CPUs | peak RAM {}",
                        check.recorded_at.to_rfc3339(),
                        r.samples,
                        r.logical_cpus,
                        cpus(r.average_millicpus),
                        cpus(r.p90_millicpus),
                        cpus(r.peak_millicpus),
                        ram(r.peak_memory_mib)
                    );
                }
            }
        }
    }
}

fn cpus(milli: u32) -> f64 {
    f64::from(milli) / 1000.0
}
fn ram(mib: Option<u32>) -> String {
    mib.map_or_else(|| "unknown".into(), |value| format!("{value} MiB"))
}
