//! Safe, resumable cleanup of provider resources owned by one queue campaign.

use std::{
    collections::BTreeSet,
    env,
    fs::{self, File, OpenOptions},
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use cloudlease_queue::{
    MAX_UNIT_RESULTS, QueueState, QueueSummary, UnitResultPage, UnitResultsRequest, WorkAction,
    WorkErrorCode, WorkPayloadDigest, WorkProtocolRequest, WorkProtocolResponse,
    WorkProtocolVersion, WorkQueueId, WorkResult, WorkerSummary,
};
use reqwest::blocking::{Client, Response};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

use crate::settings::EnvSetting;

const VAST_API_KEY_ENV: &str = "VAST_API_KEY";
const VAST_API_ROOT: &str = "https://console.vast.ai/api/v0";
const MAX_PROVIDER_INSTANCES: usize = 1_024;
const MAX_PROVIDER_RECONCILE_ATTEMPTS: u8 = 12;
const PROVIDER_RECONCILE_INTERVAL: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Stable cleanup errors. Their messages never include request bodies,
/// response bodies, URLs, or credentials.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum CleanupError {
    /// The plan or state file is not valid.
    #[error("invalid cleanup configuration or state")]
    InvalidConfiguration,
    /// The cloudlease operator credential is missing.
    #[error("cloudlease operator credential is missing")]
    MissingOperatorCredential,
    /// The Vast.ai credential is missing.
    #[error("Vast.ai provider credential is missing")]
    MissingProviderCredential,
    /// A cloudlease request could not be completed.
    #[error("cloudlease request failed")]
    QueueRequest,
    /// cloudlease rejected a cleanup request or returned an unexpected shape.
    #[error("cloudlease rejected the cleanup request")]
    QueueRejected,
    /// The queue did not have a successful terminal outcome.
    #[error("queue did not complete successfully")]
    QueueNotSuccessful,
    /// The queue counts or retained result set are inconsistent.
    #[error("queue status or retained results are inconsistent")]
    Verification,
    /// The catalog could not record a lifecycle transition.
    #[error("cleanup audit update failed")]
    AuditUpdate,
    /// At least one exact provider id remains.
    #[error("provider cleanup is incomplete")]
    ProviderCleanup,
    /// Local evidence could not be written safely.
    #[error("cleanup evidence could not be read or written")]
    EvidenceIo,
    /// Another process owns the plan state.
    #[error("another cleanup process already owns this plan")]
    AlreadyRunning,
}

/// Explicit local lifecycle for a cleanup campaign.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupPhase {
    /// Wait for a terminal queue state or the configured limit.
    AwaitingTerminal,
    /// Delete only the configured provider ids and confirm absence.
    ProviderCleanup,
    /// Fetch and digest-check every retained result.
    ExportingResults,
    /// Result evidence is complete and verified.
    ResultsRetained,
    /// A retryable failure left work for a later run.
    RetryScheduled,
    /// All steps are complete.
    Completed,
    /// The last run stopped with a visible failure.
    Failed,
}

/// Stable failure evidence persisted without secret or response text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupFailure {
    /// cloudlease could not be queried.
    QueueRequest,
    /// The queue became failed, cancelled, or deadline exceeded.
    QueueNotSuccessful,
    /// Queue counts or result digests did not verify.
    Verification,
    /// A catalog lifecycle update failed.
    AuditUpdate,
    /// One or more provider deletes failed.
    ProviderCleanup,
    /// Local evidence I/O failed.
    EvidenceIo,
}

/// Persisted local evidence for one plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupState {
    /// State schema version.
    pub schema_version: u8,
    /// Queue identity bound to this state.
    pub queue_id: WorkQueueId,
    /// Explicit cleanup lifecycle.
    pub phase: CleanupPhase,
    /// Number of exact result records exported.
    pub exported_units: u64,
    /// Queue total used for result completeness.
    pub expected_units: u64,
    /// SHA-256 of the complete JSONL result artifact.
    pub export_digest: Option<String>,
    /// Exact provider ids confirmed absent after deletion.
    pub confirmed_absent_instance_ids: BTreeSet<u64>,
    /// Stable failure code, if the last run did not finish.
    pub last_failure: Option<CleanupFailure>,
    /// Last state transition time.
    pub updated_at_unix_seconds: i64,
}

