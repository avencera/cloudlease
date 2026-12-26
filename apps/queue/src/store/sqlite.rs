//! Durable Object SQLite implementation of the queue store
//!
//! Every method runs one or more `sql.exec` calls and returns without
//! suspending. The Durable Object runtime coalesces the writes of one
//! uninterrupted synchronous run into a single atomic transaction, which is
//! what makes a multi-statement transition safe without an explicit
//! `BEGIN`/`COMMIT`.

use std::{
    cell::{Cell, OnceCell},
    num::NonZeroU64,
    rc::Rc,
};

use cloudlease_queue::{
    ArtifactAccessSpec, BootstrapClaims, CapabilityDigest, LeaseId, ManagedPoolId,
    ManagedReusePolicy, MaximumActiveLeases, MutationId, QueueProtocol, QueueRequest,
    RequestDigest, WorkUnitEvent, WorkUnitId, WorkUnitState, WorkerCredentialHash, WorkerId,
    WorkerLogStream, WorkerTelemetrySample,
};
use serde::Deserialize;
use worker::{SqlStorage, SqlStorageValue};

use super::{
    CompletedUnitResultHeader, CompletedUnitResultRow, LeaseRow, LeaseStatus,
    ManagedClaimsCloseReason, ManagedWorkerAdmissionRow, ManagedWorkerAdmissionState,
    ManagedWorkerLeaseActivity, MutationOperation, MutationRow, NewUnitEvent, QueueControlRow,
    QueuePolicy, QueueRow, QueueStore, QueueWorkerSource, StoreError, UnitLease, UnitRow,
    UnitStats, UnitSummaryLeaseRow, UnitSummaryRow, WorkerAdmissionRow, WorkerLeaseStats,
    WorkerLogRow, WorkerRow, WorkerTelemetryRow,
};
use crate::service::{
    claim_mode_label, failure_category_label, parse_claim_mode, parse_failure_category,
    parse_queue_state, parse_unit_state, queue_state_label, unit_state_label,
};

const UNIT_COLUMNS: &str = "unit_id, ordinal, payload, payload_digest, artifact_access_specs, progress_total, state, \
     attempt_count, active_lease_id, result_digest, result, failure_category, failure_reason, \
     created_at, updated_at";
const LEASE_COLUMNS: &str = "lease_id, unit_id, worker_id, claim_mutation_id, issued_at, \
     last_observed_at, expires_at, attempt, progress_completed, rate_per_second, \
     last_mutation_id, status, result_digest, failure_category, failure_reason, finished_at";

/// Whether this object's durable schema exists
///
/// Storage is asked at most once per object. The answer cannot go stale: nothing
/// drops the schema, and the one call that creates it records the new answer.
#[derive(Debug, Clone, Copy, Default)]
enum Schema {
    /// Durable storage has not been asked yet
    #[default]
    Unknown,
    /// The base schema exists but migrations have not all succeeded
    Present,
    /// All migrations succeeded on this instance
    Ready,
    /// The object holds no schema, so it holds no queue either
    Absent,
}

/// Schema state shared by the synchronous stores of one Durable Object instance
#[derive(Default)]
pub struct QueueSchema(Rc<Cell<Schema>>);

impl QueueSchema {
    /// Binds storage without materializing an unknown queue
    pub fn open(&self, sql: SqlStorage) -> SqliteQueueStore {
        SqliteQueueStore {
            sql,
            schema: Rc::clone(&self.0),
            header: OnceCell::new(),
        }
    }
}

/// Durable Object SQLite storage for exactly one queue
///
/// Binding a store creates nothing. An object materializes its tables only when
/// [`Self::create_schema`] runs, which keeps a request that merely names a queue
/// identity from leaving durable storage behind.
pub struct SqliteQueueStore {
    sql: SqlStorage,
    schema: Rc<Cell<Schema>>,
    // one synchronous phase only: a new store after an await sees intervening writes
    header: OnceCell<QueueRow>,
}

impl SqliteQueueStore {
    /// Creates the durable schema if it does not already exist
    ///
    /// This is the only write an object accepts before it holds a queue, so the
    /// caller must have proven admin authority first.
    pub fn create_schema(&mut self) -> Result<(), StoreError> {
        if matches!(self.schema.get(), Schema::Ready) {
            return Ok(());
        }
        for statement in SCHEMA {
            self.execute(statement, None)?;
        }
        self.schema.set(Schema::Present);
        self.apply_migrations()
    }

    /// Adds current tables to an initialized queue without materializing an unknown object
    pub fn migrate_existing_schema(&mut self) -> Result<(), StoreError> {
        if matches!(self.schema.get(), Schema::Ready) || !self.schema_present()? {
            return Ok(());
        }

        self.apply_migrations()
    }

    fn apply_migrations(&self) -> Result<(), StoreError> {
        self.execute(SCHEMA_MIGRATIONS_SCHEMA, None)?;
        let applied = self
            .rows::<SchemaMigrationDto>("SELECT version FROM schema_migrations", None)?
            .into_iter()
            .map(|row| row.version)
            .collect::<Vec<_>>();

        if !applied.contains(&1) {
            self.execute(QUEUE_CONTROLS_V1_SCHEMA, None)?;
            self.record_migration(1)?;
        }
        if !applied.contains(&2) {
            let has_claim_mode = self
                .rows::<SchemaColumnDto>("PRAGMA table_info(queue_controls)", None)?
                .iter()
                .any(|column| column.name == "claim_mode");
            if !has_claim_mode {
                self.execute(
                    "ALTER TABLE queue_controls ADD COLUMN claim_mode TEXT NOT NULL DEFAULT 'open'",
                    None,
                )?;
            }
            self.record_migration(2)?;
        }
        if !applied.contains(&3) {
            let columns = self.rows::<SchemaColumnDto>("PRAGMA table_info(queue)", None)?;
            if !columns.iter().any(|column| column.name == "worker_source") {
                self.execute(
                    "ALTER TABLE queue ADD COLUMN worker_source TEXT NOT NULL DEFAULT 'external'",
                    None,
                )?;
            }
            if !columns
                .iter()
                .any(|column| column.name == "managed_pool_id")
            {
                self.execute("ALTER TABLE queue ADD COLUMN managed_pool_id TEXT", None)?;
            }
            self.execute(MANAGED_WORKERS_V3_SCHEMA, None)?;
            self.execute(MANAGED_WORKERS_V3_INDEX, None)?;
            self.record_migration(3)?;
        }
        if !applied.contains(&4) {
            let columns =
                self.rows::<SchemaColumnDto>("PRAGMA table_info(managed_workers)", None)?;
            if !columns
                .iter()
                .any(|column| column.name == "lease_finished_at")
            {
                self.execute(
                    "ALTER TABLE managed_workers ADD COLUMN lease_finished_at INTEGER",
                    None,
                )?;
            }
            self.record_migration(4)?;
        }
        if !applied.contains(&5) {
            self.execute(WORKER_TELEMETRY_V5_SCHEMA, None)?;
            self.execute(WORKER_LOGS_V5_SCHEMA, None)?;
            self.record_migration(5)?;
        }
        if !applied.contains(&6) {
            let columns =
                self.rows::<SchemaColumnDto>("PRAGMA table_info(managed_workers)", None)?;
            if !columns
                .iter()
                .any(|column| column.name == "claims_closed_at")
            {
                self.execute(
                    "ALTER TABLE managed_workers ADD COLUMN claims_closed_at INTEGER",
                    None,
                )?;
            }
            if !columns
                .iter()
                .any(|column| column.name == "claims_close_reason")
            {
                self.execute(
                    "ALTER TABLE managed_workers ADD COLUMN claims_close_reason TEXT",
                    None,
                )?;
            }
            self.execute(
                "UPDATE managed_workers
                 SET claims_closed_at = lease_finished_at,
                     claims_close_reason = 'single_lease_finished'
                 WHERE lease_finished_at IS NOT NULL
                   AND claims_closed_at IS NULL
                   AND EXISTS (
                       SELECT 1 FROM queue
                       WHERE singleton = 0 AND worker_source = 'managed_single_lease'
                   )",
                None,
            )?;
            self.record_migration(6)?;
        }
        if !applied.contains(&7) {
            let queue_columns = self.rows::<SchemaColumnDto>("PRAGMA table_info(queue)", None)?;
            if !queue_columns.iter().any(|column| column.name == "protocol") {
                self.execute("ALTER TABLE queue ADD COLUMN protocol TEXT", None)?;
            }
            let unit_columns = self.rows::<SchemaColumnDto>("PRAGMA table_info(units)", None)?;
            if !unit_columns
                .iter()
                .any(|column| column.name == "artifact_access_specs")
            {
                self.execute(
                    "ALTER TABLE units ADD COLUMN artifact_access_specs TEXT",
                    None,
                )?;
            }
            self.record_migration(7)?;
        }
        if !applied.contains(&8) {
            self.execute(
                "CREATE TABLE IF NOT EXISTS queue_policy (
                    request_digest TEXT PRIMARY KEY, policy TEXT NOT NULL
                )",
                None,
            )?;
            self.project_policy()?;
            self.record_migration(8)?;
        }
        self.schema.set(Schema::Ready);
        Ok(())
    }

    // the definition never changes, so project it once for existing queues
    // and once on creation, not when a lease or a control changes
    fn project_policy(&self) -> Result<(), StoreError> {
        self.execute(
            "INSERT OR REPLACE INTO queue_policy (request_digest, policy)
             SELECT request_digest, json_remove(request, '$.workload_payload') FROM queue",
            None,
        )?;
        Ok(())
    }

    fn record_migration(&self, version: u32) -> Result<(), StoreError> {
        self.execute(
            "INSERT OR IGNORE INTO schema_migrations (version) VALUES (?)",
            Some(vec![i64::from(version).into()]),
        )?;
        Ok(())
    }

    /// Returns whether the durable schema exists, asking storage at most once
    fn schema_present(&self) -> Result<bool, StoreError> {
        match self.schema.get() {
            Schema::Present | Schema::Ready => return Ok(true),
            Schema::Absent => return Ok(false),
            Schema::Unknown => {}
        }
        let present = self
            .rows::<CountDto>(
                "SELECT COUNT(*) AS count FROM sqlite_master \
                 WHERE type = 'table' AND name = 'queue'",
                None,
            )?
            .first()
            .is_some_and(|row| row.count > 0);
        self.schema.set(if present {
            Schema::Present
        } else {
            Schema::Absent
        });
        Ok(present)
    }

    fn execute(
        &self,
        query: &str,
        bindings: Option<Vec<SqlStorageValue>>,
    ) -> Result<worker::SqlCursor, StoreError> {
        self.sql.exec(query, bindings).map_err(StoreError::backend)
    }

    fn rows<T: serde::de::DeserializeOwned>(
        &self,
        sql: &str,
        bindings: Option<Vec<SqlStorageValue>>,
    ) -> Result<Vec<T>, StoreError> {
        self.execute(sql, bindings)?
            .to_array()
            .map_err(StoreError::backend)
    }

    /// Reads rows, answering as empty state when the object holds no schema
    fn query<T: serde::de::DeserializeOwned>(
        &self,
        sql: &str,
        bindings: Option<Vec<SqlStorageValue>>,
    ) -> Result<Vec<T>, StoreError> {
        if !self.schema_present()? {
            return Ok(Vec::new());
        }
        self.rows(sql, bindings)
    }

    fn query_one<T: serde::de::DeserializeOwned>(
        &self,
        sql: &str,
        bindings: Option<Vec<SqlStorageValue>>,
    ) -> Result<Option<T>, StoreError> {
        Ok(self.query(sql, bindings)?.into_iter().next())
    }

    /// Applies a write, which no object reaches before its schema exists
    fn write(&self, sql: &str, bindings: Option<Vec<SqlStorageValue>>) -> Result<(), StoreError> {
        if !self.schema_present()? {
            return Err(StoreError::Corrupt("durable schema was never created"));
        }
        self.execute(sql, bindings)?;
        Ok(())
    }
}

