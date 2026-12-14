//! Asking every listed run object for its answer, as the spend and runs reports do
//!
//! The run index lists the runs a report needs; each run object is asked a few at a time and
//! each for at most [`RUN_ANSWER_TIMEOUT`](crate::RUN_ANSWER_TIMEOUT), all within
//! [`RUN_FANOUT_BUDGET`](crate::RUN_FANOUT_BUDGET). A run that gives no
//! answer comes back as [`RunAnswer::Unanswered`], never as nothing, and the runs the answers
//! show released are marked in the index so later listings skip them.

use cloudlease_machines::spend::{IndexEntry, RunAnswer, RunSpend, newly_released};
use std::time::Duration;

use cloudlease_core::time::UnixMillis;
use cloudlease_worker::{
    error::CloudleaseError,
    http::call_json,
    runtime::{self, within},
};
use futures_util::{StreamExt, stream};
use serde::{Serialize, de::DeserializeOwned};
use worker::{Env, Method};

use crate::{
    RUN_ANSWER_TIMEOUT, RUN_FANOUT, RUN_FANOUT_BUDGET, RUNS,
    app::index::{Ended, end_runs},
};

/// Asks each listed run object at `path`, newest first, with `body` when it is set, and pairs
/// each entry with its answer
pub async fn ask_runs<B, T>(
    env: &Env,
    mut entries: Vec<IndexEntry>,
    path: &str,
    body: Option<&B>,
) -> Vec<(IndexEntry, RunAnswer<T>)>
where
    B: Serialize,
    T: DeserializeOwned,
{
    // ask newest runs first so active runs are not starved behind older slow ones when the
    // fanout budget runs out
    entries.sort_by(|a, b| {
        b.run
            .created_at
            .cmp(&a.run.created_at)
            .then_with(|| b.run.run_id.as_str().cmp(a.run.run_id.as_str()))
    });
    let started = runtime::now();
    stream::iter(entries)
        .map(|entry| async move {
            let answer = ask_run(env, &entry, path, body, started).await;
            (entry, answer)
        })
        .buffer_unordered(RUN_FANOUT)
        .collect()
        .await
}

async fn ask_run<B, T>(
    env: &Env,
    entry: &IndexEntry,
    path: &str,
    body: Option<&B>,
    started: UnixMillis,
) -> RunAnswer<T>
where
    B: Serialize,
    T: DeserializeOwned,
{
    let run_id = entry.run.run_id.as_str();
    let spent = Duration::from_millis(
        runtime::now()
            .as_millis()
            .saturating_sub(started.as_millis()),
    );
    let limit = RUN_ANSWER_TIMEOUT.min(RUN_FANOUT_BUDGET.saturating_sub(spent));
    if limit.is_zero() {
        return RunAnswer::Unanswered(format!(
            "not asked: the report's {}s budget for run objects ran out",
            RUN_FANOUT_BUDGET.as_secs()
        ));
    }
    let call = async {
        let stub = env.durable_object(RUNS)?.get_by_name(run_id)?;
        let url = format!("https://run{path}");
        call_json::<B, T>(&stub, run_id, Method::Post, &url, body).await
    };
    let result = within(limit, call).await.unwrap_or_else(|| {
        Err(CloudleaseError::Timeout {
            object: run_id.to_owned(),
            limit,
        })
    });

    match result {
        Ok(answer) => RunAnswer::Answered(answer),
        Err(error) => RunAnswer::Unanswered(error.to_string()),
    }
}

/// Marks the runs the answers found released in the index, logging rather than failing:
/// the marks only shorten later listings, so a failure costs nothing but time
pub async fn mark_released<T: AsRef<RunSpend>>(
    env: &Env,
    report: &str,
    answers: &[(IndexEntry, RunAnswer<T>)],
) {
    let ended = Ended {
        runs: newly_released(answers),
        histories: Vec::new(),
    };
    persist(env, report, ended).await;
}

/// Saves release times and settled histories within one best-effort deadline
pub async fn persist(env: &Env, report: &str, ended: Ended) {
    if !ended.runs.is_empty() || !ended.histories.is_empty() {
        match within(RUN_ANSWER_TIMEOUT, end_runs(env, ended)).await {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                worker::console_warn!(
                    "{report}: the index did not take the released runs: {error}"
                );
            }
            None => {
                worker::console_warn!(
                    "{report}: marking released runs in the index timed out after {}s",
                    RUN_ANSWER_TIMEOUT.as_secs()
                );
            }
        }
    }
}
