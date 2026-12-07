//! The read-only inspection routes: `GET /v1/classes` and `GET /v1/runs`
//!
//! Both take the operator token or a client token, and the caller's scope bounds what they
//! answer: the operator sees every class and run, a client only its app's classes and runs.
//! The runs report asks only the run objects of runs the caller may see.

use cloudlease_machines::{
    inspect::{AccessScope, ClassesReport, RunQuery, RunSummary, RunsReport, SummaryRequest},
    wire::{ApiError, ErrorCode},
};
use cloudlease_worker::runtime;
use worker::{Env, Request, Response};

use crate::{
    BUILD_VERSION,
    app::{
        fanout::{ask_runs, mark_released},
        index::list_runs,
        settings::{answer, config, internal},
    },
};

/// The path a run object answers its summary on
pub const RUN_SUMMARY_PATH: &str = "/machines/summary";

/// Serves the classes `scope` may see, with the configured caps
pub fn classes(env: &Env, scope: AccessScope) -> Result<Response, ApiError> {
    let config = config(env)?;

    answer(
        200,
        &ClassesReport::build(&config, scope, BUILD_VERSION.to_owned()),
    )
}

/// Serves the runs `scope` may see that the request's `state` and `since` select
pub async fn runs(request: &Request, env: &Env, scope: AccessScope) -> Result<Response, ApiError> {
    let query = query(request)?;
    let entries = list_runs(env, query.window())
        .await
        .map_err(internal)?
        .into_iter()
        // a client's report never asks, or names, another app's runs
        .filter(|entry| scope.sees_app(&entry.run.app))
        .collect();
    // every run object summarizes as of the moment the report describes
    let summary_request = SummaryRequest {
        as_of: query.window().until(),
    };
    let answers =
        ask_runs::<_, RunSummary>(env, entries, RUN_SUMMARY_PATH, Some(&summary_request)).await;
    mark_released(env, "runs", &answers).await;

    answer(
        200,
        &RunsReport::build(BUILD_VERSION.to_owned(), scope, query, answers),
    )
}

fn query(request: &Request) -> Result<RunQuery, ApiError> {
    let url = request.url().map_err(internal)?;
    let param = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    let state = param("state");
    let since = param("since");

    RunQuery::parse(state.as_deref(), since.as_deref(), runtime::now())
        .map_err(|message| ApiError::new(ErrorCode::InvalidRequest, message))
}
