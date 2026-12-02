//! Deployment-wide queue catalog Durable Object
//!
//! The `durable_object` attribute macro generates the JavaScript-facing
//! constructor and handlers, which carry no documentation of their own, so the
//! documentation lint is relaxed for this module alone.

#![allow(missing_docs)]

use cloudlease_queue::{
    QueueCatalogEntry as CatalogEntry, QueueCatalogOperation as CatalogOperation,
    QueueCatalogOperations as CatalogOperations, WorkQueueId,
};
use serde::{Deserialize, Serialize};
use worker::{DurableObject, Env, Request, Response, Result, SqlStorage, State, durable_object};

use crate::{
    authority::{AUTHORITY_HEADER, GatewayAuthority},
    gateway::route_error,
    unix_seconds,
};

pub(crate) const CATALOG_NAMESPACE_BINDING: &str = "QUEUE_CATALOG";
pub(crate) const CATALOG_OBJECT_NAME: &str = "deployment";
const DEFAULT_CATALOG_PAGE_LIMIT: u16 = 50;
const MAX_CATALOG_PAGE_LIMIT: u16 = 100;
const MAX_QUEUE_LABEL_BYTES: usize = 80;
const MAX_OPERATION_MESSAGE_BYTES: usize = 256;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogEnsureRequest {
    pub queue_id: WorkQueueId,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogPutRequest {
    pub queue_id: WorkQueueId,
    pub label: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogGetRequest {
    pub queue_id: WorkQueueId,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogRemoveRequest {
    pub queue_id: WorkQueueId,
}

#[derive(Debug, Serialize)]
pub(crate) struct CatalogRemoveResponse {
    pub queue_id: WorkQueueId,
    pub removed: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CatalogOperationKind {
    ResultExport,
    ProviderCleanup,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum CatalogOperationUpdate {
    Running {
        completed_items: u32,
        total_items: u32,
    },
    Completed {
        total_items: u32,
    },
    Failed {
        completed_items: u32,
        total_items: u32,
        message: String,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogOperationPutRequest {
    pub queue_id: WorkQueueId,
    pub kind: CatalogOperationKind,
    pub operation: CatalogOperationUpdate,
}

#[derive(Debug, Serialize)]
struct CatalogPage {
    pub queues: Vec<CatalogEntry>,
    pub next_before_queue_id: Option<WorkQueueId>,
}

#[durable_object(fetch)]
/// Stores the deployment-wide list of initialized queues and their labels
pub struct QueueCatalogDurableObject {
    state: State,
}

impl DurableObject for QueueCatalogDurableObject {
    fn new(state: State, _env: Env) -> Self {
        Self { state }
    }

    async fn fetch(&self, request: Request) -> Result<Response> {
        let authority = gateway_authority(&request);
        let now = unix_seconds();
        let mut request = request;
        match request.path().as_str() {
            "/ensure" if authority == GatewayAuthority::Admin => {
                self.ensure(&mut request, now).await
            }
            "/put" if authority == GatewayAuthority::Operator => self.put(&mut request, now).await,
            "/get" if authority == GatewayAuthority::Operator => self.get(&mut request).await,
            "/remove" if authority == GatewayAuthority::Operator => self.remove(&mut request).await,
            "/operation" if authority == GatewayAuthority::Operator => {
                self.put_operation(&mut request, now).await
            }
            "/list" if authority == GatewayAuthority::Operator => self.list(&request),
            "/ensure" | "/put" | "/get" | "/remove" | "/operation" | "/list" => route_error(
                401,
                "unauthorized",
                "queue catalog needs the correct authority",
            ),
            _ => route_error(404, "not_found", "unknown queue catalog route"),
        }
    }
}

impl QueueCatalogDurableObject {
    async fn ensure(&self, request: &mut Request, now: i64) -> Result<Response> {
        let Some(request) = read_json::<CatalogEnsureRequest>(request).await else {
            return route_error(400, "invalid_request", "queue catalog body is not valid");
        };
        let sql = self.state.storage().sql();
        create_schema(&sql)?;
        sql.exec(
            "INSERT OR IGNORE INTO queues \
             (queue_id, label, registered_at, updated_at) VALUES (?, NULL, ?, ?)",
            Some(vec![
                request.queue_id.as_str().into(),
                now.into(),
                now.into(),
            ]),
        )?;
        respond_entry(&sql, &request.queue_id)
    }

    async fn get(&self, request: &mut Request) -> Result<Response> {
        let Some(request) = read_json::<CatalogGetRequest>(request).await else {
            return route_error(400, "invalid_request", "queue catalog body is not valid");
        };
        let sql = self.state.storage().sql();
        create_schema(&sql)?;
        respond_entry(&sql, &request.queue_id)
    }

    async fn remove(&self, request: &mut Request) -> Result<Response> {
        let Some(request) = read_json::<CatalogRemoveRequest>(request).await else {
            return route_error(400, "invalid_request", "queue catalog body is not valid");
        };
        let sql = self.state.storage().sql();
        create_schema(&sql)?;
        let deletion = sql.exec(
            "DELETE FROM queues WHERE queue_id = ?",
            Some(vec![request.queue_id.as_str().into()]),
        )?;
        sql.exec(
            "DELETE FROM queue_operations WHERE queue_id = ?",
            Some(vec![request.queue_id.as_str().into()]),
        )?;
        Response::from_json(&CatalogRemoveResponse {
            queue_id: request.queue_id,
            removed: deletion.rows_written() > 0,
        })
    }

    async fn put_operation(&self, request: &mut Request, now: i64) -> Result<Response> {
        let Some(request) = read_json::<CatalogOperationPutRequest>(request).await else {
            return route_error(400, "invalid_request", "queue operation body is not valid");
        };
        let operation = match catalog_operation_from_update(request.operation, now) {
            Ok(operation) => operation,
            Err(message) => return route_error(400, "invalid_request", message),
        };
        let sql = self.state.storage().sql();
        create_schema(&sql)?;
        let mut operations = operations_for_queue(&sql, &request.queue_id)?;
        match request.kind {
            CatalogOperationKind::ResultExport => operations.result_export = Some(operation),
            CatalogOperationKind::ProviderCleanup => operations.provider_cleanup = Some(operation),
        }
        let operations = serde_json::to_string(&operations)
            .map_err(|error| worker::Error::RustError(error.to_string()))?;
        sql.exec(
            "INSERT INTO queue_operations (queue_id, operations) VALUES (?, ?) \
             ON CONFLICT(queue_id) DO UPDATE SET operations = excluded.operations",
            Some(vec![request.queue_id.as_str().into(), operations.into()]),
        )?;
        sql.exec(
            "UPDATE queues SET updated_at = ? WHERE queue_id = ?",
            Some(vec![now.into(), request.queue_id.as_str().into()]),
        )?;
        respond_entry(&sql, &request.queue_id)
    }

    async fn put(&self, request: &mut Request, now: i64) -> Result<Response> {
        let Some(request) = read_json::<CatalogPutRequest>(request).await else {
            return route_error(400, "invalid_request", "queue catalog body is not valid");
        };
        let label = match normalize_label(request.label) {
            Ok(label) => label,
            Err(message) => return route_error(400, "invalid_request", message),
        };
        let sql = self.state.storage().sql();
        create_schema(&sql)?;
        sql.exec(
            "INSERT INTO queues (queue_id, label, registered_at, updated_at) VALUES (?, ?, ?, ?) \
             ON CONFLICT(queue_id) DO UPDATE SET label = excluded.label, \
             updated_at = excluded.updated_at",
            Some(vec![
                request.queue_id.as_str().into(),
                label
                    .clone()
                    .map_or(worker::SqlStorageValue::Null, Into::into),
                now.into(),
                now.into(),
            ]),
        )?;
        respond_entry(&sql, &request.queue_id)
    }

    fn list(&self, request: &Request) -> Result<Response> {
        let (before, limit) = match list_query(request) {
            Ok(query) => query,
            Err(message) => return route_error(400, "invalid_request", message),
        };
        let sql = self.state.storage().sql();
        create_schema(&sql)?;
        let mut bindings = Vec::new();
        let filter = if let Some(before) = before {
            bindings.push(before.as_str().into());
            "WHERE q.queue_id < ?"
        } else {
            ""
        };
        bindings.push(i64::from(limit + 1).into());
        let rows = sql
            .exec(
                &format!(
                    "SELECT q.queue_id, q.label, q.registered_at, q.updated_at, \
                     COALESCE(o.operations, '{{}}') AS operations FROM queues q \
                     LEFT JOIN queue_operations o ON o.queue_id = q.queue_id \
                     {filter} ORDER BY q.queue_id DESC LIMIT ?"
                ),
                Some(bindings),
            )?
            .to_array::<CatalogEntryDto>()?;
        let mut queues = rows
            .into_iter()
            .map(CatalogEntryDto::into_entry)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let has_more = queues.len() > usize::from(limit);
        if has_more {
            queues.pop();
        }
        let next_before_queue_id = has_more
            .then(|| queues.last().map(|entry| entry.queue_id.clone()))
            .flatten();
        Response::from_json(&CatalogPage {
            queues,
            next_before_queue_id,
        })
    }
}

fn create_schema(sql: &SqlStorage) -> Result<()> {
    sql.exec(
        "CREATE TABLE IF NOT EXISTS queues (\
         queue_id TEXT PRIMARY KEY, label TEXT, registered_at INTEGER NOT NULL, \
         updated_at INTEGER NOT NULL)",
        None,
    )?;
    sql.exec(
        "CREATE TABLE IF NOT EXISTS queue_operations (\
         queue_id TEXT PRIMARY KEY, operations TEXT NOT NULL)",
        None,
    )?;
    Ok(())
}

fn respond_entry(sql: &SqlStorage, queue_id: &WorkQueueId) -> Result<Response> {
    let entry = sql
        .exec(
            "SELECT q.queue_id, q.label, q.registered_at, q.updated_at, \
             COALESCE(o.operations, '{}') AS operations FROM queues q \
             LEFT JOIN queue_operations o ON o.queue_id = q.queue_id WHERE q.queue_id = ?",
            Some(vec![queue_id.as_str().into()]),
        )?
        .to_array::<CatalogEntryDto>()?
        .into_iter()
        .next()
        .ok_or_else(|| worker::Error::RustError("queue catalog write disappeared".to_owned()))?
        .into_entry()?;
    Response::from_json(&entry)
}

fn operations_for_queue(sql: &SqlStorage, queue_id: &WorkQueueId) -> Result<CatalogOperations> {
    let operations = sql
        .exec(
            "SELECT COALESCE(o.operations, '{}') AS operations FROM queues q \
             LEFT JOIN queue_operations o ON o.queue_id = q.queue_id WHERE q.queue_id = ?",
            Some(vec![queue_id.as_str().into()]),
        )?
        .to_array::<CatalogOperationsDto>()?
        .into_iter()
        .next()
        .ok_or_else(|| worker::Error::RustError("queue catalog entry is missing".to_owned()))?;
    serde_json::from_str(&operations.operations)
        .map_err(|_| worker::Error::RustError("stored queue operations are invalid".to_owned()))
}

fn catalog_operation_from_update(
    update: CatalogOperationUpdate,
    now: i64,
) -> std::result::Result<CatalogOperation, &'static str> {
    match update {
        CatalogOperationUpdate::Running {
            completed_items,
            total_items,
        } if valid_progress(completed_items, total_items) => Ok(CatalogOperation::Running {
            completed_items,
            total_items,
            updated_at_unix_seconds: now,
        }),
        CatalogOperationUpdate::Completed { total_items } if total_items > 0 => {
            Ok(CatalogOperation::Completed {
                total_items,
                updated_at_unix_seconds: now,
            })
        }
        CatalogOperationUpdate::Failed {
            completed_items,
            total_items,
            message,
        } if valid_progress(completed_items, total_items) => {
            let message = normalize_operation_message(message)?;
            Ok(CatalogOperation::Failed {
                completed_items,
                total_items,
                message,
                updated_at_unix_seconds: now,
            })
        }
        _ => Err(
            "operation progress must have a positive total and completed items at or below the total",
        ),
    }
}

fn valid_progress(completed_items: u32, total_items: u32) -> bool {
    total_items > 0 && completed_items <= total_items
}

fn normalize_operation_message(message: String) -> std::result::Result<String, &'static str> {
    let message = message.trim().to_owned();
    if message.is_empty()
        || message.len() > MAX_OPERATION_MESSAGE_BYTES
        || message.chars().any(char::is_control)
    {
        return Err(
            "operation failure message must contain 1 to 256 UTF-8 bytes without control characters",
        );
    }
    Ok(message)
}

async fn read_json<T: for<'de> Deserialize<'de>>(request: &mut Request) -> Option<T> {
    serde_json::from_str(&request.text().await.ok()?).ok()
}

pub(crate) fn list_query(
    request: &Request,
) -> std::result::Result<(Option<WorkQueueId>, u16), &'static str> {
    let url = request.url().map_err(|_| "queue catalog URL is invalid")?;
    let mut before = None;
    let mut limit = DEFAULT_CATALOG_PAGE_LIMIT;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "before_queue_id" => {
                before = Some(
                    value
                        .parse()
                        .map_err(|_| "before_queue_id must be a canonical UUIDv7")?,
                );
            }
            "limit" => {
                limit = value
                    .parse()
                    .map_err(|_| "catalog limit must be an integer from 1 to 100")?;
            }
            _ => return Err("queue catalog query contains an unknown field"),
        }
    }
    if limit == 0 || limit > MAX_CATALOG_PAGE_LIMIT {
        return Err("catalog limit must be an integer from 1 to 100");
    }
    Ok((before, limit))
}

fn normalize_label(label: Option<String>) -> std::result::Result<Option<String>, &'static str> {
    let Some(label) = label else {
        return Ok(None);
    };
    let label = label.trim().to_owned();
    if label.is_empty()
        || label.len() > MAX_QUEUE_LABEL_BYTES
        || label.chars().any(char::is_control)
    {
        return Err("queue label must contain 1 to 80 UTF-8 bytes without control characters");
    }
    Ok(Some(label))
}

fn gateway_authority(request: &Request) -> GatewayAuthority {
    request
        .headers()
        .get(AUTHORITY_HEADER)
        .ok()
        .flatten()
        .map_or(GatewayAuthority::Anonymous, |value| {
            GatewayAuthority::parse(&value)
        })
}

#[derive(Deserialize)]
struct CatalogEntryDto {
    queue_id: String,
    label: Option<String>,
    registered_at: i64,
    updated_at: i64,
    operations: String,
}

impl CatalogEntryDto {
    fn into_entry(self) -> Result<CatalogEntry> {
        Ok(CatalogEntry {
            queue_id: self.queue_id.parse().map_err(|_| {
                worker::Error::RustError("stored catalog queue id is invalid".into())
            })?,
            label: self.label,
            registered_at_unix_seconds: self.registered_at,
            updated_at_unix_seconds: self.updated_at,
            operations: serde_json::from_str(&self.operations).map_err(|_| {
                worker::Error::RustError("stored queue operations are invalid".into())
            })?,
        })
    }
}

#[derive(Deserialize)]
struct CatalogOperationsDto {
    operations: String,
}

#[cfg(test)]
mod tests {
    use super::{
        CatalogOperationUpdate, MAX_OPERATION_MESSAGE_BYTES, MAX_QUEUE_LABEL_BYTES,
        catalog_operation_from_update, normalize_label,
    };

    #[test]
    fn queue_labels_are_trimmed_and_bounded() {
        assert_eq!(
            normalize_label(Some("  nightly scan  ".into())).unwrap(),
            Some("nightly scan".into())
        );
        assert!(normalize_label(Some(String::new())).is_err());
        assert!(normalize_label(Some("x".repeat(MAX_QUEUE_LABEL_BYTES + 1))).is_err());
        assert!(normalize_label(Some("bad\nlabel".into())).is_err());
        assert_eq!(normalize_label(None).unwrap(), None);
    }

    #[test]
    fn operation_progress_rejects_impossible_counts_and_messages() {
        assert!(
            catalog_operation_from_update(
                CatalogOperationUpdate::Running {
                    completed_items: 5,
                    total_items: 4
                },
                10
            )
            .is_err()
        );
        assert!(
            catalog_operation_from_update(CatalogOperationUpdate::Completed { total_items: 0 }, 10)
                .is_err()
        );
        assert!(
            catalog_operation_from_update(
                CatalogOperationUpdate::Failed {
                    completed_items: 1,
                    total_items: 2,
                    message: "x".repeat(MAX_OPERATION_MESSAGE_BYTES + 1),
                },
                10
            )
            .is_err()
        );
    }
}