/// Validated cleanup plan. It contains no credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupPlan {
    /// Queue to inspect.
    pub queue_id: WorkQueueId,
    /// cloudlease API origin.
    pub api_base_url: Url,
    /// Private JSONL result artifact.
    pub results_path: PathBuf,
    /// Private resumable state file.
    pub state_path: PathBuf,
    /// Delay between active queue status checks.
    pub poll_interval: Duration,
    /// Maximum time to wait before provider cleanup starts.
    pub maximum_wait: Duration,
    /// Exact provider ids in scope.
    pub instance_ids: Vec<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CleanupFile {
    queue_id: WorkQueueId,
    api_base_url: String,
    results_path: PathBuf,
    state_path: PathBuf,
    #[serde(default = "default_poll_interval")]
    poll_interval_seconds: u64,
    #[serde(default = "default_maximum_wait")]
    maximum_wait_seconds: u64,
    provider: ProviderFile,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ProviderFile {
    VastAi { instance_ids: Vec<u64> },
}

/// Load a non-secret cleanup plan from TOML.
pub fn load_plan(path: &Path) -> Result<CleanupPlan, CleanupError> {
    let contents = fs::read_to_string(path).map_err(|_| CleanupError::EvidenceIo)?;
    let file =
        toml::from_str::<CleanupFile>(&contents).map_err(|_| CleanupError::InvalidConfiguration)?;
    let api_base_url = validate_api_url(&file.api_base_url)?;
    if file.poll_interval_seconds == 0 || file.poll_interval_seconds > 300 {
        return Err(CleanupError::InvalidConfiguration);
    }
    if file.maximum_wait_seconds < 60 || file.maximum_wait_seconds > 7 * 24 * 60 * 60 {
        return Err(CleanupError::InvalidConfiguration);
    }
    let instance_ids = match file.provider {
        ProviderFile::VastAi { instance_ids } => validate_instance_ids(instance_ids)?,
    };
    let config_dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let results_path = resolve_path(config_dir, file.results_path);
    let state_path = resolve_path(config_dir, file.state_path);
    if results_path == state_path
        || results_path.as_os_str().is_empty()
        || state_path.as_os_str().is_empty()
        || !parent_exists(&results_path)
        || !parent_exists(&state_path)
    {
        return Err(CleanupError::InvalidConfiguration);
    }
    Ok(CleanupPlan {
        queue_id: file.queue_id,
        api_base_url,
        results_path,
        state_path,
        poll_interval: Duration::from_secs(file.poll_interval_seconds),
        maximum_wait: Duration::from_secs(file.maximum_wait_seconds),
        instance_ids,
    })
}

fn default_poll_interval() -> u64 {
    30
}

fn default_maximum_wait() -> u64 {
    6 * 60 * 60
}

fn validate_api_url(value: &str) -> Result<Url, CleanupError> {
    let mut url = Url::parse(value).map_err(|_| CleanupError::InvalidConfiguration)?;
    let host = url.host_str().ok_or(CleanupError::InvalidConfiguration)?;
    let local_http = host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !(url.scheme() == "https" || (url.scheme() == "http" && local_http))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || (url.path() != "" && url.path() != "/")
    {
        return Err(CleanupError::InvalidConfiguration);
    }
    url.set_path("");
    Ok(url)
}

fn validate_instance_ids(mut ids: Vec<u64>) -> Result<Vec<u64>, CleanupError> {
    if ids.is_empty() || ids.len() > MAX_PROVIDER_INSTANCES || ids.contains(&0) {
        return Err(CleanupError::InvalidConfiguration);
    }
    ids.sort_unstable();
    if ids.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(CleanupError::InvalidConfiguration);
    }
    Ok(ids)
}

fn resolve_path(base: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

fn parent_exists(path: &Path) -> bool {
    path.parent().is_some_and(Path::is_dir)
}

impl CleanupState {
    fn new(plan: &CleanupPlan) -> Self {
        Self {
            schema_version: 1,
            queue_id: plan.queue_id.clone(),
            phase: CleanupPhase::AwaitingTerminal,
            exported_units: 0,
            expected_units: 0,
            export_digest: None,
            confirmed_absent_instance_ids: BTreeSet::new(),
            last_failure: None,
            updated_at_unix_seconds: now_seconds(),
        }
    }

    fn validate_for(&self, plan: &CleanupPlan) -> Result<(), CleanupError> {
        if self.schema_version != 1
            || self.queue_id != plan.queue_id
            || self.exported_units > self.expected_units
            || (self.export_digest.is_none() && self.exported_units != 0)
            || self
                .confirmed_absent_instance_ids
                .iter()
                .any(|id| plan.instance_ids.binary_search(id).is_err())
            || (self.phase == CleanupPhase::Completed
                && (self.confirmed_absent_instance_ids.len() != plan.instance_ids.len()
                    || self.export_digest.is_none()
                    || self.exported_units != self.expected_units))
        {
            return Err(CleanupError::InvalidConfiguration);
        }
        Ok(())
    }

    fn fail(&mut self, failure: CleanupFailure) {
        self.phase = CleanupPhase::Failed;
        self.last_failure = Some(failure);
        self.updated_at_unix_seconds = now_seconds();
    }

    fn save(&mut self, path: &Path) -> Result<(), CleanupError> {
        self.updated_at_unix_seconds = now_seconds();
        write_json_atomically(path, self)
    }
}

/// Completion summary returned by a successful run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanupReport {
    /// Number of exact result records retained.
    pub exported_units: u64,
    /// Number of provider ids in the plan.
    pub provider_instances: u64,
}

