//! The operator's spend report: `GET /v1/spend?since=<RFC 3339>`
//!
//! It combines settled bills from the index with live answers from unresolved runs.
//! A run that gives no answer is listed in `unanswered` and marks its provider incomplete.

use cloudlease_machines::{
    spend::{RunAnswer, SpendAnswer, SpendReport, SpendWindow, newly_released},
    time::Timestamp,
    wire::{ApiError, ErrorCode},
};
use cloudlease_worker::runtime;
use worker::{Env, Request, Response};

use crate::app::{
    fanout::{ask_runs, persist},
    index::{Ended, list_spend},
    settings::{answer, internal},
};

/// The path a run object answers its spend on
pub const RUN_SPEND_PATH: &str = "/machines/spend";

/// Serves the report for the window from the request's `since` to now
pub async fn serve(request: &Request, env: &Env) -> Result<Response, ApiError> {
    let window = window(request)?;
    let listed = list_spend(env, window).await.map_err(internal)?;
    let live = ask_runs::<_, SpendAnswer>(env, listed.runs, RUN_SPEND_PATH, Some(&window)).await;
    let mut histories = Vec::new();
    let mut answers = Vec::with_capacity(live.len() + listed.settled.len());
    for (entry, answer) in live {
        let answer = match answer {
            RunAnswer::Answered(SpendAnswer { spend, history }) => {
                if let Some(history) = history {
                    histories.push((entry.run.run_id.clone(), history));
                }
                RunAnswer::Answered(spend)
            }
            RunAnswer::Unanswered(error) => RunAnswer::Unanswered(error),
        };
        answers.push((entry, answer));
    }
    persist(
        env,
        "spend",
        Ended {
            runs: newly_released(&answers),
            histories,
        },
    )
    .await;
    answers.extend(
        listed
            .settled
            .into_iter()
            .map(|(entry, spend)| (entry, RunAnswer::Answered(spend))),
    );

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
