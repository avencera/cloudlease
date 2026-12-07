//! Asking every listed run object for its answer, as the spend and runs reports do
//!
//! The run index lists the runs a report needs; each run object is asked a few at a time and
//! each for at most [`RUN_ANSWER_TIMEOUT`](crate::RUN_ANSWER_TIMEOUT). A run that gives no
//! answer comes back as [`RunAnswer::Unanswered`], never as nothing, and the runs the answers
//! show released are marked in the index so later listings skip them.

use cloudlease_machines::spend::{IndexEntry, RunAnswer, RunSpend, newly_released};
use cloudlease_worker::{error::CloudleaseError, http::call_json, runtime::within};
use futures_util::{StreamExt, stream};
use serde::{Serialize, de::DeserializeOwned};
use worker::{Env, Method};

use crate::{
    RUN_ANSWER_TIMEOUT, RUN_FANOUT, RUNS,
    app::index::{Ended, end_runs},
};

/// Asks each listed run object at `path`, with `body` when it is set, and pairs each entry
/// with its answer
pub async fn ask_runs<B, T>(
    env: &Env,
    entries: Vec<IndexEntry>,
    path: &str,
    body: Option<&B>,
) -> Vec<(IndexEntry, RunAnswer<T>)>
where
    B: Serialize,
    T: DeserializeOwned,
{
    stream::iter(entries)
        .map(|entry| async move {
            let answer = ask_run(env, &entry, path, body).await;
            (entry, answer)
        })
        .buffer_unordered(RUN_FANOUT)
        .collect()
        .await
}

async fn ask_run<B, T>(env: &Env, entry: &IndexEntry, path: &str, body: Option<&B>) -> RunAnswer<T>
where
    B: Serialize,
    T: DeserializeOwned,
{
    let run_id = entry.run.run_id.as_str();
    let call = async {
        let stub = env.durable_object(RUNS)?.get_by_name(run_id)?;
        let url = format!("https://run{path}");
        call_json::<B, T>(&stub, run_id, Method::Post, &url, body).await
    };
    let result = within(RUN_ANSWER_TIMEOUT, call).await.unwrap_or_else(|| {
        Err(CloudleaseError::Timeout {
            object: run_id.to_owned(),
            limit: RUN_ANSWER_TIMEOUT,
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
    };
    if !ended.runs.is_empty()
        && let Err(error) = end_runs(env, &ended).await
    {
        worker::console_warn!("{report}: the index did not take the released runs: {error}");
    }
}