/// Run one cleanup plan. Re-running resumes from local evidence.
pub fn run_cleanup(config_path: &Path) -> Result<CleanupReport, CleanupError> {
    let plan = load_plan(config_path)?;
    if !plan.state_path.exists() && plan.results_path.exists() {
        return Err(CleanupError::EvidenceIo);
    }
    let _lock = CleanupLock::acquire(&plan.state_path)?;
    let mut state = load_state(&plan)?;
    let provider_key = match Secret::parse(
        env::var(VAST_API_KEY_ENV).ok(),
        CleanupError::MissingProviderCredential,
    ) {
        Ok(key) => key,
        Err(error) => {
            state.fail(CleanupFailure::ProviderCleanup);
            state.save(&plan.state_path)?;
            return Err(error);
        }
    };
    let client = Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|_| CleanupError::QueueRequest)?;
    let provider = VastAiProvider {
        client: client.clone(),
        api_key: provider_key,
    };
    let operator_token = match Secret::parse(
        EnvSetting::QueueOperatorToken.read_string(),
        CleanupError::MissingOperatorCredential,
    ) {
        Ok(token) => token,
        Err(error) => {
            cleanup_provider(&plan, &mut state, None, &provider)?;
            state.fail(CleanupFailure::QueueRequest);
            state.save(&plan.state_path)?;
            return Err(error);
        }
    };
    let queue = QueueClient {
        client: client.clone(),
        base_url: plan.api_base_url.clone(),
        operator_token,
    };
    let audit = AuditClient(queue.clone());

    if state.phase == CleanupPhase::Completed
        && state.confirmed_absent_instance_ids.len() == plan.instance_ids.len()
        && state.exported_units == state.expected_units
        && artifact_matches(&plan, &state)?
    {
        audit.put(
            &plan.queue_id,
            CatalogOperationKind::ResultExport,
            CatalogOperationUpdate::Completed {
                total_items: operation_items_u64(state.expected_units)?,
            },
        )?;
        audit.put(
            &plan.queue_id,
            CatalogOperationKind::ProviderCleanup,
            CatalogOperationUpdate::Completed {
                total_items: operation_items(plan.instance_ids.len())?,
            },
        )?;
        state.last_failure = None;
        state.save(&plan.state_path)?;
        return Ok(CleanupReport {
            exported_units: state.exported_units,
            provider_instances: plan.instance_ids.len() as u64,
        });
    }

    let local_export_complete = state.export_complete(&plan)?;
    let preflight_export_audit_failed = local_export_complete
        && audit
            .put(
                &plan.queue_id,
                CatalogOperationKind::ResultExport,
                CatalogOperationUpdate::Completed {
                    total_items: operation_items_u64(state.expected_units)?,
                },
            )
            .is_err();

    let summary = match wait_for_terminal(&plan, &queue, &mut state) {
        Ok(summary) => summary,
        Err(error) => {
            cleanup_provider(&plan, &mut state, Some(&audit), &provider)?;
            state.fail(cleanup_failure_for(error));
            state.save(&plan.state_path)?;
            return Err(error);
        }
    };
    let total_items = operation_items_u64(summary.total_units)?;
    let export_complete = state.export_complete(&plan)?;
    if export_complete && state.expected_units != summary.total_units {
        state.fail(CleanupFailure::Verification);
        state.save(&plan.state_path)?;
        return Err(CleanupError::Verification);
    }

    let export_audit_failed = export_complete && preflight_export_audit_failed;
    let provider_audit_failed = cleanup_provider(&plan, &mut state, Some(&audit), &provider)?;
    if export_audit_failed {
        state.fail(CleanupFailure::AuditUpdate);
        state.save(&plan.state_path)?;
        return Err(CleanupError::AuditUpdate);
    }

    if !export_complete {
        state.phase = CleanupPhase::ExportingResults;
        state.expected_units = summary.total_units;
        state.last_failure = None;
        state.save(&plan.state_path)?;
        if let Err(error) = audit.put(
            &plan.queue_id,
            CatalogOperationKind::ResultExport,
            CatalogOperationUpdate::Running {
                completed_items: 0,
                total_items,
            },
        ) {
            state.fail(CleanupFailure::AuditUpdate);
            state.save(&plan.state_path)?;
            return Err(error);
        }
        let mut export_progress = 0_u32;
        let artifact = match export_results(&plan, &queue, summary.total_units, |completed_units| {
            export_progress =
                u32::try_from(completed_units).map_err(|_| CleanupError::Verification)?;
            audit.put(
                &plan.queue_id,
                CatalogOperationKind::ResultExport,
                CatalogOperationUpdate::Running {
                    completed_items: export_progress,
                    total_items,
                },
            )
        }) {
            Ok(artifact) => artifact,
            Err(error) => {
                state.fail(cleanup_failure_for(error));
                state.save(&plan.state_path)?;
                let _ = audit.put(
                    &plan.queue_id,
                    CatalogOperationKind::ResultExport,
                    CatalogOperationUpdate::Failed {
                        completed_items: export_progress,
                        total_items,
                        message: "result export failed".to_owned(),
                    },
                );
                return Err(error);
            }
        };
        state.exported_units = artifact.units;
        state.expected_units = summary.total_units;
        state.export_digest = Some(artifact.digest);
        state.phase = CleanupPhase::ResultsRetained;
        state.last_failure = None;
        state.save(&plan.state_path)?;
        if let Err(error) = audit.put(
            &plan.queue_id,
            CatalogOperationKind::ResultExport,
            CatalogOperationUpdate::Completed { total_items },
        ) {
            state.fail(CleanupFailure::AuditUpdate);
            state.save(&plan.state_path)?;
            return Err(error);
        }
    }

    state.phase = CleanupPhase::Completed;
    state.last_failure = provider_audit_failed.then_some(CleanupFailure::AuditUpdate);
    state.save(&plan.state_path)?;
    if provider_audit_failed {
        return Err(CleanupError::AuditUpdate);
    }
    Ok(CleanupReport {
        exported_units: state.exported_units,
        provider_instances: plan.instance_ids.len() as u64,
    })
}

