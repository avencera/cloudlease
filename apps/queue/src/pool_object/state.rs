//! The pool object's durable rows: the pool, its worker slots and its Vast.ai generations

use cloudlease_core::{capacity::Permit, ids::Generation, time::UnixMillis};
use cloudlease_queue::{
    BootstrapClaims, ManagedPoolRequest, ManagedWorker, Sha256Digest, WorkerId, WorkerProfile,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use worker::{Result, SqlStorage, SqlStorageValue};

use crate::spend::BilledGeneration;

/// Exact immutable input for one managed pool
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedPoolInitializationRequest {
    /// Immutable pool request
    pub pool: ManagedPoolRequest,
    /// Exact immutable profile the request was validated against
    pub profile: WorkerProfile,
    /// Public bootstrap endpoint the workers spend their one-time token at
    pub bootstrap_url: String,
    /// The queue's absolute deadline, which no Vast.ai lease outlives
    pub queue_deadline_unix_seconds: i64,
}

/// Alerts a pool has already sent, so a condition that persists alerts once
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PoolAlerts {
    /// The pool reached its spend cap
    #[serde(default)]
    pub spend_cap: bool,
    /// A Vast.ai create failed for a reason other than an empty offer search
    #[serde(default)]
    pub create_failure: bool,
    /// When the hourly spend gate last refused a create of this pool
    #[serde(default)]
    pub hourly_cap_at_unix_seconds: Option<i64>,
}

/// The pool's own durable state
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PoolRow {
    /// Immutable input
    pub initialization: ManagedPoolInitializationRequest,
    /// Whether the pool has entered terminal drain
    pub draining: bool,
    /// Creation time
    pub created_at_unix_seconds: i64,
    /// Last change
    pub updated_at_unix_seconds: i64,
    /// Where the next reconciliation pass starts looking for a slot
    pub next_slot: u16,
    /// Earlier worker generations retired with exact absence evidence
    pub retired_worker_count: u64,
    /// Workers the provider interrupted
    #[serde(default)]
    pub interrupted_worker_count: u64,
    /// Ordered commitment to every retired worker and its absence proof
    pub retired_absence_digest: Option<Sha256Digest>,
    /// Alerts already sent
    #[serde(default)]
    pub alerts: PoolAlerts,
}

/// One worker slot
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PoolWorkerRow {
    /// The worker as the pool status reports it
    pub worker: ManagedWorker,
    /// The claims signed into this worker's bootstrap token, persisted before any remote call
    pub bootstrap_claims: Option<BootstrapClaims>,
    /// Idle replacements spent on this slot while work was waiting
    #[serde(default)]
    pub idle_replacement_attempts: u8,
    /// The claim fence this slot already acted on
    #[serde(default)]
    pub handled_claims_closed_at_unix_seconds: Option<i64>,
    /// The Vast.ai holding generation backing this worker, once one is allocated
    #[serde(default)]
    pub generation: Option<Generation>,
    /// The earliest time to try another Vast.ai create after one that could not rent
    #[serde(default)]
    pub launch_not_before_unix_seconds: Option<i64>,
    /// Whether a create whose instance this slot no longer tracks may have carried this
    /// worker's bootstrap token, so the next launch needs a new identity
    #[serde(default)]
    pub identity_exposed: bool,
}

impl PoolWorkerRow {
    /// Creates the row of a worker that has not launched yet
    #[must_use]
    pub const fn requested(worker: ManagedWorker, idle_replacement_attempts: u8) -> Self {
        Self {
            worker,
            bootstrap_claims: None,
            idle_replacement_attempts,
            handled_claims_closed_at_unix_seconds: None,
            generation: None,
            launch_not_before_unix_seconds: None,
            identity_exposed: false,
        }
    }
}

/// One Vast.ai generation's spend and gate permit
///
/// Spend counts from allocation, before the create request, until the holding is released,
/// and the permit stays until then too, so neither undercounts an instance that may exist.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct GenerationRow {
    /// The holding generation
    pub generation: Generation,
    /// The profile's highest hourly price in cents
    pub cents_per_hour: u32,
    /// When the generation was allocated
    pub started_at: UnixMillis,
    /// When its holding was released, every resource confirmed gone
    pub ended_at: Option<UnixMillis>,
    /// The hourly spend gate permit, until it is returned
    pub permit: Option<Permit>,
}

impl GenerationRow {
    /// Returns the generation's billed life
    #[must_use]
    pub const fn billed(&self) -> BilledGeneration {
        BilledGeneration {
            cents_per_hour: self.cents_per_hour,
            started_at: self.started_at,
            ended_at: self.ended_at,
        }
    }
}

/// Creates every table the pool object uses
pub fn create_schema(sql: &SqlStorage) -> Result<()> {
    sql.exec(
        "CREATE TABLE IF NOT EXISTS pool (singleton INTEGER PRIMARY KEY CHECK (singleton = 0), \
         value TEXT NOT NULL)",
        None,
    )?;
    sql.exec(
        "CREATE TABLE IF NOT EXISTS workers (slot INTEGER PRIMARY KEY, worker_id TEXT NOT NULL \
         UNIQUE, launch_id TEXT NOT NULL UNIQUE, value TEXT NOT NULL)",
        None,
    )?;
    sql.exec(
        "CREATE TABLE IF NOT EXISTS vast_generations (generation INTEGER PRIMARY KEY, \
         value TEXT NOT NULL)",
        None,
    )?;
    Ok(())
}