impl QueueStore for SqliteQueueStore {
    fn queue(&self) -> Result<Option<QueueRow>, StoreError> {
        if let Some(header) = self.header.get() {
            return Ok(Some(header.clone()));
        }
        let row = self.query_one::<QueueDto>(
            "SELECT q.queue_id, q.request_digest, p.policy, q.protocol, q.state, q.credential_hash, \
             q.worker_source, q.managed_pool_id, \
             q.created_at, q.updated_at, c.max_active_leases, c.claim_mode \
             FROM queue AS q LEFT JOIN queue_policy AS p ON p.request_digest = q.request_digest \
             LEFT JOIN queue_controls AS c ON c.singleton = q.singleton \
             WHERE q.singleton = 0",
            None,
        )?
        .map(QueueDto::into_row)
        .transpose()?;
        if let Some(queue) = &row {
            self.header
                .set(queue.clone())
                .expect("header is not loaded yet");
        }
        Ok(row)
    }

    fn queue_request(&self, queue: &QueueRow) -> Result<QueueRequest, StoreError> {
        let row = self
            .query_one::<RequestDto>(
                "SELECT request FROM queue WHERE singleton = 0 AND request_digest = ?",
                Some(vec![queue.request_digest.as_str().into()]),
            )?
            .ok_or(StoreError::Corrupt("missing queue request"))?;
        let request: QueueRequest = serde_json::from_str(&row.request)
            .map_err(|_| StoreError::Corrupt("stored queue request is not valid"))?;
        if request.queue_id != queue.queue_id || QueuePolicy::from(&request) != queue.policy {
            return Err(StoreError::Corrupt(
                "stored queue request differs from its header",
            ));
        }
        Ok(request)
    }