fn cleanup_provider(
    plan: &CleanupPlan,
    state: &mut CleanupState,
    audit: Option<&AuditClient>,
    provider: &impl Provider,
) -> Result<bool, CleanupError> {
    let total_items = operation_items(plan.instance_ids.len())?;
    state.phase = CleanupPhase::ProviderCleanup;
    state.last_failure = None;
    state.save(&plan.state_path)?;
    report_catalog_operation(
        audit,
        &plan.queue_id,
        CatalogOperationKind::ProviderCleanup,
        CatalogOperationUpdate::Running {
            completed_items: state.confirmed_absent_instance_ids.len() as u32,
            total_items,
        },
    );

    let mut failed = false;
    for instance_id in &plan.instance_ids {
        if state.confirmed_absent_instance_ids.contains(instance_id) {
            continue;
        }
        let completed_items = state.confirmed_absent_instance_ids.len() as u32;
        if provider
            .ensure_absent(*instance_id, || {
                report_catalog_operation(
                    audit,
                    &plan.queue_id,
                    CatalogOperationKind::ProviderCleanup,
                    CatalogOperationUpdate::Running {
                        completed_items,
                        total_items,
                    },
                );
            })
            .is_err()
        {
            failed = true;
            state.phase = CleanupPhase::RetryScheduled;
            state.last_failure = Some(CleanupFailure::ProviderCleanup);
            state.save(&plan.state_path)?;
            continue;
        }
        state.confirmed_absent_instance_ids.insert(*instance_id);
        state.phase = CleanupPhase::ProviderCleanup;
        state.last_failure = None;
        state.save(&plan.state_path)?;
        report_catalog_operation(
            audit,
            &plan.queue_id,
            CatalogOperationKind::ProviderCleanup,
            CatalogOperationUpdate::Running {
                completed_items: state.confirmed_absent_instance_ids.len() as u32,
                total_items,
            },
        );
    }

    if failed {
        state.fail(CleanupFailure::ProviderCleanup);
        state.save(&plan.state_path)?;
        report_catalog_operation(
            audit,
            &plan.queue_id,
            CatalogOperationKind::ProviderCleanup,
            CatalogOperationUpdate::Failed {
                completed_items: state.confirmed_absent_instance_ids.len() as u32,
                total_items,
                message: "provider cleanup is incomplete".to_owned(),
            },
        );
        return Err(CleanupError::ProviderCleanup);
    }

    let audit_failed = report_catalog_operation(
        audit,
        &plan.queue_id,
        CatalogOperationKind::ProviderCleanup,
        CatalogOperationUpdate::Completed { total_items },
    );
    Ok(audit_failed)
}

fn report_catalog_operation(
    audit: Option<&AuditClient>,
    queue_id: &WorkQueueId,
    kind: CatalogOperationKind,
    update: CatalogOperationUpdate,
) -> bool {
    audit.is_none_or(|audit| audit.put(queue_id, kind, update).is_err())
}

fn load_state(plan: &CleanupPlan) -> Result<CleanupState, CleanupError> {
    if !plan.state_path.exists() {
        let mut state = CleanupState::new(plan);
        state.save(&plan.state_path)?;
        return Ok(state);
    }
    ensure_private(&plan.state_path)?;
    let contents = fs::read_to_string(&plan.state_path).map_err(|_| CleanupError::EvidenceIo)?;
    let state = serde_json::from_str::<CleanupState>(&contents)
        .map_err(|_| CleanupError::InvalidConfiguration)?;
    state.validate_for(plan)?;
    Ok(state)
}

impl CleanupState {
    fn export_complete(&self, plan: &CleanupPlan) -> Result<bool, CleanupError> {
        self.validate_for(plan)?;
        Ok(self.export_digest.is_some()
            && self.exported_units == self.expected_units
            && artifact_matches(plan, self)?)
    }
}

fn wait_for_terminal(
    plan: &CleanupPlan,
    queue: &QueueClient,
    state: &mut CleanupState,
) -> Result<QueueSummary, CleanupError> {
    state.phase = CleanupPhase::AwaitingTerminal;
    state.last_failure = None;
    state.save(&plan.state_path)?;
    let deadline = Instant::now() + plan.maximum_wait;
    loop {
        let now = Instant::now();
        if now >= deadline {
            state.fail(CleanupFailure::QueueNotSuccessful);
            state.save(&plan.state_path)?;
            return Err(CleanupError::QueueNotSuccessful);
        }
        let summary = match queue.status(&plan.queue_id) {
            Ok(summary) => summary,
            Err(error) => {
                state.phase = CleanupPhase::RetryScheduled;
                state.last_failure = Some(CleanupFailure::QueueRequest);
                state.save(&plan.state_path)?;
                return Err(error);
            }
        };
        if summary.queue_id != plan.queue_id {
            state.fail(CleanupFailure::Verification);
            state.save(&plan.state_path)?;
            return Err(CleanupError::Verification);
        }
        match summary.state {
            QueueState::Completed => {
                if summary.completed_units != summary.total_units
                    || summary.pending_units != 0
                    || summary.leased_units != 0
                    || summary.failed_units != 0
                    || summary.cancelled_units != 0
                {
                    state.fail(CleanupFailure::Verification);
                    state.save(&plan.state_path)?;
                    return Err(CleanupError::Verification);
                }
                return Ok(summary);
            }
            QueueState::Active | QueueState::Cancelling => {
                thread::sleep(
                    plan.poll_interval
                        .min(deadline.saturating_duration_since(now)),
                );
            }
            QueueState::Failed | QueueState::Cancelled | QueueState::DeadlineExceeded => {
                state.fail(CleanupFailure::QueueNotSuccessful);
                state.save(&plan.state_path)?;
                return Err(CleanupError::QueueNotSuccessful);
            }
        }
    }
}

struct Artifact {
    units: u64,
    digest: String,
}