/// Reads the pool, or `None` before initialization
pub fn load_pool(sql: &SqlStorage) -> Result<Option<PoolRow>> {
    let value = sql
        .exec("SELECT value FROM pool WHERE singleton = 0", None)?
        .to_array::<ValueDto>()?
        .into_iter()
        .next();
    value
        .map(|value| decode(&value.value, "managed pool state"))
        .transpose()
}

/// Whether the stored pool is draining
///
/// A cancel can land while a reconcile pass awaits a remote call, so a pass re-reads this
/// before anything that would start a worker
pub fn stored_draining(sql: &SqlStorage) -> Result<bool> {
    Ok(load_pool(sql)?.is_some_and(|stored| stored.draining))
}

/// Writes the pool, keeping a drain that a request stored while this pass awaited
///
/// A cancel can land while a reconciliation pass waits on a provider; the pass's copy of the
/// pool is then stale, and saving it as it is would undo the drain.
pub fn save_pool(sql: &SqlStorage, pool: &mut PoolRow) -> Result<()> {
    if stored_draining(sql)? {
        pool.draining = true;
    }
    sql.exec(
        "INSERT OR REPLACE INTO pool (singleton, value) VALUES (0, ?)",
        Some(vec![encode(pool)?.into()]),
    )?;
    Ok(())
}

/// Reads every worker slot in slot order
pub fn load_workers(sql: &SqlStorage) -> Result<Vec<(u16, PoolWorkerRow)>> {
    sql.exec("SELECT slot, value FROM workers ORDER BY slot ASC", None)?
        .to_array::<WorkerValueDto>()?
        .into_iter()
        .map(|value| {
            let slot = u16::try_from(value.slot).map_err(|_| {
                worker::Error::RustError("managed worker slot is invalid".to_owned())
            })?;
            Ok((slot, decode(&value.value, "managed worker state")?))
        })
        .collect()
}

/// Writes one worker slot
pub fn save_worker(sql: &SqlStorage, slot: u16, row: &PoolWorkerRow) -> Result<()> {
    sql.exec(
        "INSERT OR REPLACE INTO workers (slot, worker_id, launch_id, value) VALUES (?, ?, ?, ?)",
        Some(vec![
            i64::from(slot).into(),
            row.worker.worker_id.as_str().into(),
            row.worker.launch_id.as_str().into(),
            encode(row)?.into(),
        ]),
    )?;
    Ok(())
}

/// Returns the slot a worker occupies
pub fn worker_slot(sql: &SqlStorage, worker_id: &WorkerId) -> Result<Option<u16>> {
    sql.exec(
        "SELECT slot FROM workers WHERE worker_id = ?",
        Some(vec![worker_id.as_str().into()]),
    )?
    .to_array::<SlotDto>()?
    .into_iter()
    .next()
    .map(|row| {
        u16::try_from(row.slot)
            .map_err(|_| worker::Error::RustError("managed worker slot is invalid".to_owned()))
    })
    .transpose()
}

/// Reads every Vast.ai generation, oldest first
pub fn load_generations(sql: &SqlStorage) -> Result<Vec<GenerationRow>> {
    sql.exec(
        "SELECT value FROM vast_generations ORDER BY generation ASC",
        None,
    )?
    .to_array::<ValueDto>()?
    .iter()
    .map(|value| decode(&value.value, "Vast.ai generation"))
    .collect()
}

/// Reads one Vast.ai generation
pub fn load_generation(sql: &SqlStorage, generation: Generation) -> Result<Option<GenerationRow>> {
    sql.exec(
        "SELECT value FROM vast_generations WHERE generation = ?",
        Some(vec![generation_value(generation)?]),
    )?
    .to_array::<ValueDto>()?
    .into_iter()
    .next()
    .map(|value| decode(&value.value, "Vast.ai generation"))
    .transpose()
}

/// Writes one Vast.ai generation
pub fn save_generation(sql: &SqlStorage, row: &GenerationRow) -> Result<()> {
    sql.exec(
        "INSERT OR REPLACE INTO vast_generations (generation, value) VALUES (?, ?)",
        Some(vec![generation_value(row.generation)?, encode(row)?.into()]),
    )?;
    Ok(())
}

fn generation_value(generation: Generation) -> Result<SqlStorageValue> {
    i64::try_from(generation.get())
        .map(SqlStorageValue::from)
        .map_err(|_| worker::Error::RustError("generation exceeds the SQLite range".to_owned()))
}

fn encode(value: &impl Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(|error| worker::Error::RustError(error.to_string()))
}

fn decode<T: DeserializeOwned>(value: &str, label: &str) -> Result<T> {
    serde_json::from_str(value)
        .map_err(|_| worker::Error::RustError(format!("stored {label} is invalid")))
}

#[derive(Deserialize)]
struct ValueDto {
    value: String,
}

#[derive(Deserialize)]
struct WorkerValueDto {
    slot: i64,
    value: String,
}

#[derive(Deserialize)]
struct SlotDto {
    slot: i64,
}