    fn create_queue(
        &mut self,
        request: &QueueRequest,
        digest: RequestDigest,
        source: &QueueWorkerSource,
        now: i64,
    ) -> Result<(), StoreError> {
        let (worker_source, managed_pool_id, credential_hash) = match source {
            QueueWorkerSource::External(credential_hash) => {
                ("external", None, credential_hash.to_hex())
            }
            QueueWorkerSource::Managed { pool_id, reuse } => (
                match reuse {
                    ManagedReusePolicy::SingleLease => "managed_single_lease",
                    ManagedReusePolicy::QueueLifetime => "managed_queue_lifetime",
                },
                Some(pool_id.as_str()),
                WorkerCredentialHash::from_bytes(&[0_u8; 32])
                    .expect("a fixed SHA-256 verifier is valid")
                    .to_hex(),
            ),
        };
        self.write(
            "INSERT INTO queue (singleton, queue_id, request_digest, request, protocol, state, \
             credential_hash, worker_source, managed_pool_id, created_at, updated_at) \
             VALUES (0, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            Some(vec![
                request.queue_id.as_str().into(),
                digest.as_str().into(),
                serde_json::to_string(request)
                    .map_err(StoreError::backend)?
                    .into(),
                serde_json::to_string(&request.protocol)
                    .map_err(StoreError::backend)?
                    .into(),
                "active".into(),
                credential_hash.into(),
                worker_source.into(),
                managed_pool_id.map_or(SqlStorageValue::Null, Into::into),
                now.into(),
                now.into(),
            ]),
        )?;
        self.project_policy()?;
        self.write(
            "INSERT INTO queue_controls (singleton, max_active_leases, claim_mode) VALUES (0, ?, 'open')",
            Some(vec![i64::from(request.max_active_leases.get()).into()]),
        )
    }

    fn put_queue(&mut self, queue: &QueueRow) -> Result<(), StoreError> {
        self.header.take();
        self.write(
            "UPDATE queue SET state = ?, updated_at = ? WHERE singleton = 0",
            Some(vec![
                queue_state_label(queue.state).into(),
                queue.updated_at.into(),
            ]),
        )?;
        self.write(
            "INSERT OR REPLACE INTO queue_controls \
             (singleton, max_active_leases, claim_mode) VALUES (0, ?, ?)",
            Some(vec![
                i64::from(queue.controls.max_active_leases.get()).into(),
                claim_mode_label(queue.controls.claim_mode).into(),
            ]),
        )
    }

    fn unit(&self, unit_id: &WorkUnitId) -> Result<Option<UnitRow>, StoreError> {
        self.query_one::<UnitDto>(
            &format!("SELECT {UNIT_COLUMNS} FROM units WHERE unit_id = ?"),
            Some(vec![unit_id.as_str().into()]),
        )?
        .map(UnitDto::into_row)
        .transpose()
    }

    fn units(&self) -> Result<Vec<UnitRow>, StoreError> {
        self.query::<UnitDto>(
            &format!("SELECT {UNIT_COLUMNS} FROM units ORDER BY ordinal ASC"),
            None,
        )?
        .into_iter()
        .map(UnitDto::into_row)
        .collect()
    }

    fn unit_lease(&self, id: &WorkUnitId) -> Result<Option<UnitLease>, StoreError> {
        self.query_one::<UnitLeaseDto>(
            "SELECT state, active_lease_id, progress_total FROM units WHERE unit_id = ?",
            Some(vec![id.as_str().into()]),
        )?
        .map(UnitLeaseDto::into_row)
        .transpose()
    }

    fn cancel_unit(&mut self, id: &WorkUnitId, lease: LeaseId, now: i64) -> Result<(), StoreError> {
        self.write(
            "UPDATE units SET state = 'cancelled', active_lease_id = NULL, updated_at = ?
             WHERE unit_id = ? AND active_lease_id = ?",
            Some(vec![
                now.into(),
                id.as_str().into(),
                lease.to_string().into(),
            ]),
        )
    }

    fn remaining_progress(&self) -> Result<u64, StoreError> {
        // a million 53-bit totals can overflow both SQLite SUM and a JS number
        // sum two limbs with at most 27 bits each before saturating in Rust
        let row = self
            .query_one::<RemainingDto>(
                "WITH progress AS (
                SELECT MAX(0, u.progress_total - COALESCE(l.progress_completed, 0)) AS remaining
                FROM units u LEFT JOIN leases l
                  ON u.state = 'leased' AND u.active_lease_id = l.lease_id AND l.status = 'active'
                WHERE u.state IN ('pending', 'leased') AND u.progress_total IS NOT NULL
             )
             SELECT COALESCE(SUM(remaining >> 26), 0) AS high,
                    COALESCE(SUM(remaining & ((1 << 26) - 1)), 0) AS low FROM progress",
                None,
            )?
            .ok_or(StoreError::Corrupt("missing remaining progress aggregate"))?;
        Ok(row.high.saturating_mul(1 << 26).saturating_add(row.low))
    }

    fn unit_stats(&self) -> Result<Vec<UnitStats>, StoreError> {
        self.query::<UnitStatsDto>(
            "SELECT state, COUNT(*) AS count, SUM(attempt_count) AS attempt_count,
                    SUM(MAX(0, attempt_count - 1)) AS reschedule_count
             FROM units GROUP BY state",
            None,
        )?
        .into_iter()
        .map(UnitStatsDto::into_stats)
        .collect()
    }

    fn unit_summary_page(
        &self,
        states: Option<&[WorkUnitState]>,
        after_ordinal: Option<u64>,
        limit: u16,
    ) -> Result<Vec<UnitSummaryRow>, StoreError> {
        let mut predicates = Vec::new();
        let mut bindings = Vec::new();
        if let Some(after_ordinal) = after_ordinal {
            predicates.push("u.ordinal > ?".to_owned());
            bindings.push(integer(after_ordinal)?);
        }
        if let Some(states) = states {
            predicates.push(format!(
                "u.state IN ({})",
                vec!["?"; states.len()].join(", ")
            ));
            bindings.extend(states.iter().map(|state| unit_state_label(*state).into()));
        }
        let filter = if predicates.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", predicates.join(" AND "))
        };
        bindings.push(integer(u64::from(limit) + 1)?);
        self.query::<UnitSummaryDto>(
            &format!(
                "SELECT u.unit_id, u.ordinal, u.state, u.attempt_count, u.progress_total, \
                 u.result_digest, u.failure_category, u.failure_reason, u.updated_at, \
                 l.lease_id, l.worker_id, l.progress_completed, l.rate_per_second \
                 FROM units AS u LEFT JOIN leases AS l \
                 ON l.lease_id = u.active_lease_id AND l.status = 'active' \
                 {filter} ORDER BY u.ordinal ASC LIMIT ?"
            ),
            Some(bindings),
        )?
        .into_iter()
        .map(UnitSummaryDto::into_row)
        .collect()
    }

    fn completed_unit_result_headers(
        &self,
        after_ordinal: Option<u64>,
        limit: u16,
    ) -> Result<Vec<CompletedUnitResultHeader>, StoreError> {
        let (filter, mut bindings) = if let Some(after_ordinal) = after_ordinal {
            ("AND ordinal > ?", vec![integer(after_ordinal)?])
        } else {
            ("", Vec::new())
        };
        bindings.push(integer(u64::from(limit) + 1)?);

        self.query::<CompletedUnitResultHeaderDto>(
            &format!(
                "SELECT unit_id, ordinal, result_digest, \
                 length(CAST(result AS BLOB)) AS result_length \
                 FROM units WHERE state = 'completed' {filter} \
                 ORDER BY ordinal ASC LIMIT ?"
            ),
            Some(bindings),
        )?
        .into_iter()
        .map(CompletedUnitResultHeaderDto::into_row)
        .collect()
    }

    fn completed_unit_results(
        &self,
        after_ordinal: Option<u64>,
        through_ordinal: u64,
    ) -> Result<Vec<CompletedUnitResultRow>, StoreError> {
        let (filter, mut bindings) = if let Some(after_ordinal) = after_ordinal {
            ("AND ordinal > ?", vec![integer(after_ordinal)?])
        } else {
            ("", Vec::new())
        };
        bindings.push(integer(through_ordinal)?);

        self.query::<CompletedUnitResultDto>(
            &format!(
                "SELECT unit_id, ordinal, result_digest, result FROM units \
                 WHERE state = 'completed' {filter} AND ordinal <= ? ORDER BY ordinal ASC"
            ),
            Some(bindings),
        )?
        .into_iter()
        .map(CompletedUnitResultDto::into_row)
        .collect()
    }

    fn units_in_state(&self, state: WorkUnitState) -> Result<Vec<UnitRow>, StoreError> {
        self.query::<UnitDto>(
            &format!("SELECT {UNIT_COLUMNS} FROM units WHERE state = ? ORDER BY ordinal ASC"),
            Some(vec![unit_state_label(state).into()]),
        )?
        .into_iter()
        .map(UnitDto::into_row)
        .collect()
    }

    fn next_claimable_unit(&self) -> Result<Option<UnitRow>, StoreError> {
        self.query_one::<UnitDto>(
            &format!(
                "SELECT {UNIT_COLUMNS} FROM units WHERE state = 'pending' \
                 ORDER BY attempt_count DESC, ordinal ASC LIMIT 1"
            ),
            None,
        )?
        .map(UnitDto::into_row)
        .transpose()
    }

    fn put_unit(&mut self, unit: &UnitRow) -> Result<(), StoreError> {
        self.write(
            &format!(
                "INSERT OR REPLACE INTO units ({UNIT_COLUMNS}) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
            ),
            Some(vec![
                unit.unit_id.as_str().into(),
                integer(unit.ordinal)?,
                unit.payload.clone().into(),
                unit.payload_digest.as_str().into(),
                serde_json::to_string(&unit.artifact_access_specs)
                    .map_err(StoreError::backend)?
                    .into(),
                optional_count(unit.progress_total.map(NonZeroU64::get))?,
                unit_state_label(unit.state).into(),
                integer(unit.attempt_count)?,
                text(unit.active_lease_id.map(|id| id.to_string())),
                text(unit.result_digest.as_ref().map(ToString::to_string)),
                text(unit.result.clone()),
                text(
                    unit.failure_category
                        .map(|category| failure_category_label(category).to_owned()),
                ),
                text(unit.failure_reason.clone()),
                unit.created_at.into(),
                unit.updated_at.into(),
            ]),
        )
    }

    fn lease(&self, lease_id: LeaseId) -> Result<Option<LeaseRow>, StoreError> {
        self.query_one::<LeaseDto>(
            &format!("SELECT {LEASE_COLUMNS} FROM leases WHERE lease_id = ?"),
            Some(vec![lease_id.to_string().into()]),
        )?
        .map(LeaseDto::into_row)
        .transpose()
    }

    fn lease_by_claim(
        &self,
        worker_id: &WorkerId,
        mutation_id: &MutationId,
    ) -> Result<Option<LeaseRow>, StoreError> {
        self.query_one::<LeaseDto>(
            &format!(
                "SELECT {LEASE_COLUMNS} FROM leases WHERE worker_id = ? AND claim_mutation_id = ?"
            ),
            Some(vec![worker_id.as_str().into(), mutation_id.as_str().into()]),
        )?
        .map(LeaseDto::into_row)
        .transpose()
    }

    fn active_leases(&self) -> Result<Vec<LeaseRow>, StoreError> {
        self.query::<LeaseDto>(
            &format!("SELECT {LEASE_COLUMNS} FROM leases WHERE status = 'active'"),
            None,
        )?
        .into_iter()
        .map(LeaseDto::into_row)
        .collect()
    }

    fn active_lease_count(&self) -> Result<u64, StoreError> {
        Ok(self
            .query_one::<CountDto>(
                "SELECT COUNT(*) AS count FROM leases WHERE status = 'active'",
                None,
            )?
            .map_or(0, |row| row.count))
    }

    fn expired_active_leases(&self, now: i64) -> Result<Vec<LeaseRow>, StoreError> {
        self.query::<LeaseDto>(
            &format!(
                "SELECT {LEASE_COLUMNS} FROM leases WHERE status = 'active' AND expires_at <= ?"
            ),
            Some(vec![now.into()]),
        )?
        .into_iter()
        .map(LeaseDto::into_row)
        .collect()
    }

    fn earliest_active_lease_expiry(&self) -> Result<Option<i64>, StoreError> {
        Ok(self
            .query_one::<ExpiryDto>(
                "SELECT MIN(expires_at) AS expiry FROM leases WHERE status = 'active'",
                None,
            )?
            .and_then(|row| row.expiry))
    }

    fn put_lease(&mut self, lease: &LeaseRow) -> Result<(), StoreError> {
        self.write(
            &format!(
                "INSERT OR REPLACE INTO leases ({LEASE_COLUMNS}) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
            ),
            Some(vec![
                lease.lease_id.to_string().into(),
                lease.unit_id.as_str().into(),
                lease.worker_id.as_str().into(),
                lease.claim_mutation_id.as_str().into(),
                lease.issued_at.into(),
                lease.last_observed_at.into(),
                lease.expires_at.into(),
                integer(lease.attempt)?,
                integer(lease.progress_completed)?,
                lease
                    .rate_per_second
                    .map_or(SqlStorageValue::Null, SqlStorageValue::Float),
                text(lease.last_mutation_id.as_ref().map(ToString::to_string)),
                lease.status.as_str().into(),
                text(lease.result_digest.as_ref().map(ToString::to_string)),
                text(
                    lease
                        .failure_category
                        .map(|category| failure_category_label(category).to_owned()),
                ),
                text(lease.failure_reason.clone()),
                lease
                    .finished_at
                    .map_or(SqlStorageValue::Null, SqlStorageValue::Integer),
            ]),
        )
    }

    fn mutation(&self, mutation_id: &MutationId) -> Result<Option<MutationRow>, StoreError> {
        self.query_one::<MutationDto>(
            "SELECT mutation_id, operation, request_digest, outcome, created_at \
             FROM mutations WHERE mutation_id = ?",
            Some(vec![mutation_id.as_str().into()]),
        )?
        .map(MutationDto::into_row)
        .transpose()
    }

    fn put_mutation(&mut self, mutation: &MutationRow) -> Result<(), StoreError> {
        self.write(
            "INSERT OR REPLACE INTO mutations (mutation_id, operation, request_digest, outcome, \
             created_at) VALUES (?, ?, ?, ?, ?)",
            Some(vec![
                mutation.mutation_id.as_str().into(),
                mutation.operation.as_str().into(),
                mutation.request_digest.as_str().into(),
                mutation.outcome.clone().into(),
                mutation.created_at.into(),
            ]),
        )
    }

    fn prune_renew_mutations(&mut self, before: i64) -> Result<(), StoreError> {
        self.write(
            "DELETE FROM mutations WHERE operation = 'renew' AND created_at < ?",
            Some(vec![before.into()]),
        )
    }

    fn worker(&self, worker_id: &WorkerId) -> Result<Option<WorkerRow>, StoreError> {
        self.query_one::<WorkerDto>(
            "SELECT worker_id, registered_at, last_seen_at, last_mutation_id \
             FROM workers WHERE worker_id = ?",
            Some(vec![worker_id.as_str().into()]),
        )?
        .map(WorkerDto::into_row)
        .transpose()
    }

    fn workers(&self) -> Result<Vec<WorkerRow>, StoreError> {
        self.query::<WorkerDto>(
            "SELECT worker_id, registered_at, last_seen_at, last_mutation_id \
             FROM workers ORDER BY worker_id ASC",
            None,
        )?
        .into_iter()
        .map(WorkerDto::into_row)
        .collect()
    }

    fn put_worker(&mut self, worker: &WorkerRow) -> Result<(), StoreError> {
        self.write(
            "INSERT OR REPLACE INTO workers (worker_id, registered_at, last_seen_at, \
             last_mutation_id) VALUES (?, ?, ?, ?)",
            Some(vec![
                worker.worker_id.as_str().into(),
                worker.registered_at.into(),
                worker.last_seen_at.into(),
                worker.last_mutation_id.as_str().into(),
            ]),
        )
    }

    fn put_worker_telemetry(&mut self, row: &WorkerTelemetryRow) -> Result<(), StoreError> {
        let sample = &row.sample;
        self.write(
            "INSERT OR REPLACE INTO worker_telemetry (worker_id, gpu_name, \
             gpu_utilization_percent, gpu_temperature_celsius, gpu_memory_used_mib, \
             gpu_memory_total_mib, provider_instance_id, observed_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            Some(vec![
                row.worker_id.as_str().into(),
                text(sample.gpu_name.clone()),
                optional_int(sample.gpu_utilization_percent.map(i64::from)),
                optional_int(sample.gpu_temperature_celsius.map(i64::from)),
                optional_int(sample.gpu_memory_used_mib.map(i64::from)),
                optional_int(sample.gpu_memory_total_mib.map(i64::from)),
                text(sample.provider_instance_id.clone()),
                sample.observed_at_unix_seconds.into(),
            ]),
        )
    }

    fn worker_telemetry(&self) -> Result<Vec<WorkerTelemetryRow>, StoreError> {
        self.query::<WorkerTelemetryDto>(
            "SELECT worker_id, gpu_name, gpu_utilization_percent, gpu_temperature_celsius, \
             gpu_memory_used_mib, gpu_memory_total_mib, provider_instance_id, observed_at \
             FROM worker_telemetry",
            None,
        )?
        .into_iter()
        .map(WorkerTelemetryDto::into_row)
        .collect()
    }

    fn append_worker_logs(&mut self, lines: &[WorkerLogRow]) -> Result<(), StoreError> {
        for line in lines {
            self.write(
                "INSERT OR IGNORE INTO worker_logs (worker_id, sequence, stream, observed_at, \
                 text) VALUES (?, ?, ?, ?, ?)",
                Some(vec![
                    line.worker_id.as_str().into(),
                    integer(line.sequence)?,
                    log_stream_label(line.stream).into(),
                    line.observed_at.into(),
                    line.text.clone().into(),
                ]),
            )?;
        }
        Ok(())
    }

    fn prune_worker_logs(
        &mut self,
        worker_id: &WorkerId,
        keep_rows: u64,
    ) -> Result<(), StoreError> {
        // the subquery names the newest sequence that falls outside the cap, and
        // yields NULL while the worker holds fewer rows, which deletes nothing
        self.write(
            "DELETE FROM worker_logs WHERE worker_id = ? AND sequence <= \
             (SELECT sequence FROM worker_logs WHERE worker_id = ? \
             ORDER BY sequence DESC LIMIT 1 OFFSET ?)",
            Some(vec![
                worker_id.as_str().into(),
                worker_id.as_str().into(),
                integer(keep_rows)?,
            ]),
        )
    }

    fn worker_logs(
        &self,
        worker_id: &WorkerId,
        after_sequence: u64,
        limit: u16,
    ) -> Result<Vec<WorkerLogRow>, StoreError> {
        self.query::<WorkerLogDto>(
            "SELECT worker_id, sequence, stream, observed_at, text FROM worker_logs \
             WHERE worker_id = ? AND sequence > ? ORDER BY sequence ASC LIMIT ?",
            Some(vec![
                worker_id.as_str().into(),
                integer(after_sequence)?,
                i64::from(limit).into(),
            ]),
        )?
        .into_iter()
        .map(WorkerLogDto::into_row)
        .collect()
    }

    fn has_worker_observability(&self) -> Result<bool, StoreError> {
        let count = self
            .query_one::<CountDto>(
                "SELECT (SELECT COUNT(*) FROM worker_telemetry) \
                 + (SELECT COUNT(*) FROM worker_logs) AS count",
                None,
            )?
            .map_or(0, |row| row.count);
        Ok(count > 0)
    }

    fn clear_worker_observability(&mut self) -> Result<(), StoreError> {
        self.write("DELETE FROM worker_telemetry", None)?;
        self.write("DELETE FROM worker_logs", None)
    }

    fn worker_lease_stats(&self) -> Result<Vec<WorkerLeaseStats>, StoreError> {
        let rows = self.query::<WorkerLeaseStatDto>(
            "SELECT worker_id, status, COUNT(*) AS count FROM leases \
             GROUP BY worker_id, status",
            None,
        )?;
        let mut stats: Vec<WorkerLeaseStats> = Vec::new();
        for row in rows {
            let worker_id: WorkerId = parse(&row.worker_id, "worker id")?;
            let status = LeaseStatus::parse(&row.status)?;
            let entry = match stats.iter_mut().find(|entry| entry.worker_id == worker_id) {
                Some(entry) => entry,
                None => {
                    stats.push(WorkerLeaseStats {
                        worker_id,
                        failed: 0,
                        retryable_failed: 0,
                        expired: 0,
                    });
                    stats.last_mut().expect("row was just pushed")
                }
            };
            match status {
                LeaseStatus::Failed => entry.failed += row.count,
                LeaseStatus::RetryableFailed => entry.retryable_failed += row.count,
                LeaseStatus::Expired => entry.expired += row.count,
                LeaseStatus::Active | LeaseStatus::Completed | LeaseStatus::Cancelled => {}
            }
        }
        Ok(stats)
    }

    fn worker_admission(
        &self,
        worker_id: &WorkerId,
    ) -> Result<Option<WorkerAdmissionRow>, StoreError> {
        self.query_one::<WorkerAdmissionDto>(
            "SELECT worker_id, capability_digest, credential_hash, expires_at \
             FROM worker_admissions WHERE worker_id = ?",
            Some(vec![worker_id.as_str().into()]),
        )?
        .map(WorkerAdmissionDto::into_row)
        .transpose()
    }

    fn put_worker_admission(&mut self, admission: &WorkerAdmissionRow) -> Result<(), StoreError> {
        self.write(
            "INSERT OR REPLACE INTO worker_admissions \
             (worker_id, capability_digest, credential_hash, expires_at) VALUES (?, ?, ?, ?)",
            Some(vec![
                admission.worker_id.as_str().into(),
                admission.capability_digest.as_str().into(),
                admission.credential_hash.to_hex().into(),
                admission.expires_at.into(),
            ]),
        )
    }

    fn delete_worker_admission(&mut self, worker_id: &WorkerId) -> Result<(), StoreError> {
        self.write(
            "DELETE FROM worker_admissions WHERE worker_id = ?",
            Some(vec![worker_id.as_str().into()]),
        )
    }

    fn prune_expired_worker_admissions(&mut self, now: i64) -> Result<(), StoreError> {
        self.write(
            "DELETE FROM worker_admissions WHERE expires_at <= ?",
            Some(vec![now.into()]),
        )
    }

    fn earliest_worker_admission_expiry(&self) -> Result<Option<i64>, StoreError> {
        Ok(self
            .query_one::<ExpiryDto>(
                "SELECT MIN(expires_at) AS expiry FROM worker_admissions",
                None,
            )?
            .and_then(|row| row.expiry))
    }

    fn managed_worker_admission(
        &self,
        worker_id: &WorkerId,
    ) -> Result<Option<ManagedWorkerAdmissionRow>, StoreError> {
        self.query_one::<ManagedWorkerAdmissionDto>(
            "SELECT worker_id, claims, credential_hash, consumed_at, claims_closed_at, \
                    claims_close_reason \
             FROM managed_workers \
             WHERE worker_id = ?",
            Some(vec![worker_id.as_str().into()]),
        )?
        .map(ManagedWorkerAdmissionDto::into_row)
        .transpose()
    }

    fn managed_worker_admissions(&self) -> Result<Vec<ManagedWorkerAdmissionRow>, StoreError> {
        self.query::<ManagedWorkerAdmissionDto>(
            "SELECT worker_id, claims, credential_hash, consumed_at, claims_closed_at,
                    claims_close_reason
             FROM managed_workers ORDER BY worker_id ASC",
            None,
        )?
        .into_iter()
        .map(ManagedWorkerAdmissionDto::into_row)
        .collect()
    }

    fn managed_worker_admission_by_credential(
        &self,
        credential_hash: WorkerCredentialHash,
    ) -> Result<Option<ManagedWorkerAdmissionRow>, StoreError> {
        self.query_one::<ManagedWorkerAdmissionDto>(
            "SELECT worker_id, claims, credential_hash, consumed_at, claims_closed_at, \
                    claims_close_reason \
             FROM managed_workers \
             WHERE credential_hash = ?",
            Some(vec![credential_hash.to_hex().into()]),
        )?
        .map(ManagedWorkerAdmissionDto::into_row)
        .transpose()
    }

    fn put_managed_worker_admission(
        &mut self,
        admission: &ManagedWorkerAdmissionRow,
    ) -> Result<(), StoreError> {
        let (credential_hash, consumed_at, claims_closed_at, claims_close_reason) =
            admission_state_columns(&admission.state);
        self.write(
            "INSERT OR REPLACE INTO managed_workers \
             (worker_id, claims, credential_hash, consumed_at, lease_finished_at,
              claims_closed_at, claims_close_reason) \
             VALUES (?, ?, ?, ?, NULL, ?, ?)",
            Some(vec![
                admission.claims.worker_id.as_str().into(),
                serde_json::to_string(&admission.claims)
                    .map_err(StoreError::backend)?
                    .into(),
                credential_hash.map_or(SqlStorageValue::Null, |hash| hash.to_hex().into()),
                consumed_at.map_or(SqlStorageValue::Null, Into::into),
                claims_closed_at.map_or(SqlStorageValue::Null, Into::into),
                claims_close_reason.map_or(SqlStorageValue::Null, Into::into),
            ]),
        )
    }

    fn managed_worker_lease_activity(
        &self,
        worker_id: &WorkerId,
    ) -> Result<ManagedWorkerLeaseActivity, StoreError> {
        let active = self
            .query_one::<CountDto>(
                "SELECT COUNT(*) AS count FROM leases
                 WHERE worker_id = ? AND status = 'active'",
                Some(vec![worker_id.as_str().into()]),
            )?
            .is_some_and(|row| row.count > 0);
        if active {
            return Ok(ManagedWorkerLeaseActivity::Leased);
        }
        let latest_finished_at = self
            .query_one::<ExpiryDto>(
                "SELECT MAX(finished_at) AS expiry FROM leases WHERE worker_id = ?",
                Some(vec![worker_id.as_str().into()]),
            )?
            .and_then(|row| row.expiry);
        Ok(ManagedWorkerLeaseActivity::Idle { latest_finished_at })
    }

    fn delete_managed_worker_admission(&mut self, worker_id: &WorkerId) -> Result<(), StoreError> {
        self.write(
            "DELETE FROM managed_workers WHERE worker_id = ?",
            Some(vec![worker_id.as_str().into()]),
        )
    }

    fn append_unit_event(&mut self, event: NewUnitEvent<'_>) -> Result<u64, StoreError> {
        // the sequence is assigned explicitly so that the queue-wide ordering
        // does not depend on rowid reuse rules
        let sequence = self
            .query_one::<SequenceDto>(
                "SELECT COALESCE(MAX(sequence), 0) + 1 AS next FROM unit_events",
                None,
            )?
            .map_or(1, |row| row.next);
        self.write(
            "INSERT INTO unit_events (sequence, unit_id, lease_id, kind, observed_at, detail) \
             VALUES (?, ?, ?, ?, ?, ?)",
            Some(vec![
                integer(sequence)?,
                event.unit_id.as_str().into(),
                text(event.lease_id.map(|id| id.to_string())),
                event.kind.as_str().into(),
                event.observed_at.into(),
                text(event.detail),
            ]),
        )?;
        Ok(sequence)
    }

    fn unit_events(
        &self,
        unit_id: &WorkUnitId,
        after_sequence: u64,
        limit: u16,
    ) -> Result<Vec<WorkUnitEvent>, StoreError> {
        self.query::<UnitEventDto>(
            "SELECT sequence, lease_id, kind, observed_at, detail FROM unit_events \
             WHERE unit_id = ? AND sequence > ? ORDER BY sequence ASC LIMIT ?",
            Some(vec![
                unit_id.as_str().into(),
                integer(after_sequence)?,
                i64::from(limit).into(),
            ]),
        )?
        .into_iter()
        .map(UnitEventDto::into_event)
        .collect()
    }
}

