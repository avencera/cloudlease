//! The run index: one object that records every run, since run objects cannot be listed
//!
//! A run object records its run before it admits a machine, so every run that ever had a
//! machine is indexed. The spend report lists the runs that may have lived in its window and
//! marks the ones it found released, so the list stays short as runs end.

use cloudlease_core::time::UnixMillis;
use cloudlease_machines::{
    ids::RunId,
    spend::{FinalSpend, IndexEntry, IndexedRun, RunSpend, SpendWindow},
};
use cloudlease_worker::{
    error::{CloudleaseError, CloudleaseResult},
    http::{HttpError, MAX_BODY_BYTES, call_json, json_response, read_json},
};
use serde::{Deserialize, Serialize};
use worker::{
    DurableObject, Env, Method, Request, Response, SqlStorage, SqlStorageValue, State,
    durable_object,
};

use crate::{RUN_INDEX, RUN_INDEX_OBJECT};

const RECORD_PATH: &str = "/machines/index/record";
const LIST_PATH: &str = "/machines/index/list";
const SPEND_PATH: &str = "/machines/index/spend";
const END_PATH: &str = "/machines/index/end";

const CREATE: &str = "
    CREATE TABLE IF NOT EXISTS machines_index (
        run_id TEXT PRIMARY KEY,
        run TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        ended_at INTEGER
    )
";

/// Runs the index found released, with when each was released
#[derive(Deserialize, Serialize)]
pub struct Ended {
    /// Run and release time pairs
    pub runs: Vec<(RunId, UnixMillis)>,
    /// Settled bills, including those for runs already marked released
    #[serde(default)]
    pub histories: Vec<(RunId, FinalSpend)>,
}

/// Indexed runs partitioned by whether their spend is already known
#[derive(Deserialize, Serialize)]
pub struct Listed {
    /// Runs that still need a live read
    pub runs: Vec<IndexEntry>,
    /// Answers computed from settled bills for the requested window
    #[serde(default)]
    pub settled: Vec<(IndexEntry, RunSpend)>,
}

#[derive(Deserialize)]
struct Row {
    run: String,
    ended_at: Option<i64>,
    history: Option<String>,
}

/// The index of every run
#[durable_object(fetch)]
pub struct RunIndex {
    state: State,
}

impl DurableObject for RunIndex {
    fn new(state: State, _env: Env) -> Self {
        Self { state }
    }

    async fn fetch(&self, mut request: Request) -> worker::Result<Response> {
        if request.method() != Method::Post {
            return HttpError::not_found().into_response();
        }
        let sql = self.state.storage().sql();
        sql.exec(CREATE, None)?;
        sql.exec(
            "CREATE TABLE IF NOT EXISTS machines_spend (
            run_id TEXT PRIMARY KEY, history TEXT NOT NULL
        )",
            None,
        )?;

        match request.path().as_str() {
            RECORD_PATH => {
                let run: IndexedRun = match read_json(&mut request).await {
                    Ok(run) => run,
                    Err(error) => return error.into_response(),
                };
                record(&sql, &run)?;
                Response::empty()
            }
            LIST_PATH | SPEND_PATH => {
                let window: SpendWindow = match read_json(&mut request).await {
                    Ok(window) => window,
                    Err(error) => return error.into_response(),
                };
                json_response(200, &list(&sql, window, request.path() == SPEND_PATH)?)
            }
            END_PATH => {
                let ended: Ended = match read_json(&mut request).await {
                    Ok(ended) => ended,
                    Err(error) => return error.into_response(),
                };
                for (run, at) in &ended.runs {
                    end(&sql, run, *at)?;
                }
                for (run, history) in ended.histories {
                    sql.exec(
                        "INSERT OR REPLACE INTO machines_spend (run_id, history) VALUES (?, ?)",
                        vec![
                            SqlStorageValue::from(run.to_string()),
                            SqlStorageValue::from(serde_json::to_string(&history)?),
                        ],
                    )?;
                }
                Response::empty()
            }
            _ => HttpError::not_found().into_response(),
        }
    }
}

fn record(sql: &SqlStorage, run: &IndexedRun) -> CloudleaseResult<()> {
    // a run's indexed fields never change, so a repeat only confirms the entry
    sql.exec(
        "INSERT INTO machines_index (run_id, run, created_at) VALUES (?, ?, ?) \
         ON CONFLICT(run_id) DO NOTHING",
        vec![
            SqlStorageValue::from(run.run_id.to_string()),
            SqlStorageValue::from(serde_json::to_string(run)?),
            integer(run.created_at)?,
        ],
    )?;

    Ok(())
}

