//! The operator's spend report: `GET /v1/spend?since=<RFC 3339>`
//!
//! It lists the indexed runs that may have had a machine since `since`, asks each run object
//! for its spend within the window, a few at a time and each for at most
//! [`SPEND_RUN_TIMEOUT`](crate::SPEND_RUN_TIMEOUT), and adds the answers up per provider. A run
//! that gives no answer is listed in `unanswered` and marks its provider incomplete.

use cloudlease_machines::{
    spend::{IndexEntry, RunAnswer, RunSpend, SpendReport, SpendWindow},
    time::Timestamp,
    wire::{ApiError, ErrorCode},
};
use cloudlease_worker::{
    error::CloudleaseError,
    http::call_json,
    runtime::{self, within},
};
use futures_util::{StreamExt, stream};
use worker::{Env, Method, Request, Response};

use crate::{
    RUNS, SPEND_FANOUT, SPEND_RUN_TIMEOUT,
    app::{
        index::{Ended, end_runs, list_runs},
        settings::{answer, internal},
    },
};

/// The path a run object answers its spend on
pub const RUN_SPEND_PATH: &str = "/machines/spend";

/// Serves the report for the window from the request's `since` to now
pub async fn serve(request: &Request, env: &Env) -> Result<Response, ApiError> {
    let window = window(request)?;
    let entries = list_runs(env, window).await.map_err(internal)?;
    let answers: Vec<(IndexEntry, RunAnswer)> = stream::iter(entries)
        .map(|entry| async move {
            let answer = ask_run(env, &entry, window).await;
            (entry, answer)
        })
        .buffer_unordered(SPEND_FANOUT)
        .collect()
        .await;

    let ended = Ended {
        runs: answers
            .iter()
            .filter(|(entry, _)| entry.ended_at.is_none())
            .filter_map(|(entry, answer)| match answer {
                RunAnswer::Answered(RunSpend {
                    ended_at: Some(at), ..
                }) => Some((entry.run.run_id.clone(), at.0)),
                _ => None,
            })
            .collect(),
    };
    // the marks only shorten later reports, so a failure costs nothing but time
    if !ended.runs.is_empty()
        && let Err(error) = end_runs(env, &ended).await
    {
        worker::console_warn!("spend: the index did not take the released runs: {error}");
    }

    answer(200, &SpendReport::build(window, answers))
}

fn window(request: &Request) -> Result<SpendWindow, ApiError> {
    let invalid = |message: String| ApiError::new(ErrorCode::InvalidRequest, message);
    let url = request.url().map_err(internal)?;
    let since = url
        .query_pairs()
        .find(|(name, _)| name == "since")
        .map(|(_, value)| value.into_owned())
        .ok_or_else(|| invalid("since=<RFC 3339 time> is required".to_owned()))?;
    let since = Timestamp::parse(&since).map_err(invalid)?;

    SpendWindow::new(since.0, runtime::now()).map_err(|error| invalid(error.to_string()))
}

async fn ask_run(env: &Env, entry: &IndexEntry, window: SpendWindow) -> RunAnswer {
    let run_id = entry.run.run_id.as_str();
    let call = async {
        let stub = env.durable_object(RUNS)?.get_by_name(run_id)?;
        let url = format!("https://run{RUN_SPEND_PATH}");
        call_json::<_, RunSpend>(&stub, run_id, Method::Post, &url, Some(&window)).await
    };
    let result = within(SPEND_RUN_TIMEOUT, call).await.unwrap_or_else(|| {
        Err(CloudleaseError::Timeout {
            object: run_id.to_owned(),
            limit: SPEND_RUN_TIMEOUT,
        })
    });

    match result {
        Ok(spend) => RunAnswer::Answered(spend),
        Err(error) => RunAnswer::Unanswered(error.to_string()),
    }
}