/// Durable schema statements applied only by [`SqliteQueueStore::create_schema`]
const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS queue (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 0),
        queue_id TEXT NOT NULL,
        request_digest TEXT NOT NULL,
        request TEXT NOT NULL,
        protocol TEXT,
        state TEXT NOT NULL,
        credential_hash TEXT NOT NULL,
        worker_source TEXT NOT NULL DEFAULT 'external',
        managed_pool_id TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS units (
        unit_id TEXT PRIMARY KEY,
        ordinal INTEGER NOT NULL UNIQUE,
        payload TEXT NOT NULL,
        payload_digest TEXT NOT NULL,
        artifact_access_specs TEXT,
        progress_total INTEGER,
        state TEXT NOT NULL,
        attempt_count INTEGER NOT NULL,
        active_lease_id TEXT,
        result_digest TEXT,
        result TEXT,
        failure_category TEXT,
        failure_reason TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS units_claim_order
        ON units (state, attempt_count DESC, ordinal ASC)",
    "CREATE TABLE IF NOT EXISTS leases (
        lease_id TEXT PRIMARY KEY,
        unit_id TEXT NOT NULL,
        worker_id TEXT NOT NULL,
        claim_mutation_id TEXT NOT NULL,
        issued_at INTEGER NOT NULL,
        last_observed_at INTEGER NOT NULL,
        expires_at INTEGER NOT NULL,
        attempt INTEGER NOT NULL,
        progress_completed INTEGER NOT NULL,
        rate_per_second REAL,
        last_mutation_id TEXT,
        status TEXT NOT NULL,
        result_digest TEXT,
        failure_category TEXT,
        failure_reason TEXT,
        finished_at INTEGER
    )",
    "CREATE UNIQUE INDEX IF NOT EXISTS leases_by_claim
        ON leases (worker_id, claim_mutation_id)",
    "CREATE INDEX IF NOT EXISTS leases_by_expiry ON leases (status, expires_at)",
    "CREATE TABLE IF NOT EXISTS mutations (
        mutation_id TEXT PRIMARY KEY,
        operation TEXT NOT NULL,
        request_digest TEXT NOT NULL,
        outcome TEXT NOT NULL,
        created_at INTEGER NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS mutations_by_age ON mutations (created_at)",
    "CREATE TABLE IF NOT EXISTS unit_events (
        sequence INTEGER PRIMARY KEY,
        unit_id TEXT NOT NULL,
        lease_id TEXT,
        kind TEXT NOT NULL,
        observed_at INTEGER NOT NULL,
        detail TEXT
    )",
    "CREATE INDEX IF NOT EXISTS unit_events_by_unit ON unit_events (unit_id, sequence)",
    "CREATE TABLE IF NOT EXISTS workers (
        worker_id TEXT PRIMARY KEY,
        registered_at INTEGER NOT NULL,
        last_seen_at INTEGER NOT NULL,
        last_mutation_id TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS worker_admissions (
        worker_id TEXT PRIMARY KEY,
        capability_digest TEXT NOT NULL,
        credential_hash TEXT NOT NULL,
        expires_at INTEGER NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS worker_admissions_by_expiry
        ON worker_admissions (expires_at)",
    MANAGED_WORKERS_V3_SCHEMA,
    MANAGED_WORKERS_V3_INDEX,
    WORKER_TELEMETRY_V5_SCHEMA,
    WORKER_LOGS_V5_SCHEMA,
];

