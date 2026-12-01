//! Durable persistence and migration idempotency after a control-plane restart
//!
//! A restarted deployment reopens each queue's Durable Object SQLite database
//! and runs its schema migration again. These flows assert at the observable
//! level what a host-side store test cannot reach: the same counts, the same
//! retained logs, the same mutation identities, and a queue that still hands
//! out work.

use std::path::Path;

use cloudlease_queue::{
    ClaimWorkRequest, MutationId, OperatorStatus, QueueCatalogEntry, QueueDefinition, WorkAction,
    WorkProtocolRequest, WorkProtocolResponse, WorkResult, WorkerLogPage, WorkerLogsRequest,
};
use serde_json::Value;

use crate::{
    Deployment, SmokeError,
    harness::{Bearer, Checks},
    state::SmokeState,
};

/// Drives every persistence flow and reports whether all of them passed
pub async fn run(deployment: &Deployment, state_file: &Path) -> Result<bool, SmokeError> {
    let state = SmokeState::read(state_file)?;
    let mut checks = Checks::new("post-restart");

    let status = deployment
        .raw
        .get(
            &format!("/v1/status?queue_id={queue_id}", queue_id = state.queue_id),
            Bearer::Token(&deployment.operator),
        )
        .await?;
    let summary = status
        .typed::<OperatorStatus>()
        .map(|status| status.summary);
    checks.check(
        "the restarted queue keeps its unit counts",
        summary.as_ref().is_ok_and(|summary| {
            summary.total_units == state.total_units
                && summary.completed_units == state.completed_units
        }),
        &status,
    );

    let definition = deployment
        .raw
        .get(
            &format!(
                "/v1/queues/{queue_id}/definition",
                queue_id = state.queue_id
            ),
            Bearer::Token(&deployment.operator),
        )
        .await?;
    checks.check(
        "the immutable queue definition survives the migration rerun",
        definition.status == 200
            && definition
                .typed::<QueueDefinition>()
                .is_ok_and(|definition| definition.request.queue_id == state.queue_id),
        &definition,
    );

    let logs = worker_log_page(deployment, &state).await?;
    checks.check(
        "the retained worker log tail is still readable",
        logs.lines.len() == state.log_line_count
            && logs.lines.last().map(|line| line.sequence) == Some(state.last_log_sequence),
        format!("{logs:?}"),
    );

    let replayed = deployment
        .raw
        .post(
            "/v1/work",
            Bearer::Token(&state.worker_token),
            state.complete_envelope.clone(),
        )
        .await?;
    checks.check(
        "the completion mutation is still recognized as accepted",
        replayed.status == 200
            && replayed.value().pointer("/payload/already_accepted") == Some(&Value::Bool(true)),
        &replayed,
    );

    let endpoint = deployment.work_endpoint(state.queue_id.clone(), &state.worker_token)?;
    let claimed = deployment
        .client
        .claim(
            &endpoint,
            ClaimWorkRequest {
                queue_id: state.queue_id.clone(),
                worker_id: state.worker_id.clone(),
                mutation_id: MutationId::new(),
            },
        )
        .await;
    checks.check(
        "the restarted queue still hands out work",
        claimed
            .as_ref()
            .is_ok_and(|outcome| outcome.assignment.is_some()),
        match &claimed {
            Ok(outcome) => format!("{outcome:?}"),
            Err(error) => error.to_string(),
        },
    );

    let entry = deployment
        .raw
        .get(
            &format!("/v1/queues/{queue_id}", queue_id = state.queue_id),
            Bearer::Token(&deployment.operator),
        )
        .await?;
    checks.check(
        "the catalog keeps the operator label",
        entry.status == 200
            && entry
                .typed::<QueueCatalogEntry>()
                .is_ok_and(|entry| entry.label.as_deref() == Some(state.queue_label.as_str())),
        &entry,
    );

    Ok(checks.succeeded())
}

async fn worker_log_page(
    deployment: &Deployment,
    state: &SmokeState,
) -> Result<WorkerLogPage, SmokeError> {
    let response = deployment
        .raw
        .post_json(
            "/v1/work",
            Bearer::Token(&deployment.operator),
            &WorkProtocolRequest::new(WorkAction::WorkerLogs(WorkerLogsRequest {
                queue_id: state.queue_id.clone(),
                worker_id: state.worker_id.clone(),
                after_sequence: 0,
                limit: 256,
            })),
        )
        .await?;
    match response.typed::<WorkProtocolResponse>()?.result {
        WorkResult::WorkerLogs(page) => Ok(page),
        other => Err(SmokeError::Aborted(format!(
            "worker_logs returned {other:?} instead of a log page"
        ))),
    }
}
