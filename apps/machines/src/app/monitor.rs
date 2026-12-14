//! The monitor object: consecutive sweep failures, so a failure that keeps happening alerts
//! and a one-off does not
//!
//! The scheduled handler is stateless, so one object keeps the streaks between sweeps.

use std::collections::{BTreeMap, BTreeSet};

use cloudlease_machines::alert::Streaks;
use cloudlease_worker::{
    error::{CloudleaseError, CloudleaseResult},
    http::{HttpError, json_response, read_json},
    runtime::now,
};
use serde::{Deserialize, Serialize};
use worker::{
    DurableObject, Env, Method, Request, Response, SqlStorage, SqlStorageValue, State,
    durable_object,
};

/// The path a sweep posts its failing keys to
pub const RECORD_PATH: &str = "/machines/monitor/record";

/// The path an alert posts its cooldown key to before notifying ntfy
pub const COOLDOWN_PATH: &str = "/machines/monitor/cooldown";

/// The path an alert posts to when ntfy delivery fails, releasing its reservation
pub const COOLDOWN_CLEAR_PATH: &str = "/machines/monitor/cooldown/clear";

const CREATE: &str = "
    CREATE TABLE IF NOT EXISTS monitor_streaks (
        key TEXT PRIMARY KEY,
        count INTEGER NOT NULL CHECK (count > 0)
    )
";

const CREATE_COOLDOWNS: &str = "
    CREATE TABLE IF NOT EXISTS monitor_cooldowns (
        key TEXT PRIMARY KEY,
        until_ms INTEGER NOT NULL
    )
";

/// One cross-run alert cooldown check
#[derive(Debug, Deserialize, Serialize)]
pub struct CooldownRequest {
    /// Stable deduplication key
    pub key: String,
    /// Cooldown duration in milliseconds
    pub cooldown_ms: u64,
}

/// Whether an alert should be sent now or suppressed by an active cooldown
#[derive(Debug, Deserialize, Serialize)]
pub struct CooldownReply {
    /// True when no active cooldown existed and the alert was recorded
    pub send: bool,
    /// Reservation expiry stored when `send` is true, used to clear on delivery failure
    #[serde(default)]
    pub until_ms: Option<i64>,
}

/// Releases a cooldown reservation after a failed ntfy delivery
#[derive(Debug, Deserialize, Serialize)]
pub struct CooldownClear {
    /// Stable deduplication key
    pub key: String,
    /// Exact reservation timestamp returned by [`COOLDOWN_PATH`]
    pub until_ms: i64,
}

#[derive(Deserialize)]
struct CooldownRow {
    until_ms: i64,
}

/// The keys that failed in one sweep
#[derive(Debug, Deserialize, Serialize)]
pub struct Record {
    /// Owner IDs that did not answer, or the sweep key when the sweep failed outright
    pub failing: BTreeSet<String>,
}

/// The keys due an alert after one sweep, with their consecutive failure counts
#[derive(Debug, Deserialize, Serialize)]
pub struct Due {
    /// Key and count pairs
    pub due: Vec<(String, u32)>,
}

#[derive(Deserialize)]
struct Row {
    key: String,
    count: i64,
}

/// The sweep failure streaks
#[durable_object(fetch)]
pub struct Monitor {
    state: State,
}

impl DurableObject for Monitor {
    fn new(state: State, _env: Env) -> Self {
        Self { state }
    }

    async fn fetch(&self, mut request: Request) -> worker::Result<Response> {
        if request.method() != Method::Post {
            return HttpError::not_found().into_response();
        }
        match request.path().as_str() {
            RECORD_PATH => {
                let record: Record = match read_json(&mut request).await {
                    Ok(record) => record,
                    Err(error) => return error.into_response(),
                };
                let due = self.record(&record.failing)?;
                json_response(200, &Due { due })
            }
            COOLDOWN_PATH => {
                let check: CooldownRequest = match read_json(&mut request).await {
                    Ok(check) => check,
                    Err(error) => return error.into_response(),
                };
                let reply = self.cooldown(&check)?;
                json_response(200, &reply)
            }
            COOLDOWN_CLEAR_PATH => {
                let clear: CooldownClear = match read_json(&mut request).await {
                    Ok(clear) => clear,
                    Err(error) => return error.into_response(),
                };
                self.clear_cooldown(&clear)?;
                json_response(200, &serde_json::json!({ "cleared": true }))
            }
            _ => HttpError::not_found().into_response(),
        }
    }
}

impl Monitor {
    fn cooldown(&self, check: &CooldownRequest) -> CloudleaseResult<CooldownReply> {
        let sql = self.state.storage().sql();
        sql.exec(CREATE_COOLDOWNS, None)?;
        let now_ms = i64::try_from(now().as_millis()).unwrap_or(i64::MAX);
        sql.exec(
            "DELETE FROM monitor_cooldowns WHERE until_ms <= ?",
            vec![SqlStorageValue::from(now_ms)],
        )?;
        let active = sql
            .exec(
                "SELECT until_ms FROM monitor_cooldowns WHERE key = ?",
                vec![SqlStorageValue::from(check.key.clone())],
            )?
            .to_array::<CooldownRow>()?
            .into_iter()
            .any(|row| row.until_ms > now_ms);
        if active {
            return Ok(CooldownReply {
                send: false,
                until_ms: None,
            });
        }
        let until_ms = now_ms.saturating_add(i64::try_from(check.cooldown_ms).unwrap_or(i64::MAX));
        sql.exec(
            "INSERT OR REPLACE INTO monitor_cooldowns (key, until_ms) VALUES (?, ?)",
            vec![
                SqlStorageValue::from(check.key.clone()),
                SqlStorageValue::from(until_ms),
            ],
        )?;
        Ok(CooldownReply {
            send: true,
            until_ms: Some(until_ms),
        })
    }

    fn clear_cooldown(&self, clear: &CooldownClear) -> CloudleaseResult<()> {
        let sql = self.state.storage().sql();
        sql.exec(CREATE_COOLDOWNS, None)?;
        sql.exec(
            "DELETE FROM monitor_cooldowns WHERE key = ? AND until_ms = ?",
            vec![
                SqlStorageValue::from(clear.key.clone()),
                SqlStorageValue::from(clear.until_ms),
            ],
        )?;
        Ok(())
    }

    fn record(&self, failing: &BTreeSet<String>) -> CloudleaseResult<Vec<(String, u32)>> {
        let sql = self.state.storage().sql();
        sql.exec(CREATE, None)?;

        let (next, due) = load(&sql)?.record(failing);
        sql.exec("DELETE FROM monitor_streaks", None)?;
        for (key, count) in next.counts() {
            sql.exec(
                "INSERT INTO monitor_streaks (key, count) VALUES (?, ?)",
                vec![
                    SqlStorageValue::from(key.clone()),
                    SqlStorageValue::from(i64::from(*count)),
                ],
            )?;
        }

        Ok(due)
    }
}

fn load(sql: &SqlStorage) -> CloudleaseResult<Streaks> {
    let counts = sql
        .exec("SELECT key, count FROM monitor_streaks", None)?
        .to_array::<Row>()?
        .into_iter()
        .map(|row| {
            let count = u32::try_from(row.count)
                .map_err(|_| CloudleaseError::Storage(format!("bad streak count {}", row.count)))?;
            Ok((row.key, count))
        })
        .collect::<CloudleaseResult<BTreeMap<_, _>>>()?;

    Ok(Streaks::from_counts(counts))
}