const SCHEMA_MIGRATIONS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY
)";

const WORKER_TELEMETRY_V5_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS worker_telemetry (
    worker_id TEXT PRIMARY KEY,
    gpu_name TEXT,
    gpu_utilization_percent INTEGER,
    gpu_temperature_celsius INTEGER,
    gpu_memory_used_mib INTEGER,
    gpu_memory_total_mib INTEGER,
    provider_instance_id TEXT,
    observed_at INTEGER NOT NULL
)";

const WORKER_LOGS_V5_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS worker_logs (
    worker_id TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    stream TEXT NOT NULL,
    observed_at INTEGER NOT NULL,
    text TEXT NOT NULL,
    PRIMARY KEY (worker_id, sequence)
)";

const QUEUE_CONTROLS_V1_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS queue_controls (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 0),
    max_active_leases INTEGER NOT NULL
)";

const MANAGED_WORKERS_V3_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS managed_workers (
    worker_id TEXT PRIMARY KEY,
    claims TEXT NOT NULL,
    credential_hash TEXT,
    consumed_at INTEGER,
    lease_finished_at INTEGER,
    claims_closed_at INTEGER,
    claims_close_reason TEXT
)";

const MANAGED_WORKERS_V3_INDEX: &str = "CREATE UNIQUE INDEX IF NOT EXISTS \
    managed_workers_by_credential ON managed_workers (credential_hash) \
    WHERE credential_hash IS NOT NULL";