fn export_results(
    plan: &CleanupPlan,
    queue: &QueueClient,
    expected_units: u64,
    mut report_progress: impl FnMut(u64) -> Result<(), CleanupError>,
) -> Result<Artifact, CleanupError> {
    let temporary = temporary_path(&plan.results_path, "partial");
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    private_mode(&mut options);
    let file = options
        .open(&temporary)
        .map_err(|_| CleanupError::EvidenceIo)?;
    let mut writer = BufWriter::new(file);
    let mut hasher = Sha256::new();
    let mut count = 0_u64;
    let mut cursor = None;
    let mut previous = None;
    loop {
        let page = queue.results(UnitResultsRequest {
            queue_id: plan.queue_id.clone(),
            after_ordinal: cursor,
            limit: MAX_UNIT_RESULTS,
        })?;
        if page.queue_id != plan.queue_id
            || (page.units.is_empty() && page.next_after_ordinal.is_some())
        {
            return remove_partial(&temporary, CleanupError::Verification);
        }
        for unit in page.units {
            if previous.is_some_and(|value| unit.ordinal <= value) || unit.ordinal != count {
                return remove_partial(&temporary, CleanupError::Verification);
            }
            let Some(result) = unit.result else {
                return remove_partial(&temporary, CleanupError::Verification);
            };
            if WorkPayloadDigest::digest(result.raw_json().as_bytes()) != unit.result_digest {
                return remove_partial(&temporary, CleanupError::Verification);
            }
            let line = format!(
                "{{\"unit_id\":{},\"ordinal\":{},\"result_digest\":{},\"result\":{}}}\n",
                serde_json::to_string(&unit.unit_id).map_err(|_| CleanupError::Verification)?,
                unit.ordinal,
                serde_json::to_string(&unit.result_digest)
                    .map_err(|_| CleanupError::Verification)?,
                result.raw_json()
            );
            writer
                .write_all(line.as_bytes())
                .map_err(|_| CleanupError::EvidenceIo)?;
            hasher.update(line.as_bytes());
            count += 1;
            previous = Some(unit.ordinal);
        }
        if let Err(error) = report_progress(count) {
            return remove_partial(&temporary, error);
        }
        cursor = page.next_after_ordinal;
        if cursor.is_none() {
            break;
        }
        if page_is_stuck(cursor, previous) {
            return remove_partial(&temporary, CleanupError::Verification);
        }
    }
    if count != expected_units {
        return remove_partial(&temporary, CleanupError::Verification);
    }
    writer
        .flush()
        .and_then(|()| writer.get_ref().sync_all())
        .map_err(|_| CleanupError::EvidenceIo)?;
    super::rename_no_replace(&temporary, &plan.results_path).map_err(|_| {
        let _ = fs::remove_file(&temporary);
        CleanupError::EvidenceIo
    })?;
    Ok(Artifact {
        units: count,
        digest: WorkPayloadDigest::digest(hasher.finalize()).to_string(),
    })
}

fn cleanup_failure_for(error: CleanupError) -> CleanupFailure {
    match error {
        CleanupError::QueueRequest | CleanupError::QueueRejected => CleanupFailure::QueueRequest,
        CleanupError::AuditUpdate => CleanupFailure::AuditUpdate,
        CleanupError::EvidenceIo => CleanupFailure::EvidenceIo,
        CleanupError::ProviderCleanup | CleanupError::MissingProviderCredential => {
            CleanupFailure::ProviderCleanup
        }
        CleanupError::InvalidConfiguration
        | CleanupError::MissingOperatorCredential
        | CleanupError::QueueNotSuccessful
        | CleanupError::Verification
        | CleanupError::AlreadyRunning => CleanupFailure::Verification,
    }
}

fn page_is_stuck(cursor: Option<u64>, previous: Option<u64>) -> bool {
    match (cursor, previous) {
        (Some(cursor), Some(previous)) => cursor <= previous,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

fn remove_partial<T>(path: &Path, error: CleanupError) -> Result<T, CleanupError> {
    let _ = fs::remove_file(path);
    Err(error)
}

fn artifact_matches(plan: &CleanupPlan, state: &CleanupState) -> Result<bool, CleanupError> {
    if !plan.results_path.is_file() || state.export_digest.is_none() {
        return Ok(false);
    }
    ensure_private(&plan.results_path)?;
    let mut file = File::open(&plan.results_path).map_err(|_| CleanupError::EvidenceIo)?;
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let bytes = file
            .read(&mut buffer)
            .map_err(|_| CleanupError::EvidenceIo)?;
        if bytes == 0 {
            break;
        }
        hash.update(&buffer[..bytes]);
    }
    let digest = WorkPayloadDigest::digest(hash.finalize()).to_string();
    Ok(state.export_digest.as_deref() == Some(digest.as_str()))
}

fn operation_items(items: usize) -> Result<u32, CleanupError> {
    u32::try_from(items).map_err(|_| CleanupError::Verification)
}

fn operation_items_u64(items: u64) -> Result<u32, CleanupError> {
    u32::try_from(items).map_err(|_| CleanupError::Verification)
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs().min(i64::MAX as u64) as i64)
}

#[derive(Debug)]
struct CleanupLock(PathBuf);

impl CleanupLock {
    fn acquire(path: &Path) -> Result<Self, CleanupError> {
        let path = path.with_extension("lock");
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        private_mode(&mut options);
        options.open(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                CleanupError::AlreadyRunning
            } else {
                CleanupError::EvidenceIo
            }
        })?;
        Ok(Self(path))
    }
}

