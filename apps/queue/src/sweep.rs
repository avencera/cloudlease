//! The scheduled Vast.ai tag sweep, with alerts on orphans and on failures that keep happening
//!
//! Every 5 minutes the sweep lists every Vast.ai instance whose label carries this Worker's
//! tag prefix, deletes those past their ceiling, asks each pool object which of its instances
//! a live holding claims, deletes the rest, and returns suspect gate permits once their
//! instances are proven gone. A Worker without `VAST_API_KEY` rents no Vast.ai instance, so
//! it has nothing to sweep.

use std::collections::BTreeSet;

use cloudlease_provider::{sweep::DeleteOutcome, vast::VastKind};
use cloudlease_worker::{
    capacity::CapacityClient,
    error::CloudleaseResult,
    http::call_json,
    runtime::{WorkersRuntime, now},
    sweep::{SweepDelete, SweepReport, run_sweep},
    vast::{WorkersVast, from_env},
};
use worker::{Env, Method};

use crate::{
    GATE, GATE_OBJECT, MONITOR, MONITOR_OBJECT, SWEEP, VAST,
    alert::{Alert, Priority, SWEEP_KEY, UNDELETED_KEY_PREFIX},
    alerts::notify,
    monitor::{Due, RECORD_PATH, Record},
};

/// Runs one sweep and sends the alerts it calls for
pub async fn run(env: &Env) {
    let vast = match from_env(env, VAST) {
        Ok(Some(vast)) => vast,
        Ok(None) => return,
        Err(error) => {
            worker::console_error!("cloudlease queue: Vast.ai settings are broken: {error}");
            let failing = if has_held_permits(env).await {
                BTreeSet::from([SWEEP_KEY.to_owned()])
            } else {
                BTreeSet::new()
            };
            record_and_alert(env, failing, None).await;
            return;
        }
    };

    let report = sweep(env, &vast).await;
    let failing: BTreeSet<String> = match &report {
        Ok(report) => {
            log(report);
            alert_orphans(env, &report.deletes).await;
            // an instance Vast.ai keeps refusing to delete stays billable, and its pool's own
            // retries only log, so it needs a streak of its own
            let undeleted = report
                .deletes
                .iter()
                .filter(|delete| undeleted(&delete.report.outcome))
                .map(|delete| format!("{UNDELETED_KEY_PREFIX}{}", delete.report.resource.id));
            report
                .owners_failed
                .iter()
                .map(|failure| failure.owner.as_str().to_owned())
                .chain(undeleted)
                .collect()
        }
        Err(error) => {
            worker::console_error!("cloudlease queue sweep failed: {error}");
            if has_held_permits(env).await {
                BTreeSet::from([SWEEP_KEY.to_owned()])
            } else {
                BTreeSet::new()
            }
        }
    };

    record_and_alert(env, failing, report.as_ref().ok()).await;
}

async fn sweep(env: &Env, vast: &WorkersVast) -> CloudleaseResult<SweepReport<VastKind>> {
    run_sweep(env, vast, &WorkersRuntime, SWEEP, now()).await
}

async fn has_held_permits(env: &Env) -> bool {
    let result = match CapacityClient::connect(env, GATE, GATE_OBJECT) {
        Ok(gate) => gate
            .snapshot()
            .await
            .map(|snapshot| !snapshot.permits.is_empty()),
        Err(error) => Err(error),
    };
    match result {
        Ok(held) => held,
        Err(error) => {
            worker::console_error!(
                "cloudlease queue sweep could not read the gate for held permits: {error}"
            );
            // fail loud when the gate itself cannot prove nothing is running
            true
        }
    }
}

async fn record_and_alert(
    env: &Env,
    failing: BTreeSet<String>,
    report: Option<&SweepReport<VastKind>>,
) {
    let due = match record_failures(env, failing).await {
        Ok(due) => due,
        Err(error) => {
            worker::console_error!("the monitor did not record the sweep: {error}");
            return;
        }
    };
    for (key, count) in due {
        notify(env, &failure_alert(&key, count, report)).await;
    }
}