fn text(value: Option<String>) -> SqlStorageValue {
    value.map_or(SqlStorageValue::Null, SqlStorageValue::String)
}

fn optional_int(value: Option<i64>) -> SqlStorageValue {
    value.map_or(SqlStorageValue::Null, Into::into)
}

fn optional_count(value: Option<u64>) -> Result<SqlStorageValue, StoreError> {
    value.map_or(Ok(SqlStorageValue::Null), integer)
}

fn admission_state_columns(
    state: &ManagedWorkerAdmissionState,
) -> (
    Option<WorkerCredentialHash>,
    Option<i64>,
    Option<i64>,
    Option<&'static str>,
) {
    match state {
        ManagedWorkerAdmissionState::PendingBootstrap => (None, None, None, None),
        ManagedWorkerAdmissionState::ClaimsOpen {
            credential_hash,
            authenticated_at,
        } => (Some(*credential_hash), Some(*authenticated_at), None, None),
        ManagedWorkerAdmissionState::ClaimsClosed {
            credential_hash,
            authenticated_at,
            closed_at,
            reason,
        } => (
            Some(*credential_hash),
            Some(*authenticated_at),
            Some(*closed_at),
            Some(reason.as_str()),
        ),
    }
}

fn log_stream_label(stream: WorkerLogStream) -> &'static str {
    match stream {
        WorkerLogStream::Stdout => "stdout",
        WorkerLogStream::Stderr => "stderr",
        WorkerLogStream::System => "system",
    }
}

fn parse_log_stream(value: &str) -> Result<WorkerLogStream, StoreError> {
    match value {
        "stdout" => Ok(WorkerLogStream::Stdout),
        "stderr" => Ok(WorkerLogStream::Stderr),
        "system" => Ok(WorkerLogStream::System),
        _ => Err(StoreError::Corrupt("unknown worker log stream")),
    }
}

/// Binds a count that must survive the JavaScript number boundary intact
fn integer(value: u64) -> Result<SqlStorageValue, StoreError> {
    i64::try_from(value)
        .ok()
        .and_then(|value| SqlStorageValue::try_from_i64(value).ok())
        .ok_or(StoreError::Corrupt("count exceeds the safe integer range"))
}

#[derive(Deserialize)]
struct RequestDto {
    request: String,
}

#[derive(Deserialize)]
struct QueueDto {
    queue_id: String,
    request_digest: String,
    policy: Option<String>,
    protocol: Option<String>,
    state: String,
    credential_hash: String,
    worker_source: Option<String>,
    managed_pool_id: Option<String>,
    created_at: i64,
    updated_at: i64,
    max_active_leases: Option<u32>,
    claim_mode: Option<String>,
}