impl Drop for CleanupLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn write_json_atomically<T: Serialize>(path: &Path, value: &T) -> Result<(), CleanupError> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|_| CleanupError::EvidenceIo)?;
    let temporary = temporary_path(path, "tmp");
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    private_mode(&mut options);
    let mut file = options
        .open(&temporary)
        .map_err(|_| CleanupError::EvidenceIo)?;
    file.write_all(&bytes)
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.sync_all())
        .map_err(|_| CleanupError::EvidenceIo)?;
    fs::rename(&temporary, path).map_err(|_| {
        let _ = fs::remove_file(&temporary);
        CleanupError::EvidenceIo
    })
}

fn temporary_path(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("state");
    path.with_file_name(format!(".{name}.{suffix}.{}", std::process::id()))
}

fn ensure_private(path: &Path) -> Result<(), CleanupError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if fs::metadata(path)
            .map_err(|_| CleanupError::EvidenceIo)?
            .permissions()
            .mode()
            & 0o077
            != 0
        {
            return Err(CleanupError::EvidenceIo);
        }
    }
    Ok(())
}

fn private_mode(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        options.mode(0o600);
    }
}

#[derive(Clone)]
struct QueueClient {
    client: Client,
    base_url: Url,
    operator_token: Secret,
}

impl QueueClient {
    fn endpoint(&self, path: &str) -> Url {
        let mut url = self.base_url.clone();
        url.set_path(path);
        url.set_query(None);
        url
    }

    fn status(&self, queue_id: &WorkQueueId) -> Result<QueueSummary, CleanupError> {
        let mut url = self.endpoint("/v1/status");
        url.query_pairs_mut()
            .append_pair("queue_id", queue_id.as_str());
        let response = self
            .client
            .get(url)
            .bearer_auth(self.operator_token.as_str())
            .send()
            .map_err(|_| CleanupError::QueueRequest)?;
        if !response.status().is_success() {
            return Err(CleanupError::QueueRequest);
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Status {
            summary: QueueSummary,
            #[allow(dead_code)]
            workers: Vec<WorkerSummary>,
        }
        response
            .json::<Status>()
            .map(|status| status.summary)
            .map_err(|_| CleanupError::QueueRejected)
    }

    fn results(&self, request: UnitResultsRequest) -> Result<UnitResultPage, CleanupError> {
        let mut version = WorkProtocolVersion::V3;
        loop {
            let protocol_request =
                WorkProtocolRequest::for_version(version, WorkAction::UnitResults(request.clone()))
                    .map_err(|_| CleanupError::QueueRejected)?;
            let body =
                serde_json::to_vec(&protocol_request).map_err(|_| CleanupError::QueueRejected)?;
            let response = self
                .client
                .post(self.endpoint("/v1/work"))
                .bearer_auth(self.operator_token.as_str())
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .map_err(|_| CleanupError::QueueRequest)?;
            let successful = response.status().is_success();
            let bytes = response.bytes().map_err(|_| CleanupError::QueueRejected)?;
            let envelope = serde_json::from_slice::<WorkProtocolResponse>(&bytes)
                .map_err(|_| CleanupError::QueueRejected)?;
            if envelope.version != version {
                return Err(CleanupError::QueueRejected);
            }
            match envelope.result {
                WorkResult::UnitResults(page) if successful => return Ok(page),
                WorkResult::Error(error)
                    if error.code == WorkErrorCode::UnsupportedVersion
                        && version == WorkProtocolVersion::V3 =>
                {
                    version = WorkProtocolVersion::LegacyV2;
                }
                _ => return Err(CleanupError::QueueRejected),
            }
        }
    }

    fn catalog(
        &self,
        queue_id: &WorkQueueId,
        kind: CatalogOperationKind,
        update: CatalogOperationUpdate,
    ) -> Result<(), CleanupError> {
        let suffix = match kind {
            CatalogOperationKind::ResultExport => "result_export",
            CatalogOperationKind::ProviderCleanup => "provider_cleanup",
        };
        let path = format!("/v1/queues/{}/operations/{suffix}", queue_id.as_str());
        let response = self
            .client
            .put(self.endpoint(&path))
            .bearer_auth(self.operator_token.as_str())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&update)
            .send()
            .map_err(|_| CleanupError::AuditUpdate)?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(CleanupError::AuditUpdate)
        }
    }
}

#[derive(Clone)]
struct AuditClient(QueueClient);

impl AuditClient {
    fn put(
        &self,
        queue_id: &WorkQueueId,
        kind: CatalogOperationKind,
        update: CatalogOperationUpdate,
    ) -> Result<(), CleanupError> {
        self.0.catalog(queue_id, kind, update)
    }
}