fn log(report: &SweepReport<VastKind>) {
    if report.is_clean() && report.unrecognized.is_empty() {
        return;
    }
    match serde_json::to_string(report) {
        Ok(json) => worker::console_warn!("cloudlease queue sweep: {json}"),
        Err(error) => worker::console_warn!("cloudlease queue sweep report: {error}"),
    }
}

async fn alert_orphans(env: &Env, deletes: &[SweepDelete<VastKind>]) {
    if let Some(alert) = orphan_alert(deletes) {
        notify(env, &alert).await;
    }
}

/// Builds the alert for instances deleted while no pool was releasing them
#[must_use]
pub fn orphan_alert(deletes: &[SweepDelete<VastKind>]) -> Option<Alert> {
    // an instance of a generation its pool already ended is routine cleanup; any other leaked
    let orphans: Vec<String> = deletes
        .iter()
        .filter(|delete| !delete.owner_ended)
        .map(|SweepDelete { report, .. }| {
            format!(
                "instance {} of pool {} generation {} ({:?}, {:?})",
                report.resource.id,
                report.resource.tags.owner,
                report.resource.tags.generation,
                report.reason,
                report.outcome,
            )
        })
        .collect();
    if orphans.is_empty() {
        return None;
    }

    Some(Alert {
        title: format!(
            "cloudlease: queue sweep deleted {} orphaned Vast.ai instances",
            orphans.len()
        ),
        message: format!(
            "No pool was releasing these, so a worker ended without cleaning them up or they \
             were never recorded:\n{}",
            orphans.join("\n")
        ),
        priority: Priority::Default,
    })
}

async fn record_failures(
    env: &Env,
    failing: BTreeSet<String>,
) -> CloudleaseResult<Vec<(String, u32)>> {
    let stub = env.durable_object(MONITOR)?.get_by_name(MONITOR_OBJECT)?;
    let due: Due = call_json(
        &stub,
        MONITOR_OBJECT,
        Method::Post,
        &format!("https://monitor{RECORD_PATH}"),
        Some(&Record { failing }),
    )
    .await?;

    Ok(due.due)
}

/// Builds the alert for a failure that kept happening `count` sweeps in a row
#[must_use]
pub fn failure_alert(key: &str, count: u32, report: Option<&SweepReport<VastKind>>) -> Alert {
    if key == SWEEP_KEY {
        return Alert {
            title: "cloudlease: the queue sweep keeps failing".to_owned(),
            message: format!(
                "The last {count} Vast.ai sweeps failed before asking any pool, so nothing was \
                 deleted by label. Workers still end on their pools' alarms. See the Worker \
                 logs."
            ),
            priority: Priority::High,
        };
    }

    if let Some(id) = key.strip_prefix(UNDELETED_KEY_PREFIX) {
        let detail = report
            .and_then(|report| {
                report
                    .deletes
                    .iter()
                    .find(|delete| delete.report.resource.id.as_str() == id)
            })
            .map_or_else(
                || "unknown".to_owned(),
                |delete| {
                    format!(
                        "pool {} generation {}, {:?}",
                        delete.report.resource.tags.owner,
                        delete.report.resource.tags.generation,
                        delete.report.outcome
                    )
                },
            );
        return Alert {
            title: format!("cloudlease: the queue sweep cannot delete Vast.ai instance {id}"),
            message: format!(
                "The last {count} sweeps failed to delete instance {id} ({detail}). It may still \
                 be running and billed; destroy it on Vast.ai and check the Worker's \
                 VAST_API_KEY."
            ),
            priority: Priority::High,
        };
    }

    let error = report
        .and_then(|report| {
            report
                .owners_failed
                .iter()
                .find(|failure| failure.owner.as_str() == key)
        })
        .map_or("unknown", |failure| failure.error.as_str());
    Alert {
        title: format!("cloudlease: pool {key} keeps failing the queue sweep"),
        message: format!(
            "Pool object {key} failed to answer the last {count} sweeps (latest: {error}), so \
             its instances are kept until it answers or their ceiling passes."
        ),
        priority: Priority::Default,
    }
}

const fn undeleted(outcome: &DeleteOutcome) -> bool {
    matches!(
        outcome,
        DeleteOutcome::Failed { .. } | DeleteOutcome::StillPresent
    )
}