impl QueueDto {
    fn into_row(self) -> Result<QueueRow, StoreError> {
        let policy: QueuePolicy = serde_json::from_str(
            self.policy
                .as_deref()
                .ok_or(StoreError::Corrupt("missing queue policy"))?,
        )
        .map_err(|_| StoreError::Corrupt("stored queue policy is not valid"))?;
        let protocol = self
            .protocol
            .as_deref()
            .map(serde_json::from_str::<QueueProtocol>)
            .transpose()
            .map_err(|_| StoreError::Corrupt("stored queue protocol is not valid"))?
            .unwrap_or_else(QueueProtocol::legacy_v2);
        if protocol != policy.protocol {
            return Err(StoreError::Corrupt(
                "stored queue protocol does not match its request",
            ));
        }
        let max_active_leases =
            active_lease_limit(policy.max_active_leases, self.max_active_leases)?;

        Ok(QueueRow {
            queue_id: parse(&self.queue_id, "queue id")?,
            request_digest: parse(&self.request_digest, "queue request digest")?,
            policy,
            controls: QueueControlRow {
                max_active_leases,
                claim_mode: self
                    .claim_mode
                    .as_deref()
                    .map(parse_claim_mode)
                    .transpose()?
                    .unwrap_or(cloudlease_queue::QueueClaimMode::Open),
            },
            state: parse_queue_state(&self.state)?,
            worker_source: match self.worker_source.as_deref().unwrap_or("external") {
                "external" => QueueWorkerSource::External(
                    WorkerCredentialHash::from_hex(&self.credential_hash)
                        .map_err(|_| StoreError::Corrupt("stored credential hash is not hex"))?,
                ),
                "managed_single_lease" | "managed_queue_lifetime" => QueueWorkerSource::Managed {
                    pool_id: self
                        .managed_pool_id
                        .as_deref()
                        .ok_or(StoreError::Corrupt("managed queue has no pool id"))?
                        .parse::<ManagedPoolId>()
                        .map_err(|_| StoreError::Corrupt("managed pool id is not valid"))?,
                    reuse: if self.worker_source.as_deref() == Some("managed_single_lease") {
                        ManagedReusePolicy::SingleLease
                    } else {
                        ManagedReusePolicy::QueueLifetime
                    },
                },
                _ => return Err(StoreError::Corrupt("stored worker source is not valid")),
            },
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

#[derive(Deserialize)]
struct CompletedUnitResultHeaderDto {
    unit_id: String,
    ordinal: u64,
    result_digest: Option<String>,
    result_length: Option<u64>,
}

impl CompletedUnitResultHeaderDto {
    fn into_row(self) -> Result<CompletedUnitResultHeader, StoreError> {
        Ok(CompletedUnitResultHeader {
            unit_id: parse(&self.unit_id, "unit id")?,
            ordinal: self.ordinal,
            result_digest: parse(
                self.result_digest
                    .as_deref()
                    .ok_or(StoreError::Corrupt("completed unit has no result digest"))?,
                "result digest",
            )?,
            result_length: self.result_length,
        })
    }
}

#[derive(Deserialize)]
struct CompletedUnitResultDto {
    unit_id: String,
    ordinal: u64,
    result_digest: Option<String>,
    result: Option<String>,
}

impl CompletedUnitResultDto {
    fn into_row(self) -> Result<CompletedUnitResultRow, StoreError> {
        Ok(CompletedUnitResultRow {
            unit_id: parse(&self.unit_id, "unit id")?,
            ordinal: self.ordinal,
            result_digest: parse(
                self.result_digest
                    .as_deref()
                    .ok_or(StoreError::Corrupt("completed unit has no result digest"))?,
                "result digest",
            )?,
            result: self.result,
        })
    }
}

#[derive(Deserialize)]
struct SchemaMigrationDto {
    version: u32,
}

#[derive(Deserialize)]
struct SchemaColumnDto {
    name: String,
}

fn active_lease_limit(
    initial: MaximumActiveLeases,
    stored: Option<u32>,
) -> Result<MaximumActiveLeases, StoreError> {
    stored.map_or(Ok(initial), |value| {
        MaximumActiveLeases::new(value)
            .map_err(|_| StoreError::Corrupt("stored active lease limit is not valid"))
    })
}

#[derive(Deserialize)]
struct UnitDto {
    unit_id: String,
    ordinal: u64,
    payload: String,
    payload_digest: String,
    artifact_access_specs: Option<String>,
    progress_total: Option<u64>,
    state: String,
    attempt_count: u64,
    active_lease_id: Option<String>,
    result_digest: Option<String>,
    result: Option<String>,
    failure_category: Option<String>,
    failure_reason: Option<String>,
    created_at: i64,
    updated_at: i64,
}

impl UnitDto {
    fn into_row(self) -> Result<UnitRow, StoreError> {
        let artifact_access_specs = self
            .artifact_access_specs
            .as_deref()
            .map(serde_json::from_str::<Vec<ArtifactAccessSpec>>)
            .transpose()
            .map_err(|_| StoreError::Corrupt("stored artifact access specs are not valid"))?
            .unwrap_or_default();
        Ok(UnitRow {
            unit_id: parse(&self.unit_id, "unit id")?,
            ordinal: self.ordinal,
            payload: self.payload,
            payload_digest: parse(&self.payload_digest, "payload digest")?,
            artifact_access_specs,
            progress_total: self.progress_total.and_then(NonZeroU64::new),
            state: parse_unit_state(&self.state)?,
            attempt_count: self.attempt_count,
            active_lease_id: parse_optional(self.active_lease_id.as_deref(), "active lease id")?,
            result_digest: parse_optional(self.result_digest.as_deref(), "result digest")?,
            result: self.result,
            failure_category: self
                .failure_category
                .as_deref()
                .map(parse_failure_category)
                .transpose()?,
            failure_reason: self.failure_reason,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

#[derive(Deserialize)]
struct UnitStatsDto {
    state: String,
    count: u64,
    attempt_count: u64,
    reschedule_count: u64,
}

#[derive(Deserialize)]
struct RemainingDto {
    high: u64,
    low: u64,
}

#[derive(Deserialize)]
struct UnitLeaseDto {
    state: String,
    progress_total: Option<u64>,
    active_lease_id: Option<String>,
}

#[derive(Deserialize)]
struct UnitSummaryDto {
    unit_id: String,
    ordinal: u64,
    state: String,
    attempt_count: u64,
    progress_total: Option<u64>,
    result_digest: Option<String>,
    failure_category: Option<String>,
    failure_reason: Option<String>,
    updated_at: i64,
    lease_id: Option<String>,
    worker_id: Option<String>,
    progress_completed: Option<u64>,
    rate_per_second: Option<f64>,
}

impl UnitSummaryDto {
    fn into_row(self) -> Result<UnitSummaryRow, StoreError> {
        let active_lease = match (
            self.lease_id.as_deref(),
            self.worker_id.as_deref(),
            self.progress_completed,
        ) {
            (Some(lease_id), Some(worker_id), Some(progress_completed)) => {
                Some(UnitSummaryLeaseRow {
                    lease_id: parse(lease_id, "active lease id")?,
                    worker_id: parse(worker_id, "active worker id")?,
                    progress_completed,
                    rate_per_second: self.rate_per_second,
                })
            }
            (None, None, None) => None,
            _ => {
                return Err(StoreError::Corrupt(
                    "active unit summary lease is incomplete",
                ));
            }
        };

        Ok(UnitSummaryRow {
            unit_id: parse(&self.unit_id, "unit id")?,
            ordinal: self.ordinal,
            state: parse_unit_state(&self.state)?,
            attempt_count: self.attempt_count,
            progress_total: self.progress_total.and_then(NonZeroU64::new),
            result_digest: parse_optional(self.result_digest.as_deref(), "result digest")?,
            failure_category: self
                .failure_category
                .as_deref()
                .map(parse_failure_category)
                .transpose()?,
            failure_reason: self.failure_reason,
            updated_at: self.updated_at,
            active_lease,
        })
    }
}

impl UnitStatsDto {
    fn into_stats(self) -> Result<UnitStats, StoreError> {
        Ok(UnitStats {
            state: parse_unit_state(&self.state)?,
            count: self.count,
            attempt_count: self.attempt_count,
            reschedule_count: self.reschedule_count,
        })
    }
}

impl UnitLeaseDto {
    fn into_row(self) -> Result<UnitLease, StoreError> {
        Ok(UnitLease {
            state: parse_unit_state(&self.state)?,
            progress_total: self.progress_total.and_then(NonZeroU64::new),
            active_lease_id: parse_optional(self.active_lease_id.as_deref(), "active lease id")?,
        })
    }
}

#[derive(Deserialize)]
struct LeaseDto {
    lease_id: String,
    unit_id: String,
    worker_id: String,
    claim_mutation_id: String,
    issued_at: i64,
    last_observed_at: i64,
    expires_at: i64,
    attempt: u64,
    progress_completed: u64,
    rate_per_second: Option<f64>,
    last_mutation_id: Option<String>,
    status: String,
    result_digest: Option<String>,
    failure_category: Option<String>,
    failure_reason: Option<String>,
    finished_at: Option<i64>,
}

impl LeaseDto {
    fn into_row(self) -> Result<LeaseRow, StoreError> {
        Ok(LeaseRow {
            lease_id: parse(&self.lease_id, "lease id")?,
            unit_id: parse(&self.unit_id, "unit id")?,
            worker_id: parse(&self.worker_id, "worker id")?,
            claim_mutation_id: parse(&self.claim_mutation_id, "claim mutation id")?,
            issued_at: self.issued_at,
            last_observed_at: self.last_observed_at,
            expires_at: self.expires_at,
            attempt: self.attempt,
            progress_completed: self.progress_completed,
            rate_per_second: self.rate_per_second,
            last_mutation_id: parse_optional(self.last_mutation_id.as_deref(), "mutation id")?,
            status: LeaseStatus::parse(&self.status)?,
            result_digest: parse_optional(self.result_digest.as_deref(), "result digest")?,
            failure_category: self
                .failure_category
                .as_deref()
                .map(parse_failure_category)
                .transpose()?,
            failure_reason: self.failure_reason,
            finished_at: self.finished_at,
        })
    }
}

#[derive(Deserialize)]
struct MutationDto {
    mutation_id: String,
    operation: String,
    request_digest: String,
    outcome: String,
    created_at: i64,
}

impl MutationDto {
    fn into_row(self) -> Result<MutationRow, StoreError> {
        Ok(MutationRow {
            mutation_id: parse(&self.mutation_id, "mutation id")?,
            operation: MutationOperation::parse(&self.operation)?,
            request_digest: parse(&self.request_digest, "mutation request digest")?,
            outcome: self.outcome,
            created_at: self.created_at,
        })
    }
}

#[derive(Deserialize)]
struct WorkerDto {
    worker_id: String,
    registered_at: i64,
    last_seen_at: i64,
    last_mutation_id: String,
}

impl WorkerDto {
    fn into_row(self) -> Result<WorkerRow, StoreError> {
        Ok(WorkerRow {
            worker_id: parse(&self.worker_id, "worker id")?,
            registered_at: self.registered_at,
            last_seen_at: self.last_seen_at,
            last_mutation_id: parse(&self.last_mutation_id, "mutation id")?,
        })
    }
}

#[derive(Deserialize)]
struct WorkerTelemetryDto {
    worker_id: String,
    gpu_name: Option<String>,
    gpu_utilization_percent: Option<i64>,
    gpu_temperature_celsius: Option<i64>,
    gpu_memory_used_mib: Option<i64>,
    gpu_memory_total_mib: Option<i64>,
    provider_instance_id: Option<String>,
    observed_at: i64,
}

impl WorkerTelemetryDto {
    fn into_row(self) -> Result<WorkerTelemetryRow, StoreError> {
        let sample = WorkerTelemetrySample {
            gpu_name: self.gpu_name,
            gpu_utilization_percent: self
                .gpu_utilization_percent
                .map(u8::try_from)
                .transpose()
                .map_err(|_| StoreError::Corrupt("stored gpu utilization is out of range"))?,
            gpu_temperature_celsius: self
                .gpu_temperature_celsius
                .map(i16::try_from)
                .transpose()
                .map_err(|_| StoreError::Corrupt("stored gpu temperature is out of range"))?,
            gpu_memory_used_mib: self
                .gpu_memory_used_mib
                .map(u32::try_from)
                .transpose()
                .map_err(|_| StoreError::Corrupt("stored gpu memory is out of range"))?,
            gpu_memory_total_mib: self
                .gpu_memory_total_mib
                .map(u32::try_from)
                .transpose()
                .map_err(|_| StoreError::Corrupt("stored gpu memory is out of range"))?,
            provider_instance_id: self.provider_instance_id,
            observed_at_unix_seconds: self.observed_at,
        };
        Ok(WorkerTelemetryRow {
            worker_id: parse(&self.worker_id, "worker id")?,
            sample,
        })
    }
}

#[derive(Deserialize)]
struct WorkerLogDto {
    worker_id: String,
    sequence: u64,
    stream: String,
    observed_at: i64,
    text: String,
}

impl WorkerLogDto {
    fn into_row(self) -> Result<WorkerLogRow, StoreError> {
        Ok(WorkerLogRow {
            worker_id: parse(&self.worker_id, "worker id")?,
            sequence: self.sequence,
            stream: parse_log_stream(&self.stream)?,
            observed_at: self.observed_at,
            text: self.text,
        })
    }
}

#[derive(Deserialize)]
struct WorkerLeaseStatDto {
    worker_id: String,
    status: String,
    count: u64,
}

#[derive(Deserialize)]
struct WorkerAdmissionDto {
    worker_id: String,
    capability_digest: String,
    credential_hash: String,
    expires_at: i64,
}

impl WorkerAdmissionDto {
    fn into_row(self) -> Result<WorkerAdmissionRow, StoreError> {
        Ok(WorkerAdmissionRow {
            worker_id: parse(&self.worker_id, "worker id")?,
            capability_digest: self
                .capability_digest
                .parse::<CapabilityDigest>()
                .map_err(|_| StoreError::Corrupt("stored capability digest is not valid"))?,
            credential_hash: WorkerCredentialHash::from_hex(&self.credential_hash)
                .map_err(|_| StoreError::Corrupt("stored credential hash is not hex"))?,
            expires_at: self.expires_at,
        })
    }
}

#[derive(Deserialize)]
struct ManagedWorkerAdmissionDto {
    worker_id: String,
    claims: String,
    credential_hash: Option<String>,
    consumed_at: Option<i64>,
    claims_closed_at: Option<i64>,
    claims_close_reason: Option<String>,
}

impl ManagedWorkerAdmissionDto {
    fn into_row(self) -> Result<ManagedWorkerAdmissionRow, StoreError> {
        let claims = serde_json::from_str::<BootstrapClaims>(&self.claims)
            .map_err(|_| StoreError::Corrupt("stored bootstrap claims are not valid"))?;
        if claims.worker_id.as_str() != self.worker_id {
            return Err(StoreError::Corrupt(
                "stored bootstrap worker differs from its key",
            ));
        }
        let credential_hash = self
            .credential_hash
            .as_deref()
            .map(WorkerCredentialHash::from_hex)
            .transpose()
            .map_err(|_| StoreError::Corrupt("managed credential hash is not valid"))?;
        let state = match (
            credential_hash,
            self.consumed_at,
            self.claims_closed_at,
            self.claims_close_reason.as_deref(),
        ) {
            (None, None, None, None) => ManagedWorkerAdmissionState::PendingBootstrap,
            (Some(credential_hash), Some(authenticated_at), None, None) => {
                ManagedWorkerAdmissionState::ClaimsOpen {
                    credential_hash,
                    authenticated_at,
                }
            }
            (Some(credential_hash), Some(authenticated_at), Some(closed_at), Some(reason)) => {
                ManagedWorkerAdmissionState::ClaimsClosed {
                    credential_hash,
                    authenticated_at,
                    closed_at,
                    reason: ManagedClaimsCloseReason::parse(reason)?,
                }
            }
            _ => {
                return Err(StoreError::Corrupt(
                    "managed worker admission state is not valid",
                ));
            }
        };
        Ok(ManagedWorkerAdmissionRow { claims, state })
    }
}

#[derive(Deserialize)]
struct UnitEventDto {
    sequence: u64,
    lease_id: Option<String>,
    kind: String,
    observed_at: i64,
    detail: Option<String>,
}

impl UnitEventDto {
    fn into_event(self) -> Result<WorkUnitEvent, StoreError> {
        Ok(WorkUnitEvent {
            sequence: self.sequence,
            lease_id: parse_optional(self.lease_id.as_deref(), "lease id")?,
            kind: self.kind,
            observed_at_unix_seconds: self.observed_at,
            detail: self.detail,
        })
    }
}

#[derive(Deserialize)]
struct ExpiryDto {
    expiry: Option<i64>,
}

#[derive(Deserialize)]
struct SequenceDto {
    next: u64,
}

#[derive(Deserialize)]
struct CountDto {
    count: u64,
}

fn parse<T: std::str::FromStr>(value: &str, field: &'static str) -> Result<T, StoreError> {
    value.parse().map_err(|_| StoreError::Corrupt(field))
}

fn parse_optional<T: std::str::FromStr>(
    value: Option<&str>,
    field: &'static str,
) -> Result<Option<T>, StoreError> {
    value.map(|value| parse(value, field)).transpose()
}

#[cfg(test)]
mod tests {
    use cloudlease_queue::MaximumActiveLeases;

    use super::active_lease_limit;

    #[test]
    fn a_legacy_queue_without_controls_uses_its_creation_limit() {
        let initial = MaximumActiveLeases::new(4).unwrap();

        assert_eq!(active_lease_limit(initial, None).unwrap(), initial);
        assert_eq!(active_lease_limit(initial, Some(8)).unwrap().get(), 8);
        assert!(active_lease_limit(initial, Some(0)).is_err());
    }
}
