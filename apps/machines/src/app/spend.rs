//! The operator's spend report: `GET /v1/spend?since=<RFC 3339>`
//!
//! It lists the indexed runs that may have had a machine since `since`, asks each run object
//! for its spend within the window, and adds the answers up per provider. A run that gives no
//! answer is listed in `unanswered` and marks its provider incomplete.

use cloudlease_machines::{
    spend::{RunSpend, SpendReport, SpendWindow},
    time::Timestamp,
    wire::{ApiError, ErrorCode},
};
use cloudlease_worker::runtime;
use worker::{Env, Request, Response};

use crate::app::{
    fanout::{ask_runs, mark_released},
    index::list_runs,
    settings::{answer, internal},
};

/// The path a run object answers its spend on
pub const RUN_SPEND_PATH: &str = "/machines/spend";

/// Serves the report for the window from the request's `since` to now
pub async fn serve(request: &Request, env: &Env) -> Result<Response, ApiError> {
    let window = window(request)?;
    let entries = list_runs(env, window).await.map_err(internal)?;
    let answers = ask_runs::<_, RunSpend>(env, entries, RUN_SPEND_PATH, Some(&window)).await;
    mark_released(env, "spend", &answers).await;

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