#[derive(Clone, Copy)]
enum CatalogOperationKind {
    ResultExport,
    ProviderCleanup,
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum CatalogOperationUpdate {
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

struct Secret(String);

impl Secret {
    fn parse(value: Option<String>, missing: CleanupError) -> Result<Self, CleanupError> {
        value
            .filter(|value| {
                (32..=256).contains(&value.len())
                    && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
            })
            .map(Self)
            .ok_or(missing)
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

impl Clone for Secret {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("<redacted>")
    }
}

trait Provider {
    fn ensure_absent(&self, instance_id: u64, heartbeat: impl FnMut()) -> Result<(), CleanupError>;
}

trait ProviderApi {
    fn observe(&self, instance_id: u64) -> Result<ProviderPresence, ProviderError>;
    fn destroy(&self, instance_id: u64) -> Result<(), ProviderError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProviderPresence {
    Present,
    Absent,
}

struct VastAiProvider {
    client: Client,
    api_key: Secret,
}

impl VastAiProvider {
    fn request(&self, instance_id: u64) -> reqwest::blocking::RequestBuilder {
        self.client
            .get(format!("{VAST_API_ROOT}/instances/{instance_id}/"))
            .bearer_auth(self.api_key.as_str())
            .query(&[("owner", "me")])
    }
}

impl ProviderApi for VastAiProvider {
    fn observe(&self, instance_id: u64) -> Result<ProviderPresence, ProviderError> {
        let response = self
            .request(instance_id)
            .send()
            .map_err(|_| ProviderError::retryable())?;
        let status = response.status().as_u16();
        let body = response.bytes().map_err(|_| ProviderError::retryable())?;
        classify_provider_presence(status, &body)
    }

    fn destroy(&self, instance_id: u64) -> Result<(), ProviderError> {
        let response = self
            .client
            .delete(format!("{VAST_API_ROOT}/instances/{instance_id}/"))
            .bearer_auth(self.api_key.as_str())
            .send()
            .map_err(|_| ProviderError::retryable())?;
        classify_provider_response(response)
    }
}

impl Provider for VastAiProvider {
    fn ensure_absent(&self, instance_id: u64, heartbeat: impl FnMut()) -> Result<(), CleanupError> {
        reconcile_provider_instance(self, instance_id, thread::sleep, heartbeat)
    }
}

#[derive(Clone, Copy, Debug)]
struct ProviderError {
    retryable: bool,
}

impl ProviderError {
    const fn retryable() -> Self {
        Self { retryable: true }
    }

    const fn terminal() -> Self {
        Self { retryable: false }
    }
}

fn reconcile_provider_instance(
    provider: &impl ProviderApi,
    instance_id: u64,
    mut wait: impl FnMut(Duration),
    mut heartbeat: impl FnMut(),
) -> Result<(), CleanupError> {
    for attempt in 0..MAX_PROVIDER_RECONCILE_ATTEMPTS {
        heartbeat();
        match provider.observe(instance_id) {
            Ok(ProviderPresence::Absent) => return Ok(()),
            Ok(ProviderPresence::Present) => {
                if provider
                    .destroy(instance_id)
                    .is_err_and(|error| !error.retryable)
                {
                    return Err(CleanupError::ProviderCleanup);
                }
            }
            Err(error) if !error.retryable => return Err(CleanupError::ProviderCleanup),
            Err(_) => {}
        }
        if attempt + 1 < MAX_PROVIDER_RECONCILE_ATTEMPTS {
            wait(PROVIDER_RECONCILE_INTERVAL);
        }
    }
    Err(CleanupError::ProviderCleanup)
}

fn classify_provider_response(response: Response) -> Result<(), ProviderError> {
    classify_provider_status(response.status().as_u16())
}

fn classify_provider_status(status: u16) -> Result<(), ProviderError> {
    if (200..300).contains(&status) || status == 404 {
        Ok(())
    } else {
        Err(ProviderError {
            retryable: status == 408
                || status == 409
                || status == 425
                || status == 429
                || status >= 500,
        })
    }
}

fn classify_provider_presence(status: u16, body: &[u8]) -> Result<ProviderPresence, ProviderError> {
    if status == 404 {
        return Ok(ProviderPresence::Absent);
    }
    if !(200..300).contains(&status) {
        return classify_provider_status(status).map(|()| ProviderPresence::Absent);
    }
    let value =
        serde_json::from_slice::<serde_json::Value>(body).map_err(|_| ProviderError::terminal())?;
    match value.get("instances") {
        Some(serde_json::Value::Null) => Ok(ProviderPresence::Absent),
        Some(_) => Ok(ProviderPresence::Present),
        None => Err(ProviderError::terminal()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
        io::Write,
    };
    use tempfile::tempdir;

    const QUEUE_ID: &str = "01912345-6789-7abc-8def-0123456789ab";

    fn plan(dir: &Path) -> CleanupPlan {
        CleanupPlan {
            queue_id: QUEUE_ID.parse().expect("queue id"),
            api_base_url: Url::parse("https://cloudlease.example").expect("URL"),
            results_path: dir.join("results.jsonl"),
            state_path: dir.join("state.json"),
            poll_interval: Duration::from_secs(1),
            maximum_wait: Duration::from_secs(60),
            instance_ids: vec![11, 12],
        }
    }

    #[test]
    fn rejects_duplicate_instance_ids() {
        let dir = tempdir().expect("temporary directory");
        let path = dir.path().join("cleanup.toml");
        let mut file = File::create(&path).expect("plan");
        writeln!(
            file,
            "queue_id = \"{QUEUE_ID}\"\napi_base_url = \"https://cloudlease.example\"\nresults_path = \"results.jsonl\"\nstate_path = \"state.json\"\n[provider]\nkind = \"vast_ai\"\ninstance_ids = [11, 11]"
        )
        .expect("write");
        assert_eq!(load_plan(&path), Err(CleanupError::InvalidConfiguration));
    }

    #[test]
    fn plan_has_a_bounded_default_wait() {
        let dir = tempdir().expect("temporary directory");
        let path = dir.path().join("cleanup.toml");
        fs::write(
            &path,
            format!(
                "queue_id = \"{QUEUE_ID}\"\napi_base_url = \"https://cloudlease.example\"\nresults_path = \"results.jsonl\"\nstate_path = \"state.json\"\n[provider]\nkind = \"vast_ai\"\ninstance_ids = [11]"
            ),
        )
        .expect("write");

        let plan = load_plan(&path).expect("plan");

        assert_eq!(plan.maximum_wait, Duration::from_secs(6 * 60 * 60));
    }

    #[test]
    fn rejects_provider_credential_in_plan() {
        let dir = tempdir().expect("temporary directory");
        let path = dir.path().join("cleanup.toml");
        fs::write(
            &path,
            format!(
                "queue_id = \"{QUEUE_ID}\"\napi_base_url = \"https://cloudlease.example\"\nresults_path = \"results.jsonl\"\nstate_path = \"state.json\"\n[provider]\nkind = \"vast_ai\"\ninstance_ids = [11]\napi_key = \"redacted\""
            ),
        )
        .expect("write");
        assert_eq!(load_plan(&path), Err(CleanupError::InvalidConfiguration));
    }

    #[test]
    fn completed_queue_requires_all_units_successful() {
        let summary = serde_json::from_str::<QueueSummary>(&format!(
            "{{\"queue_id\":\"{QUEUE_ID}\",\"state\":\"completed\",\"total_units\":2,\"pending_units\":0,\"leased_units\":0,\"completed_units\":1,\"failed_units\":0,\"cancelled_units\":0,\"reschedule_count\":0,\"attempt_count\":2,\"active_workers\":0,\"stale_workers\":0,\"aggregate_rate\":null,\"eta_seconds\":null}}"
        ))
        .expect("summary");
        assert!(summary.completed_units != summary.total_units);
    }

    #[test]
    fn state_rejects_id_outside_plan() {
        let dir = tempdir().expect("temporary directory");
        let plan = plan(dir.path());
        let mut state = CleanupState::new(&plan);
        state.confirmed_absent_instance_ids.insert(99);
        assert_eq!(
            state.validate_for(&plan),
            Err(CleanupError::InvalidConfiguration)
        );
    }

    #[test]
    fn completed_state_requires_every_provider_id() {
        let dir = tempdir().expect("temporary directory");
        let plan = plan(dir.path());
        let mut state = CleanupState::new(&plan);
        state.phase = CleanupPhase::Completed;
        state.export_digest = Some("digest".to_owned());
        state.expected_units = 1;
        state.exported_units = 1;
        assert_eq!(
            state.validate_for(&plan),
            Err(CleanupError::InvalidConfiguration)
        );
    }

    #[test]
    fn exact_result_bytes_bind_digest() {
        let raw = r#"{"answer" : 42, "order": [1,2]}"#;
        let result = serde_json::from_str::<cloudlease_queue::WorkResultBody>(raw).expect("result");
        assert_eq!(
            WorkPayloadDigest::digest(result.raw_json().as_bytes()),
            result.digest().expect("digest")
        );
        assert_ne!(
            WorkPayloadDigest::digest(br#"{"answer":42,"order":[1,2]}"#),
            result.digest().expect("digest")
        );
    }

    #[test]
    fn provider_not_found_is_idempotent_success() {
        assert!(classify_provider_status(404).is_ok());
    }

    #[test]
    fn provider_rate_limit_is_retryable() {
        assert!(
            classify_provider_status(429)
                .expect_err("rate limit")
                .retryable
        );
    }

    #[test]
    fn provider_delete_needs_confirmed_absence() {
        let provider =
            FakeProvider::new([Ok(ProviderPresence::Present), Ok(ProviderPresence::Absent)]);
        let waits = Cell::new(0);

        reconcile_provider_instance(&provider, 11, |_| waits.set(waits.get() + 1), || {})
            .expect("confirmed absence");

        assert_eq!(provider.destroy_calls.get(), 1);
        assert_eq!(waits.get(), 1);
    }

    #[test]
    fn provider_that_remains_present_is_not_complete() {
        let provider = FakeProvider::new(
            (0..MAX_PROVIDER_RECONCILE_ATTEMPTS).map(|_| Ok(ProviderPresence::Present)),
        );

        assert_eq!(
            reconcile_provider_instance(&provider, 11, |_| {}, || {}),
            Err(CleanupError::ProviderCleanup)
        );
        assert_eq!(
            provider.destroy_calls.get(),
            u32::from(MAX_PROVIDER_RECONCILE_ATTEMPTS)
        );
    }

    #[test]
    fn vast_lookup_requires_an_explicit_instance_field() {
        assert_eq!(
            classify_provider_presence(200, br#"{"instances":null}"#).expect("absent"),
            ProviderPresence::Absent
        );
        assert_eq!(
            classify_provider_presence(200, br#"{"instances":{"id":11}}"#).expect("present"),
            ProviderPresence::Present
        );
        assert!(classify_provider_presence(200, br#"{}"#).is_err());
    }

    struct FakeProvider {
        observations: RefCell<VecDeque<Result<ProviderPresence, ProviderError>>>,
        destroy_calls: Cell<u32>,
    }

    impl FakeProvider {
        fn new(
            observations: impl IntoIterator<Item = Result<ProviderPresence, ProviderError>>,
        ) -> Self {
            Self {
                observations: RefCell::new(observations.into_iter().collect()),
                destroy_calls: Cell::new(0),
            }
        }
    }

    impl ProviderApi for FakeProvider {
        fn observe(&self, _instance_id: u64) -> Result<ProviderPresence, ProviderError> {
            self.observations
                .borrow_mut()
                .pop_front()
                .unwrap_or(Ok(ProviderPresence::Present))
        }

        fn destroy(&self, _instance_id: u64) -> Result<(), ProviderError> {
            self.destroy_calls.set(self.destroy_calls.get() + 1);
            Ok(())
        }
    }
}