fn list(sql: &SqlStorage, window: SpendWindow, spend: bool) -> CloudleaseResult<Listed> {
    let source = if spend {
        "SELECT run, ended_at, history FROM machines_index LEFT JOIN machines_spend USING (run_id)"
    } else {
        "SELECT run, ended_at, NULL AS history FROM machines_index"
    };
    let rows = sql
        .exec(
            &format!(
                "{source} \
             WHERE created_at <= ? AND (ended_at IS NULL OR ended_at >= ?) \
             ORDER BY created_at"
            ),
            vec![integer(window.until())?, integer(window.since())?],
        )?
        .to_array::<Row>()?;

    let mut listed = Listed {
        runs: Vec::new(),
        settled: Vec::new(),
    };
    for row in rows {
        let ended_at = row
            .ended_at
            .map(|millis| {
                u64::try_from(millis)
                    .ok()
                    .and_then(UnixMillis::new)
                    .ok_or_else(|| CloudleaseError::Storage(format!("bad ended_at {millis}")))
            })
            .transpose()?;

        let entry = IndexEntry {
            run: serde_json::from_str(&row.run)?,
            ended_at,
        };
        // an unreadable history is a miss, never a zero bill
        let cached = row
            .history
            .and_then(|json| serde_json::from_str::<FinalSpend>(&json).ok())
            .and_then(|history| history.within(&entry, window));
        match cached {
            Some(answer) => listed.settled.push((entry, answer)),
            None => listed.runs.push(entry),
        }
    }
    Ok(listed)
}

fn end(sql: &SqlStorage, run: &RunId, at: UnixMillis) -> CloudleaseResult<()> {
    sql.exec(
        "UPDATE machines_index SET ended_at = ? WHERE run_id = ? AND ended_at IS NULL",
        vec![integer(at)?, SqlStorageValue::from(run.to_string())],
    )?;

    Ok(())
}

fn integer(at: UnixMillis) -> CloudleaseResult<SqlStorageValue> {
    let value = i64::try_from(at.as_millis())
        .map_err(|_| CloudleaseError::Storage("a time exceeds the SQLite range".into()))?;

    Ok(SqlStorageValue::try_from_i64(value)?)
}

/// Records a run in the index; a run already there is left as it is
pub async fn record_run(env: &Env, run: &IndexedRun) -> CloudleaseResult<()> {
    let stub = env
        .durable_object(RUN_INDEX)?
        .get_by_name(RUN_INDEX_OBJECT)?;
    let url = format!("https://index{RECORD_PATH}");
    call_empty(&stub, &url, serde_json::to_string(run)?).await
}

/// Lists the indexed runs that may have had a machine within `window`, oldest first
pub async fn list_runs(env: &Env, window: SpendWindow) -> CloudleaseResult<Vec<IndexEntry>> {
    Ok(list_for(env, window, LIST_PATH).await?.runs)
}

/// Lists settled answers and runs that need a live spend query
pub async fn list_spend(env: &Env, window: SpendWindow) -> CloudleaseResult<Listed> {
    list_for(env, window, SPEND_PATH).await
}

async fn list_for(env: &Env, window: SpendWindow, path: &str) -> CloudleaseResult<Listed> {
    let stub = env
        .durable_object(RUN_INDEX)?
        .get_by_name(RUN_INDEX_OBJECT)?;
    let url = format!("https://index{path}");
    call_json(&stub, RUN_INDEX_OBJECT, Method::Post, &url, Some(&window)).await
}

/// Marks runs released, so later reports skip them once their windows start after
pub async fn end_runs(env: &Env, ended: Ended) -> CloudleaseResult<()> {
    let stub = env
        .durable_object(RUN_INDEX)?
        .get_by_name(RUN_INDEX_OBJECT)?;
    let url = format!("https://index{END_PATH}");
    // a long window can exceed the index request limit when it first fills the history
    let mut pending = vec![ended];
    while let Some(mut batch) = pending.pop() {
        let body = serde_json::to_string(&batch)?;
        if body.len() <= MAX_BODY_BYTES {
            call_empty(&stub, &url, body).await?;
        } else if batch.histories.len() + batch.runs.len() > 1 {
            let rest = Ended {
                histories: batch.histories.split_off(batch.histories.len() / 2),
                runs: batch.runs.split_off(batch.runs.len().div_ceil(2)),
            };
            pending.extend([rest, batch]);
        } else {
            worker::console_warn!("one released run exceeds the index request limit");
        }
    }
    Ok(())
}

async fn call_empty(stub: &worker::Stub, url: &str, body: String) -> CloudleaseResult<()> {
    let headers = worker::Headers::new();
    headers.set("content-type", "application/json")?;
    let mut init = worker::RequestInit::new();
    init.with_method(Method::Post)
        .with_headers(headers)
        .with_body(Some(body.into()));
    let request = Request::new_with_init(url, &init)?;
    let response = stub.fetch_with_request(request).await?;
    let status = response.status_code();
    if !(200..300).contains(&status) {
        return Err(CloudleaseError::Remote {
            object: RUN_INDEX_OBJECT.to_owned(),
            status,
        });
    }

    Ok(())
}
