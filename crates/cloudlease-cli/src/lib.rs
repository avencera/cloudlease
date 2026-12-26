//! The `cloudlease` command line as a library
//!
//! It has three families of subcommands behind one binary:
//!
//! - `report` measures and sizes the local Linux host, `status` diagnoses the CLI and both Workers, and
//!   `machines` reads the machines Worker's classes, runs and spend
//! - the queue operator commands (`cleanup`, `queue`, `worker` and `unit`), which talk to the
//!   queue Worker and exit with an [`ExitClass`]. The binary keeps transport and command policy
//!   in this crate. Requests use the typed core protocol. Result export also reads the raw
//!   response bytes so it can write each retained JSON value without changing its digest
//! - the operations commands (`stage`, `pull`, `scratch` and `deploy`) in [`ops`], which stage
//!   and pull runs, mount machine scratch and deploy the machines Worker, and exit 0 or 1 as
//!   the scripts they replaced did

#![forbid(unsafe_code)]

pub mod deploy;
pub mod env;
pub mod machines;
pub mod ops;
pub mod output;
pub mod pull;
pub mod runtime;
pub mod scratch;
pub mod stage;
pub mod types;

mod build_info;
mod config;
mod cpu;
mod github_metrics;
mod http;
mod provider_cleanup;
mod report;
mod settings;
mod status;
mod usage;

pub use build_info::VERSION;
use config::{
    Absent, ConfigRequest, Endpoint, Platform, QueueAccess, Token, WorkerConfig,
    ensure_owner_only_file, token_shape_error,
};
pub use github_metrics::GithubReportArgs;
use machines::{MachinesCommand, MachinesOutput};
use report::write_report;

use ops::OpsCommand;

use provider_cleanup::run_cleanup;
pub use provider_cleanup::{
    CleanupError, CleanupFailure, CleanupPhase, CleanupPlan, CleanupReport, CleanupState, load_plan,
};
use settings::EnvSetting;

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Write},
    num::NonZeroU16,
    path::{Path, PathBuf},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use clap::{Args as ClapArgs, CommandFactory as _, Parser, Subcommand, error::ErrorKind};
use cloudlease_queue::{
    CancelQueueRequest, MAX_WORKER_LOG_LINES, ManagedPoolId, ManagedProvider, MaximumActiveLeases,
    MutationId, QueueClaimControlRequest, QueueClaimMode, QueueControlsRequest, QueueDefinition,
    QueueRequest, SetMaxActiveLeasesRequest, SetQueueClaimModeRequest, UnitInspectionRequest,
    UnitResultsRequest, UnitSummariesRequest, WorkAction, WorkErrorCode, WorkPayloadDigest,
    WorkProtocolRequest, WorkProtocolResponse, WorkProtocolVersion, WorkQueueId, WorkResult,
    WorkUnitId, WorkUnitSpec, WorkUnitState, WorkerId, WorkerLogsRequest, WorkerProfileId,
    WorkerProfilePage, WorkerSummariesRequest,
};
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json, value::RawValue};
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use url::Url;
use uuid::Uuid;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

const DEFAULT_PAGE_LIMIT: u16 = 256;
const DEFAULT_EVENT_LIMIT: u16 = 256;
const DEFAULT_LOG_LIMIT: u16 = MAX_WORKER_LOG_LINES;
const FOLLOW_POLL_DELAY: Duration = Duration::from_secs(2);
const MAX_ATTEMPTS: usize = 3;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const RETRY_DELAY: Duration = Duration::from_millis(50);
const MAX_OPERATION_COUNT: u64 = u32::MAX as u64;
const MAX_QUEUE_CREATION_DOCUMENT_BYTES: u64 = 8 * 1024 * 1024;

/// Stable process exit classes used by the operator client.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ExitClass {
    /// The operation completed successfully
    Success = 0,
    /// An operations command (`stage`, `pull`, `scratch` or `deploy`) failed, a usage error
    /// included, or `stage has` found its name not staged in full
    Failure = 1,
    /// The command or local configuration is invalid
    Usage = 2,
    /// The server rejected the supplied operator credential
    Authentication = 3,
    /// The requested queue or unit does not exist
    NotFound = 4,
    /// The server rejected a state-changing request because of a conflict
    Conflict = 5,
    /// The server or local filesystem is temporarily unavailable
    Unavailable = 6,
    /// Export verification found a gap or digest mismatch
    Verification = 7,
    /// An unexpected local or protocol failure occurred
    Internal = 8,
}

impl ExitClass {
    /// Returns the process status value for this class
    #[must_use]
    pub const fn code(self) -> i32 {
        self as i32
    }
}

const AFTER_HELP: &str = "\
Start here:
  cloudlease status            diagnose this binary, its config and both Workers (exits 0)
  cloudlease report usage      sample CPU and RAM during a Linux job
  cloudlease report history    list saved checks from the last week
  cloudlease report sizing     review CPU and RAM trials by lease
  cloudlease report github     GitHub Actions Spot runner latency, cost, reliability and cache metrics (operator token)

Temporary cloud machines (the machines Worker, apps/machines):
  cloudlease machines classes  classes a token may rent, with prices, caps and specs
  cloudlease machines runs     active runs, or every run since a time with --all
  cloudlease machines spend    accrued spend per provider and run (operator token)
  Rent machines with `homebased pool`; cloudlease only shows what the Worker holds.

Leased-work queues (the queue Worker, apps/queue):
  cloudlease queue ...         queues, results, controls, and Vast.ai/Modal managed
                               pools (`queue pools`) and worker profiles (`queue profiles`)
  cloudlease worker ...        workers of a queue and their logs
  cloudlease unit inspect      one unit and its events
  cloudlease cleanup           finish a queue, stop its provider instances, keep results

Operations (exit 1 on any failure; refuse --config, --context and --json):
  cloudlease stage | pull | scratch | deploy

Config: --config, CLOUDLEASE_CONFIG, else the first existing of
~/.config/cloudlease/config.toml (on macOS, ~/Library/Application Support/cloudlease
first), with [queue], [machines] and [contexts.<name>.queue|machines] tables.
`cloudlease status` shows which file and context apply.";

/// Top-level cloudlease CLI options.
#[derive(Clone, Debug, Parser)]
#[command(
    name = "cloudlease",
    version = VERSION,
    about = "Inspect the cloudlease machines and queue Workers, operate queues, stage and pull \
             runs, and deploy the machines Worker",
    after_help = AFTER_HELP
)]
pub struct CliArgs {
    /// TOML configuration file [env: CLOUDLEASE_CONFIG, or CLOUDECK_CONFIG]
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Named configuration context, a [contexts.<NAME>] table [env: CLOUDLEASE_CONTEXT]
    #[arg(long, global = true, value_name = "NAME")]
    pub context: Option<String>,
    /// Emit machine-readable JSON
    #[arg(long, global = true)]
    pub json: bool,
    /// Operator command
    #[command(subcommand)]
    pub command: Command,
}

/// Host measurements and saved reports
#[derive(Clone, Debug, Subcommand)]
pub enum ReportCommand {
    /// Measure Linux host CPU use and save the summary automatically on Cloudlease
    Usage {
        /// Number of one-second samples
        #[arg(long, default_value = "10")]
        seconds: NonZeroU16,
        /// Require a confirmed save to the current run or exit with an error
        #[arg(long, conflicts_with = "no_save")]
        save: bool,
        /// Keep the measurement local and skip lease access
        #[arg(long)]
        no_save: bool,
    },
    /// List saved checks, including released runs
    History(ReportWindow),
    /// Suggest CPU and RAM trials for each lease
    Sizing(ReportWindow),
    /// Show GitHub Actions ephemeral runner latency, cost, Spot interruption and cache metrics; needs the machines operator token
    Github(github_metrics::GithubReportArgs),
}

/// Receipt time range for saved measurements
#[derive(Clone, Debug, clap::Args)]
pub struct ReportWindow {
    /// Start time as RFC 3339 or a duration ago such as 90m or 7d
    #[arg(long, default_value="7d", value_parser=machines::parse_since)]
    since: machines::Since,
}

/// Top-level command groups.
#[derive(Clone, Debug, Subcommand)]
pub enum Command {
    /// Diagnose this binary, its config and both Workers; exits 0 once diagnosed
    Status,
    /// Measure usage, list saved checks and size machines
    #[command(subcommand)]
    Report(ReportCommand),
    /// Inspect the machines Worker: machine classes, runs and spend (rent with `homebased
    /// pool`)
    Machines {
        /// The machines view
        #[command(subcommand)]
        command: MachinesCommand,
    },
    /// Wait for a queue, stop exact provider instances, and retain successful results
    Cleanup(CleanupArgs),
    /// Inspect and change queues, their managed pools and worker profiles
    Queue {
        /// The queue operation
        #[command(subcommand)]
        command: QueueCommand,
    },
    /// Inspect registered workers
    Worker {
        /// The worker operation
        #[command(subcommand)]
        command: WorkerCommand,
    },
    /// Inspect one unit and its event history
    Unit {
        /// The unit operation
        #[command(subcommand)]
        command: UnitCommand,
    },
    /// Stage, pull, mount scratch or deploy, with their own exit codes
    #[command(flatten)]
    Ops(OpsCommand),
}

/// Arguments for a resumable provider cleanup campaign.
#[derive(Clone, Debug, ClapArgs)]
pub struct CleanupArgs {
    /// TOML cleanup plan; operator and provider credentials come from the environment
    /// [env: CLOUDLEASE_CLEANUP_CONFIG, or CLOUDECK_CLEANUP_CONFIG]
    #[arg(long = "plan", value_name = "PATH")]
    pub plan: Option<PathBuf>,
}

/// Queue operations.
#[derive(Clone, Debug, Subcommand)]
pub enum QueueCommand {
    /// Create or confirm one immutable external-worker queue
    Create(CreateQueueArgs),
    /// Show queue progress and mutable controls
    Status(QueueSelector),
    /// Set the maximum number of active leases
    Scale(ScaleArgs),
    /// List completed retained results
    Findings(QueueSelector),
    /// Export every retained completed result
    Export(ExportArgs),
    /// Pause new claims while active leases continue
    Pause(MutationArgs),
    /// Resume new claims
    Resume(MutationArgs),
    /// Cancel pending work and drain active leases
    Cancel(CancelArgs),
    /// Inspect and drain Vast.ai and Modal managed worker pools of a queue
    Pools {
        /// The pool operation
        #[command(subcommand)]
        command: PoolCommand,
    },
    /// Inspect the immutable worker profiles managed pools launch (not machine classes)
    Profiles {
        /// The profile operation
        #[command(subcommand)]
        command: ProfileCommand,
    },
}

/// Arguments for one typed external-worker queue creation
#[derive(Clone, Debug, ClapArgs)]
pub struct CreateQueueArgs {
    /// JSON document containing `request` and `units`, but no credential
    #[arg(long, value_name = "PATH")]
    pub request: PathBuf,
    /// Owner-only file containing the queue worker token
    #[arg(long, value_name = "PATH")]
    pub worker_token_file: PathBuf,
    /// Optional dashboard label applied after queue creation
    #[arg(long)]
    pub label: Option<String>,
}

/// Worker operations.
#[derive(Clone, Debug, Subcommand)]
pub enum WorkerCommand {
    /// List worker observations for one queue
    List(QueueSelector),
    /// Read one worker's retained log tail
    Logs(WorkerLogsArgs),
}

/// Arguments for reading one worker's retained log tail.
#[derive(Clone, Debug, ClapArgs)]
pub struct WorkerLogsArgs {
    /// Worker identifier reported by `worker list`
    #[arg(value_name = "WORKER_ID")]
    pub worker_id: String,
    /// Canonical queue UUIDv7
    #[arg(long = "queue", alias = "queue-id", value_name = "QUEUE_ID")]
    pub queue: String,
    /// Return only lines after this sequence
    #[arg(long, default_value_t = 0, value_name = "SEQUENCE")]
    pub after: u64,
    /// Log lines per protocol request
    #[arg(long, default_value_t = DEFAULT_LOG_LIMIT, value_name = "COUNT")]
    pub limit: u16,
    /// Keep reading new lines until the process is interrupted
    #[arg(long)]
    pub follow: bool,
}

/// Unit operations.
#[derive(Clone, Debug, Subcommand)]
pub enum UnitCommand {
    /// Inspect a unit and all retained events
    Inspect(UnitInspectArgs),
}

/// Managed worker pool operations.
#[derive(Clone, Debug, Subcommand)]
pub enum PoolCommand {
    /// Show exact worker lifecycle and absence state
    Status(PoolSelector),
    /// Drain and terminate every worker in the pool
    Cancel(PoolCancelArgs),
}

/// Immutable worker profile operations.
#[derive(Clone, Debug, Subcommand)]
pub enum ProfileCommand {
    /// List immutable worker profiles
    List(ProfileListArgs),
    /// Show one exact worker profile
    Show(ProfileSelector),
}

/// A managed pool identity.
#[derive(Clone, Debug, ClapArgs)]
pub struct PoolSelector {
    /// Canonical managed pool UUIDv7
    #[arg(value_name = "POOL_ID")]
    pub pool_id: String,
}

/// Arguments for managed pool cancellation.
#[derive(Clone, Debug, ClapArgs)]
pub struct PoolCancelArgs {
    /// Canonical managed pool UUIDv7
    #[arg(value_name = "POOL_ID")]
    pub pool_id: String,
    /// Required confirmation for worker teardown
    #[arg(long)]
    pub yes: bool,
}

/// Arguments for listing worker profiles.
#[derive(Clone, Debug, ClapArgs)]
pub struct ProfileListArgs {
    /// Start after this profile id, the `next_after_profile_id` of the previous page
    #[arg(long, value_name = "PROFILE_ID")]
    pub after: Option<String>,
}

/// One immutable worker profile identity.
#[derive(Clone, Debug, ClapArgs)]
pub struct ProfileSelector {
    /// Worker profile name
    #[arg(value_name = "PROFILE_ID")]
    pub profile_id: String,
}

/// A queue id accepted as either a positional argument or `--queue`.
#[derive(Clone, Debug, ClapArgs)]
pub struct QueueSelector {
    /// Canonical queue UUIDv7
    #[arg(value_name = "QUEUE_ID")]
    pub queue_id: Option<String>,
    /// Canonical queue UUIDv7
    #[arg(long = "queue", alias = "queue-id", value_name = "QUEUE_ID")]
    pub queue: Option<String>,
}

impl QueueSelector {
    fn resolve(&self) -> Result<String, CliError> {
        resolve_queue(self.queue_id.as_deref(), self.queue.as_deref())
    }
}

/// Arguments shared by pause and resume.
#[derive(Clone, Debug, ClapArgs)]
pub struct MutationArgs {
    /// Canonical queue UUIDv7
    #[arg(value_name = "QUEUE_ID")]
    pub queue_id: Option<String>,
    /// Canonical queue UUIDv7
    #[arg(long = "queue", alias = "queue-id", value_name = "QUEUE_ID")]
    pub queue: Option<String>,
    /// Reuse this UUIDv7 for idempotent retries
    #[arg(long, value_name = "UUID")]
    pub mutation_id: Option<String>,
}

impl MutationArgs {
    fn queue(&self) -> Result<String, CliError> {
        resolve_queue(self.queue_id.as_deref(), self.queue.as_deref())
    }
}

/// Arguments for cancellation.
#[derive(Clone, Debug, ClapArgs)]
pub struct CancelArgs {
    /// Canonical queue UUIDv7
    #[arg(value_name = "QUEUE_ID")]
    pub queue_id: Option<String>,
    /// Canonical queue UUIDv7
    #[arg(long = "queue", alias = "queue-id", value_name = "QUEUE_ID")]
    pub queue: Option<String>,
    /// Required confirmation for this destructive operation
    #[arg(long)]
    pub yes: bool,
    /// Reuse this UUIDv7 for idempotent retries
    #[arg(long, value_name = "UUID")]
    pub mutation_id: Option<String>,
}

impl CancelArgs {
    fn queue(&self) -> Result<String, CliError> {
        resolve_queue(self.queue_id.as_deref(), self.queue.as_deref())
    }
}

/// Arguments for changing the active lease limit.
#[derive(Clone, Debug, ClapArgs)]
pub struct ScaleArgs {
    /// Canonical queue UUIDv7
    #[arg(value_name = "QUEUE_ID")]
    pub queue_id: Option<String>,
    /// Canonical queue UUIDv7
    #[arg(long = "queue", alias = "queue-id", value_name = "QUEUE_ID")]
    pub queue: Option<String>,
    /// New maximum number of active leases
    #[arg(
        long = "leases",
        aliases = ["max-active-leases", "limit"],
        value_name = "COUNT"
    )]
    pub max_active_leases: Option<u32>,
    /// Reuse this UUIDv7 for idempotent retries
    #[arg(long, value_name = "UUID")]
    pub mutation_id: Option<String>,
}

impl ScaleArgs {
    fn queue(&self) -> Result<String, CliError> {
        resolve_queue(self.queue_id.as_deref(), self.queue.as_deref())
    }

    fn limit(&self) -> Result<u32, CliError> {
        let value = self
            .max_active_leases
            .ok_or_else(|| CliError::usage("scale requires --leases COUNT"))?;
        if !(1..=100_000).contains(&value) {
            return Err(CliError::usage(
                "max active leases must be between 1 and 100000",
            ));
        }
        Ok(value)
    }
}

/// Arguments for result export.
#[derive(Clone, Debug, ClapArgs)]
pub struct ExportArgs {
    /// Canonical queue UUIDv7
    #[arg(value_name = "QUEUE_ID")]
    pub queue_id: Option<String>,
    /// Canonical queue UUIDv7
    #[arg(long = "queue", alias = "queue-id", value_name = "QUEUE_ID")]
    pub queue: Option<String>,
    /// Destination directory; publication replaces no existing directory
    #[arg(long, value_name = "DIR")]
    pub output: PathBuf,
    /// Verify every completed ordinal and exact result digest before reporting
    #[arg(long)]
    pub verify: bool,
}

/// Arguments for unit inspection.
#[derive(Clone, Debug, ClapArgs)]
pub struct UnitInspectArgs {
    /// Stable work-unit identifier
    #[arg(value_name = "UNIT_ID")]
    pub unit_id: String,
    /// Optional canonical queue UUIDv7; omit to search the catalog
    #[arg(long = "queue", alias = "queue-id", value_name = "QUEUE_ID")]
    pub queue: Option<String>,
    /// Events per protocol request
    #[arg(long, default_value_t = DEFAULT_EVENT_LIMIT, value_name = "COUNT")]
    pub event_limit: u16,
}

/// A local configuration error or a remote operation failure.
#[derive(Debug, Error)]
pub enum CliError {
    /// Local command or profile configuration is invalid
    #[error("{message}")]
    Usage {
        /// Reader-visible detail
        message: String,
    },
    /// Authentication was rejected
    #[error("authentication failed: {message}")]
    Authentication {
        /// Reader-visible detail
        message: String,
    },
    /// A queue or unit could not be found
    #[error("not found: {message}")]
    NotFound {
        /// Reader-visible detail
        message: String,
    },
    /// The service rejected an operation because state changed
    #[error("operation conflict: {message}")]
    Conflict {
        /// Reader-visible detail
        message: String,
    },
    /// A retryable service or filesystem dependency failed
    #[error("service unavailable: {message}")]
    Unavailable {
        /// Reader-visible detail
        message: String,
    },
    /// Export verification found gaps or mismatched bytes
    #[error("export verification failed: {message}")]
    Verification {
        /// Reader-visible detail
        message: String,
    },
    /// An unexpected local, wire, or filesystem failure
    #[error("internal error: {message}")]
    Internal {
        /// Reader-visible detail
        message: String,
    },
}

impl CliError {
    // rewrites the reader-visible detail, keeping the class
    fn map_message(self, map: impl FnOnce(&str) -> String) -> Self {
        match self {
            Self::Usage { message } => Self::Usage {
                message: map(&message),
            },
            Self::Authentication { message } => Self::Authentication {
                message: map(&message),
            },
            Self::NotFound { message } => Self::NotFound {
                message: map(&message),
            },
            Self::Conflict { message } => Self::Conflict {
                message: map(&message),
            },
            Self::Unavailable { message } => Self::Unavailable {
                message: map(&message),
            },
            Self::Verification { message } => Self::Verification {
                message: map(&message),
            },
            Self::Internal { message } => Self::Internal {
                message: map(&message),
            },
        }
    }

    fn usage(message: impl Into<String>) -> Self {
        Self::Usage {
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::Internal {
            message: message.into(),
        }
    }

    /// Returns the stable process exit class for this error
    #[must_use]
    pub const fn exit_class(&self) -> ExitClass {
        match self {
            Self::Usage { .. } => ExitClass::Usage,
            Self::Authentication { .. } => ExitClass::Authentication,
            Self::NotFound { .. } => ExitClass::NotFound,
            Self::Conflict { .. } => ExitClass::Conflict,
            Self::Unavailable { .. } => ExitClass::Unavailable,
            Self::Verification { .. } => ExitClass::Verification,
            Self::Internal { .. } => ExitClass::Internal,
        }
    }
}

/// Runs parsed CLI arguments and writes only sanitized output.
///
/// An operations command writes to the process's own stdout and stderr, as it may from several
/// threads, so `stdout` and `stderr` carry only the queue operator commands' output
pub fn run(args: CliArgs, stdout: &mut dyn Write, stderr: &mut dyn Write) -> ExitClass {
    let CliArgs {
        config,
        context,
        json: json_output,
        command,
    } = args;
    if let Command::Ops(command) = command {
        let operator_flag = [
            (config.is_some(), "--config"),
            (context.is_some(), "--context"),
            (json_output, "--json"),
        ]
        .into_iter()
        .find_map(|(given, flag)| given.then_some(flag));
        return ops::run(command, operator_flag, &env::Env::from_process());
    }
    if let Command::Cleanup(cleanup) = &command {
        return run_cleanup_command(cleanup, stdout, stderr, json_output);
    }
    if let Command::Report(ReportCommand::Usage {
        seconds,
        save,
        no_save,
    }) = command
    {
        if config.is_some() || context.is_some() {
            return fail(
                stderr,
                json_output,
                &CliError::usage(
                    "report usage measures this host and does not take --config or --context",
                ),
                None,
            );
        }
        let policy = if no_save {
            cpu::SavePolicy::Local
        } else if save {
            cpu::SavePolicy::Required
        } else {
            cpu::SavePolicy::Automatic
        };
        let result =
            cpu::measure(seconds).and_then(|report| report.publish(policy, stdout, json_output));
        return match result {
            Ok(()) => ExitClass::Success,
            Err(error) => fail(stderr, json_output, &error, None),
        };
    }
    let lookup = |name: &str| std::env::var_os(name);
    let request = ConfigRequest {
        flag_path: config.as_deref(),
        flag_context: context.as_deref(),
        lookup: &lookup,
        platform: Platform::CURRENT,
    };
    match command {
        Command::Status => run_status(request, stdout, stderr, json_output),
        Command::Report(ReportCommand::History(window)) => {
            run_machines(request, stdout, stderr, json_output, |access, now| {
                usage::read(access, window.since.resolve(now), usage::View::History)
            })
        }
        Command::Report(ReportCommand::Sizing(window)) => {
            run_machines(request, stdout, stderr, json_output, |access, now| {
                usage::read(access, window.since.resolve(now), usage::View::Sizing)
            })
        }
        Command::Report(ReportCommand::Github(args)) => {
            run_machines(request, stdout, stderr, json_output, |access, now| {
                github_metrics::read(&args, access, now)
            })
        }
        Command::Machines { command } => {
            run_machines(request, stdout, stderr, json_output, |access, now| {
                machines::run(&command, access, now)
            })
        }
        command => run_queue_family(&command, request, stdout, stderr, json_output),
    }
}

fn fail(
    stderr: &mut dyn Write,
    json_output: bool,
    error: &CliError,
    token: Option<&str>,
) -> ExitClass {
    write_error(stderr, json_output, error, token);
    error.exit_class()
}

fn run_status(
    request: ConfigRequest<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    json_output: bool,
) -> ExitClass {
    let cwd = std::env::current_dir().ok();
    let (report, secrets) = status::diagnose(config::load(request), request.lookup, cwd.as_deref());
    let secrets: Vec<&str> = secrets.iter().map(String::as_str).collect();
    match write_report(stdout, json_output, &report, &secrets) {
        Ok(()) => ExitClass::Success,
        Err(error) => fail(
            stderr,
            json_output,
            &CliError::internal(format!("cannot write status: {error}")),
            None,
        ),
    }
}

fn run_machines(
    request: ConfigRequest<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    json_output: bool,
    read: impl FnOnce(
        &config::MachinesAccess,
        cloudlease_core::time::UnixMillis,
    ) -> Result<MachinesOutput, CliError>,
) -> ExitClass {
    let access = match config::load(request)
        .map_err(|failure| CliError::usage(failure.error))
        .and_then(|config| machines::require(config.machines(request.lookup)))
    {
        Ok(access) => access,
        Err(error) => return fail(stderr, json_output, &error, None),
    };
    let secrets: Vec<&str> = access.tokens.all().into_iter().map(Token::expose).collect();
    let outcome = machines::now().and_then(|now| read(&access, now));
    let written = match outcome {
        Ok(MachinesOutput::Classes(output)) => write_report(stdout, json_output, &output, &secrets),
        Ok(MachinesOutput::Runs(output)) => write_report(stdout, json_output, &output, &secrets),
        Ok(MachinesOutput::Spend(output)) => write_report(stdout, json_output, &output, &secrets),
        Ok(MachinesOutput::Saved(output)) => write_report(stdout, json_output, &output, &secrets),
        Ok(MachinesOutput::GithubMetrics(output)) => {
            write_report(stdout, json_output, output.as_ref(), &secrets)
        }
        Err(error) => {
            let error = error.map_message(|message| sanitize_all(message, &secrets));
            return fail(stderr, json_output, &error, None);
        }
    };
    match written {
        Ok(()) => ExitClass::Success,
        Err(error) => fail(
            stderr,
            json_output,
            &CliError::internal(error.to_string()),
            None,
        ),
    }
}

fn sanitize_all(message: &str, secrets: &[&str]) -> String {
    secrets.iter().fold(message.to_owned(), |message, secret| {
        sanitize_text(&message, secret)
    })
}

/// The token a queue Worker command sends
fn queue_token<'a>(command: &Command, access: &'a QueueAccess) -> Result<&'a Token, CliError> {
    let missing = |role: &str, variable: &str, absent: &Absent| match absent {
        Absent::Unset => CliError::usage(format!(
            "this command needs the queue {role} token: set {variable} or {role}_token_file \
             under [queue] (`cloudlease status` shows the config file and context in use)"
        )),
        Absent::Broken(error) => CliError::usage(error.clone()),
    };
    match command {
        Command::Queue {
            command: QueueCommand::Create(_),
        } => access
            .tokens
            .admin()
            .map_err(|absent| missing("admin", EnvSetting::QueueAdminToken.name(), absent)),
        // the gateway lets either role read worker profiles and a pool's status
        Command::Queue {
            command:
                QueueCommand::Profiles { .. }
                | QueueCommand::Pools {
                    command: PoolCommand::Status(_),
                },
        } => Ok(access.tokens.reader()),
        _ => access
            .tokens
            .operator()
            .map_err(|absent| missing("operator", EnvSetting::QueueOperatorToken.name(), absent)),
    }
}

fn run_queue_family(
    command: &Command,
    request: ConfigRequest<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    json_output: bool,
) -> ExitClass {
    let access = match config::load(request)
        .map_err(|failure| CliError::usage(failure.error))
        .and_then(|config| match config.queue(request.lookup) {
            WorkerConfig::Ready(access) => Ok(access),
            WorkerConfig::Unconfigured { reason, .. } => Err(CliError::usage(reason)),
            WorkerConfig::Invalid { error, .. } => Err(CliError::usage(error)),
        }) {
        Ok(access) => access,
        Err(error) => return fail(stderr, json_output, &error, None),
    };
    let client = match queue_token(command, &access)
        .and_then(|token| ApiClient::new(access.endpoint.clone(), token))
    {
        Ok(client) => client,
        Err(error) => return fail(stderr, json_output, &error, None),
    };
    if let Command::Worker {
        command: WorkerCommand::Logs(logs),
    } = command
        && logs.follow
    {
        return follow_worker_logs(&client, logs, stdout, stderr, json_output);
    }
    match dispatch(&client, &access, command) {
        Ok(outcome) => {
            let verification_failed = outcome.verification_failed;
            let written = match (&outcome.text, json_output) {
                (Some(text), false) => {
                    stdout.write_all(sanitize_text(text, &client.token).as_bytes())
                }
                _ => write_output(stdout, json_output, &outcome.value, &client.token),
            };
            if let Err(error) = written {
                let error = CliError::internal(error.to_string());
                return fail(stderr, json_output, &error, Some(&client.token));
            }
            if verification_failed {
                ExitClass::Verification
            } else {
                ExitClass::Success
            }
        }
        Err(error) => fail(stderr, json_output, &error, Some(&client.token)),
    }
}

fn run_cleanup_command(
    args: &CleanupArgs,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    json_output: bool,
) -> ExitClass {
    let Some(plan) = args
        .plan
        .clone()
        .or_else(|| EnvSetting::CleanupConfig.read().map(PathBuf::from))
    else {
        let error = CliError::usage(format!(
            "pass --plan or set {}",
            EnvSetting::CleanupConfig.name()
        ));
        write_error(stderr, json_output, &error, None);
        return error.exit_class();
    };
    match run_cleanup(&plan) {
        Ok(report) => {
            let value = json!({
                "state": "completed",
                "exported_units": report.exported_units,
                "provider_instances": report.provider_instances,
            });
            if write_output(stdout, json_output, &value, "").is_err() {
                let error = CliError::internal("cannot write cleanup output");
                write_error(stderr, json_output, &error, None);
                error.exit_class()
            } else {
                ExitClass::Success
            }
        }
        Err(error) => {
            let error = match error {
                CleanupError::InvalidConfiguration => {
                    CliError::usage("cleanup plan or persisted state is invalid")
                }
                CleanupError::MissingOperatorCredential => CliError::usage(format!(
                    "set {} for cleanup",
                    EnvSetting::QueueOperatorToken.name()
                )),
                CleanupError::MissingProviderCredential => {
                    CliError::usage("set VAST_API_KEY for cleanup")
                }
                CleanupError::QueueNotSuccessful => CliError::Conflict {
                    message: "queue did not complete successfully".to_owned(),
                },
                CleanupError::Verification => CliError::Verification {
                    message: "queue status or retained results failed verification".to_owned(),
                },
                CleanupError::ProviderCleanup => CliError::Unavailable {
                    message: "one or more provider instances remain; rerun the cleanup plan"
                        .to_owned(),
                },
                CleanupError::AlreadyRunning => CliError::Conflict {
                    message: "another cleanup process already owns this plan".to_owned(),
                },
                CleanupError::QueueRequest
                | CleanupError::QueueRejected
                | CleanupError::AuditUpdate
                | CleanupError::EvidenceIo => CliError::Unavailable {
                    message: "cleanup dependency failed; rerun the cleanup plan".to_owned(),
                },
            };
            write_error(stderr, json_output, &error, None);
            error.exit_class()
        }
    }
}

/// Parses command-line arguments and runs the client.
///
/// A usage error exits [`ExitClass::Usage`], or [`ExitClass::Failure`] when it is in an
/// operations command, whose every failure exits 1
pub fn run_from<I, T>(arguments: I, stdout: &mut dyn Write, stderr: &mut dyn Write) -> ExitClass
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let arguments: Vec<OsString> = arguments.into_iter().map(Into::into).collect();
    let args = match CliArgs::try_parse_from(&arguments) {
        Ok(args) => args,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            let _ = write!(stdout, "{error}");
            return ExitClass::Success;
        }
        Err(error) => {
            let _ = write!(stderr, "{error}");
            return if names_ops_command(&arguments) {
                ExitClass::Failure
            } else {
                ExitClass::Usage
            };
        }
    };
    run(args, stdout, stderr)
}

// whether arguments that failed to parse still name an operations command, found by parsing
// again with errors ignored so a bad argument inside it does not hide which one it is
fn names_ops_command(arguments: &[OsString]) -> bool {
    CliArgs::command()
        .ignore_errors(true)
        .try_get_matches_from(arguments)
        .ok()
        .and_then(|matches| matches.subcommand_name().map(OpsCommand::has_subcommand))
        .unwrap_or(false)
}

struct Outcome {
    value: Value,
    verification_failed: bool,
    // replaces the generic text rendering when set
    text: Option<String>,
}

fn dispatch(
    client: &ApiClient,
    access: &QueueAccess,
    command: &Command,
) -> Result<Outcome, CliError> {
    match command {
        Command::Status
        | Command::Report(_)
        | Command::Machines { .. }
        | Command::Cleanup(_)
        | Command::Ops(_) => Err(CliError::internal("command is not a queue Worker command")),
        Command::Queue { command } => dispatch_queue(client, access, command),
        Command::Worker { command } => dispatch_worker(client, command),
        Command::Unit { command } => dispatch_unit(client, command),
    }
}

fn dispatch_queue(
    client: &ApiClient,
    access: &QueueAccess,
    command: &QueueCommand,
) -> Result<Outcome, CliError> {
    match command {
        QueueCommand::Create(args) => queue_create(client, access, args),
        QueueCommand::Pools { command } => dispatch_pool(client, command),
        QueueCommand::Profiles { command } => dispatch_profile(client, command),
        QueueCommand::Status(selector) => queue_status(client, &selector.resolve()?),
        QueueCommand::Scale(args) => {
            let queue = args.queue()?;
            let limit = args.limit()?;
            let request = SetMaxActiveLeasesRequest {
                queue_id: parse_queue_id(&queue)?,
                mutation_id: parse_mutation_id(&mutation_id(args.mutation_id.as_deref())?)?,
                max_active_leases: MaximumActiveLeases::new(limit).map_err(|_| {
                    CliError::usage("max active leases must be between 1 and 100000")
                })?,
            };
            let response = client.work_action(WorkAction::SetMaxActiveLeases(request))?;
            Ok(Outcome::success(normalize_work_output(response)))
        }
        QueueCommand::Findings(selector) => queue_findings(client, &selector.resolve()?),
        QueueCommand::Export(args) => queue_export(client, args),
        QueueCommand::Pause(args) => queue_claim_mode(client, args, "paused"),
        QueueCommand::Resume(args) => queue_claim_mode(client, args, "open"),
        QueueCommand::Cancel(args) => {
            let queue = args.queue()?;
            if !args.yes {
                return Err(CliError::usage(
                    "queue cancel changes durable state; pass --yes to confirm",
                ));
            }
            let request = CancelQueueRequest {
                queue_id: parse_queue_id(&queue)?,
                mutation_id: parse_mutation_id(&mutation_id(args.mutation_id.as_deref())?)?,
            };
            let response = client.work_action(WorkAction::Cancel(request))?;
            Ok(Outcome::success(normalize_work_output(response)))
        }
    }
}

fn dispatch_worker(client: &ApiClient, command: &WorkerCommand) -> Result<Outcome, CliError> {
    match command {
        WorkerCommand::List(selector) => {
            let queue = selector.resolve()?;
            let response =
                client.work_action(WorkAction::WorkerSummaries(WorkerSummariesRequest {
                    queue_id: parse_queue_id(&queue)?,
                }))?;
            let payload = protocol_payload(&response, "worker_summaries")?;
            let empty = payload.as_array().is_some_and(Vec::is_empty);
            let value = json!({
                "scope": "queue_workers",
                "scope_description": WORKERS_SCOPE,
                "endpoint": client.base_url,
                "queue_id": queue,
                "workers": payload,
            });
            Ok(if empty {
                Outcome::with_text(
                    value,
                    format!(
                        "No workers have registered for queue {queue} on queue Worker {} \
                         (external or Vast.ai/Modal pool workers of this queue; for cloud \
                         machines run `cloudlease machines runs`).\n",
                        client.base_url
                    ),
                )
            } else {
                Outcome::success(value)
            })
        }
        WorkerCommand::Logs(args) => {
            Ok(Outcome::success(worker_log_page(client, args, args.after)?))
        }
    }
}

fn worker_log_page(
    client: &ApiClient,
    args: &WorkerLogsArgs,
    after_sequence: u64,
) -> Result<Value, CliError> {
    let request = WorkerLogsRequest {
        queue_id: parse_queue_id(&args.queue)?,
        worker_id: parse_worker_id(&args.worker_id)?,
        after_sequence,
        limit: args.limit,
    };
    request.validate().map_err(|_| {
        CliError::usage(format!(
            "worker log limit must be between 1 and {MAX_WORKER_LOG_LINES}"
        ))
    })?;
    let response = client.work_action(WorkAction::WorkerLogs(request))?;
    protocol_payload(&response, "worker_logs")
}

/// Prints new log lines until the process is interrupted
///
/// The service returns a cursor only for a full page, so the follow loop tracks
/// the last returned sequence itself and polls again without waiting while a
/// backlog remains.
fn follow_worker_logs(
    client: &ApiClient,
    args: &WorkerLogsArgs,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    json_output: bool,
) -> ExitClass {
    let mut after_sequence = args.after;
    loop {
        let page = match worker_log_page(client, args, after_sequence) {
            Ok(page) => page,
            Err(error) => {
                write_error(stderr, json_output, &error, Some(&client.token));
                return error.exit_class();
            }
        };
        let lines: &[Value] = page
            .get("lines")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice);
        if let Some(sequence) = lines
            .last()
            .and_then(|line| line.get("sequence"))
            .and_then(Value::as_u64)
        {
            after_sequence = sequence;
        }
        if let Err(error) = write_followed_page(stdout, json_output, &page, lines, &client.token) {
            let error = CliError::internal(error.to_string());
            write_error(stderr, json_output, &error, Some(&client.token));
            return error.exit_class();
        }
        if page
            .get("next_after_sequence")
            .and_then(Value::as_u64)
            .is_none()
        {
            thread::sleep(FOLLOW_POLL_DELAY);
        }
    }
}

fn write_followed_page(
    stdout: &mut dyn Write,
    json_output: bool,
    page: &Value,
    lines: &[Value],
    token: &str,
) -> io::Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    if json_output {
        serde_json::to_writer(&mut *stdout, &redact_value(page, token))?;
        writeln!(stdout)?;
    } else {
        for line in lines {
            writeln!(stdout, "{}", human_log_line(&redact_value(line, token)))?;
        }
    }
    stdout.flush()
}

fn dispatch_unit(client: &ApiClient, command: &UnitCommand) -> Result<Outcome, CliError> {
    match command {
        UnitCommand::Inspect(args) => inspect_unit(client, args),
    }
}

fn dispatch_pool(client: &ApiClient, command: &PoolCommand) -> Result<Outcome, CliError> {
    match command {
        PoolCommand::Status(selector) => {
            let pool_id = selector
                .pool_id
                .parse::<ManagedPoolId>()
                .map_err(|_| CliError::usage("pool id must be a canonical UUIDv7"))?;
            Ok(Outcome::success(
                client.get(&format!("/v1/managed-pools/{pool_id}"))?,
            ))
        }
        PoolCommand::Cancel(args) => {
            if !args.yes {
                return Err(CliError::usage(
                    "pool cancel tears down provider workers; pass --yes to confirm",
                ));
            }
            let pool_id = args
                .pool_id
                .parse::<ManagedPoolId>()
                .map_err(|_| CliError::usage("pool id must be a canonical UUIDv7"))?;
            Ok(Outcome::success(
                client.post(&format!("/v1/managed-pools/{pool_id}/cancel"))?,
            ))
        }
    }
}

const PROFILES_SCOPE: &str = "immutable worker profiles that Vast.ai and Modal managed queue \
                              pools launch from; not machine classes";
const WORKERS_SCOPE: &str = "workers registered with one queue";
const FINDINGS_SCOPE: &str = "retained results of one queue's completed units";

fn profile_list(client: &ApiClient, args: &ProfileListArgs) -> Result<Outcome, CliError> {
    let path = match &args.after {
        Some(after) => {
            let after = after
                .parse::<WorkerProfileId>()
                .map_err(|_| CliError::usage("--after must be a worker profile id"))?;
            format!("/v1/worker-profiles?after_profile_id={after}")
        }
        None => "/v1/worker-profiles".to_owned(),
    };
    let page: WorkerProfilePage = serde_json::from_value(client.get(&path)?)
        .map_err(|error| CliError::internal(format!("worker profile page is invalid: {error}")))?;
    let mut text = String::new();
    if page.profiles.is_empty() {
        text.push_str(&format!(
            "No worker profiles on queue Worker {} (these describe Vast.ai/Modal managed queue \
             pools; for cloud machine classes run `cloudlease machines classes` or `homebased \
             pool`).\n",
            client.base_url
        ));
    } else {
        text.push_str(&format!(
            "Worker profiles on queue Worker {} (Vast.ai/Modal managed queue pools)\n",
            client.base_url
        ));
        for stored in &page.profiles {
            let profile = &stored.profile;
            let provider = match &profile.provider {
                ManagedProvider::Modal(_) => "modal",
                ManagedProvider::VastAi(_) => "vast_ai",
            };
            text.push_str(&format!(
                "profile {} provider={provider} image={}@sha256:{} cpu={}m memory={}MiB \
                 capacity={} timeout={}s\n",
                profile.profile_id.as_str(),
                profile.image.repository,
                profile.image.digest,
                profile.cpu_millis.get(),
                profile.memory_mib.get(),
                profile.capacity_limit.get(),
                profile.timeout_seconds.get(),
            ));
        }
    }
    if let Some(next) = &page.next_after_profile_id {
        text.push_str(&format!(
            "more profiles remain; continue with --after {}\n",
            next.as_str()
        ));
    }
    let value = json!({
        "scope": "queue_worker_profiles",
        "scope_description": PROFILES_SCOPE,
        "endpoint": client.base_url,
        "profiles": page.profiles,
        "next_after_profile_id": page.next_after_profile_id,
    });
    Ok(Outcome::with_text(value, text))
}

fn dispatch_profile(client: &ApiClient, command: &ProfileCommand) -> Result<Outcome, CliError> {
    match command {
        ProfileCommand::List(args) => profile_list(client, args),
        ProfileCommand::Show(selector) => {
            let profile_id = selector
                .profile_id
                .parse::<WorkerProfileId>()
                .map_err(|_| CliError::usage("worker profile id is not valid"))?;
            Ok(Outcome::success(
                client.get(&format!("/v1/worker-profiles/{profile_id}"))?,
            ))
        }
    }
}

fn queue_status(client: &ApiClient, queue: &str) -> Result<Outcome, CliError> {
    let status = client.status(queue)?;
    let queue_id = parse_queue_id(queue)?;
    let controls = protocol_payload(
        &client.work_action(WorkAction::QueueControls(QueueControlsRequest {
            queue_id: queue_id.clone(),
        }))?,
        "queue_controls",
    )?;
    let claim = protocol_payload(
        &client.work_action(WorkAction::QueueClaimControl(QueueClaimControlRequest {
            queue_id,
        }))?,
        "queue_claim_control",
    )?;
    let mut object = status
        .as_object()
        .cloned()
        .ok_or_else(|| CliError::internal("status response is not an object"))?;
    object.insert(
        "max_active_leases".to_owned(),
        controls
            .get("max_active_leases")
            .cloned()
            .ok_or_else(|| CliError::internal("queue controls response has no lease limit"))?,
    );
    object.insert(
        "claim_mode".to_owned(),
        claim
            .get("claim_mode")
            .cloned()
            .ok_or_else(|| CliError::internal("claim control response has no mode"))?,
    );
    Ok(Outcome::success(Value::Object(object)))
}

fn queue_claim_mode(
    client: &ApiClient,
    args: &MutationArgs,
    claim_mode: &str,
) -> Result<Outcome, CliError> {
    let queue = args.queue()?;
    let request = SetQueueClaimModeRequest {
        queue_id: parse_queue_id(&queue)?,
        mutation_id: parse_mutation_id(&mutation_id(args.mutation_id.as_deref())?)?,
        claim_mode: parse_claim_mode(claim_mode)?,
    };
    let response = client.work_action(WorkAction::SetQueueClaimMode(request))?;
    Ok(Outcome::success(normalize_work_output(response)))
}

fn queue_findings(client: &ApiClient, queue: &str) -> Result<Outcome, CliError> {
    let start_status = client.status(queue)?;
    let queue_id = parse_queue_id(queue)?;
    let mut after_ordinal = None;
    let mut units = Vec::new();
    loop {
        let response = client.work_action(WorkAction::UnitResults(UnitResultsRequest {
            queue_id: queue_id.clone(),
            after_ordinal,
            limit: DEFAULT_PAGE_LIMIT,
        }))?;
        let page = protocol_payload(&response, "unit_results")?;
        let page_units = page
            .get("units")
            .and_then(Value::as_array)
            .ok_or_else(|| CliError::internal("unit result response has no units"))?;
        units.extend(page_units.iter().cloned());
        let next = page.get("next_after_ordinal").and_then(Value::as_u64);
        if next.is_none() || next == after_ordinal {
            break;
        }
        after_ordinal = next;
    }
    let end_status = client.status(queue)?;
    let partial = capture_is_partial(&start_status, &end_status);
    let empty = units.is_empty();
    let value = json!({
        "scope": "queue_findings",
        "scope_description": FINDINGS_SCOPE,
        "endpoint": client.base_url,
        "queue_id": queue,
        "partial": partial,
        "findings": units,
    });
    Ok(if empty {
        Outcome::with_text(
            value,
            format!(
                "No completed findings in queue {queue} on queue Worker {} (retained results of \
                 completed units; partial={partial}).\n",
                client.base_url
            ),
        )
    } else {
        Outcome::success(value)
    })
}

fn inspect_unit(client: &ApiClient, args: &UnitInspectArgs) -> Result<Outcome, CliError> {
    if args.event_limit == 0 || args.event_limit > DEFAULT_EVENT_LIMIT {
        return Err(CliError::usage("event limit must be between 1 and 256"));
    }
    let _ = parse_unit_id(&args.unit_id)?;
    if let Some(queue) = &args.queue {
        validate_queue_id(queue)?;
        return inspect_in_queue(client, queue, &args.unit_id, args.event_limit);
    }

    let catalog = list_catalog(client)?;
    let mut matches = Vec::new();
    for queues in catalog.chunks(8) {
        let probes = thread::scope(|scope| {
            queues
                .iter()
                .map(|queue| {
                    let queue = queue.as_str();
                    let unit = args.unit_id.as_str();
                    scope.spawn(move || probe_unit_in_queue(client, queue, unit))
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|probe| {
                    probe
                        .join()
                        .map_err(|_| CliError::internal("unit catalog search worker panicked"))?
                })
                .collect::<Result<Vec<_>, CliError>>()
        })?;
        for (queue, present) in queues.iter().zip(probes) {
            if present {
                matches.push(queue.clone());
            }
        }
    }
    match matches.len() {
        0 => Err(CliError::NotFound {
            message: format!("unit {} is not present in the catalog", args.unit_id),
        }),
        1 => inspect_in_queue(client, &matches[0], &args.unit_id, args.event_limit),
        _ => Err(CliError::NotFound {
            message: format!(
                "unit {} is present in queues {}; pass --queue",
                args.unit_id,
                matches
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }),
    }
}

fn probe_unit_in_queue(client: &ApiClient, queue: &str, unit_id: &str) -> Result<bool, CliError> {
    let response = client.work_action(WorkAction::UnitInspection(UnitInspectionRequest {
        queue_id: parse_queue_id(queue)?,
        unit_id: parse_unit_id(unit_id)?,
        after_event_sequence: 0,
        event_limit: 1,
    }))?;
    match protocol_payload(&response, "unit_inspection") {
        Ok(_) => Ok(true),
        Err(CliError::NotFound { .. }) => Ok(false),
        Err(error) => Err(error),
    }
}

fn inspect_in_queue(
    client: &ApiClient,
    queue: &str,
    unit_id: &str,
    event_limit: u16,
) -> Result<Outcome, CliError> {
    validate_queue_id(queue)?;
    let queue_id = parse_queue_id(queue)?;
    let unit_id_value = parse_unit_id(unit_id)?;
    let mut cursor = 0_u64;
    let mut first = None;
    loop {
        let response = client.work_action(WorkAction::UnitInspection(UnitInspectionRequest {
            queue_id: queue_id.clone(),
            unit_id: unit_id_value.clone(),
            after_event_sequence: cursor,
            event_limit,
        }))?;
        let payload = match protocol_payload(&response, "unit_inspection") {
            Ok(payload) => payload,
            Err(CliError::NotFound { .. }) => {
                return Err(CliError::NotFound {
                    message: format!("unit {unit_id} was not found in queue {queue}"),
                });
            }
            Err(error) => return Err(error),
        };
        if first.is_none() {
            first = Some(payload.clone());
        }
        let next = payload
            .get("next_event_sequence")
            .and_then(Value::as_u64)
            .unwrap_or(cursor);
        if let Some(first_payload) = first.as_mut()
            && cursor != 0
            && let (Some(target), Some(page_events)) = (
                first_payload
                    .get_mut("events")
                    .and_then(Value::as_array_mut),
                payload.get("events").and_then(Value::as_array),
            )
        {
            target.extend(page_events.iter().cloned());
        }
        if let Some(object) = first.as_mut().and_then(Value::as_object_mut) {
            object.insert("next_event_sequence".to_owned(), json!(next));
        }
        if next <= cursor {
            break;
        }
        cursor = next;
    }
    first
        .map(Outcome::success)
        .ok_or_else(|| CliError::internal("unit inspection returned no payload"))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct QueueCreationDocument {
    request: QueueRequest,
    units: Vec<WorkUnitSpec>,
}

fn queue_create(
    admin: &ApiClient,
    access: &QueueAccess,
    args: &CreateQueueArgs,
) -> Result<Outcome, CliError> {
    let length = fs::metadata(&args.request)
        .map_err(|error| {
            CliError::usage(format!(
                "cannot inspect queue request {}: {error}",
                args.request.display()
            ))
        })?
        .len();
    if length > MAX_QUEUE_CREATION_DOCUMENT_BYTES {
        return Err(CliError::usage(
            "queue request exceeds the eight-mebibyte local limit",
        ));
    }
    let bytes = fs::read(&args.request).map_err(|error| {
        CliError::usage(format!(
            "cannot read queue request {}: {error}",
            args.request.display()
        ))
    })?;
    let document: QueueCreationDocument = serde_json::from_slice(&bytes)
        .map_err(|error| CliError::usage(format!("queue request is invalid JSON: {error}")))?;
    document
        .request
        .validate_units(&document.units)
        .map_err(|error| CliError::usage(format!("queue request is invalid: {error}")))?;
    // the label is set with the operator token, so check for it before creating anything
    let labeler = match args.label.as_deref() {
        Some(label) => {
            let operator = access.tokens.operator().map_err(|absent| match absent {
                Absent::Unset => CliError::usage(format!(
                    "queue create --label needs the queue operator token too: set {} or \
                     operator_token_file under [queue]",
                    EnvSetting::QueueOperatorToken.name()
                )),
                Absent::Broken(error) => CliError::usage(error.clone()),
            })?;
            Some((label, ApiClient::new(access.endpoint.clone(), operator)?))
        }
        None => None,
    };
    ensure_owner_only_file(&args.worker_token_file, "worker token").map_err(CliError::usage)?;
    let token_text = fs::read_to_string(&args.worker_token_file).map_err(|error| {
        CliError::usage(format!(
            "cannot read worker token {}: {error}",
            args.worker_token_file.display()
        ))
    })?;
    let worker_token = token_text
        .strip_suffix("\r\n")
        .or_else(|| token_text.strip_suffix('\n'))
        .unwrap_or(&token_text);
    if Token::parse(worker_token).is_none() {
        return Err(CliError::usage(token_shape_error("worker token")));
    }
    let body = json!({
        "request": document.request,
        "units": document.units,
        "worker_token": worker_token,
    });
    let response = admin.request(
        admin.client.post(admin.endpoint("/v1/queues")?).json(&body),
        true,
    )?;
    let mut value: Value = serde_json::from_slice(&response).map_err(|error| {
        CliError::internal(format!("queue creation response is invalid: {error}"))
    })?;

    if let Some((label, client)) = labeler {
        let queue_id = value
            .get("queue_id")
            .and_then(Value::as_str)
            .ok_or_else(|| CliError::internal("queue creation response has no queue id"))?;
        let path = format!("/v1/queues/{queue_id}");
        client.request(
            client
                .client
                .put(client.endpoint(&path)?)
                .json(&json!({"label": label})),
            true,
        )?;
        value["label"] = json!(label);
    }
    Ok(Outcome::success(value))
}

fn queue_export(client: &ApiClient, args: &ExportArgs) -> Result<Outcome, CliError> {
    let queue = resolve_queue(args.queue_id.as_deref(), args.queue.as_deref())?;
    if args.output.as_os_str().is_empty() {
        return Err(CliError::usage("export requires --output DIR"));
    }
    if args.output.exists() {
        return Err(CliError::conflict_path(&args.output));
    }

    let started_at = unix_seconds()?;
    let definition = queue_definition(client, &queue)?;
    let queue_request_canonical_json = serde_json::to_string(&definition.request)
        .map_err(|error| CliError::internal(format!("cannot encode queue definition: {error}")))?;
    let start_status = client.status(&queue)?;
    let completed_count = start_status
        .get("summary")
        .and_then(|summary| summary.get("completed_units"))
        .and_then(Value::as_u64)
        .ok_or_else(|| CliError::internal("status response has no completed unit count"))?;
    let expected = if args.verify {
        Some(completed_summary(client, &queue)?)
    } else {
        None
    };
    let stage = partial_path(&args.output)?;
    let stage_parent = stage
        .parent()
        .ok_or_else(|| CliError::usage("export output must have a parent directory"))?;
    fs::create_dir_all(stage_parent).map_err(|error| {
        CliError::unavailable(format!("cannot create export parent directory: {error}"))
    })?;
    create_private_directory(&stage).map_err(|error| {
        CliError::unavailable(format!("cannot create export staging directory: {error}"))
    })?;
    if let Err(error) = create_private_directory(&stage.join("results")) {
        remove_staging(&stage);
        return Err(CliError::unavailable(format!(
            "cannot create export result directory: {error}"
        )));
    }
    let mut entries = Vec::new();
    let total_for_operation = completed_count.clamp(1, MAX_OPERATION_COUNT);
    client.catalog_operation(
        &queue,
        json!({"state":"running", "completed_items":0, "total_items":total_for_operation}),
    )?;
    if let Err(error) = write_manifest(
        &stage,
        &json!({
            "version": 2,
            "state": "running",
            "queue_id": queue,
            "queue_definition": definition,
            "queue_request_canonical_json": queue_request_canonical_json,
            "total_items": completed_count,
            "items": [],
        }),
    ) {
        report_export_failure(client, &queue, 0, total_for_operation, &error);
        remove_staging(&stage);
        return Err(error);
    }

    if let Err(error) = collect_results(client, &queue, &stage, &mut entries, total_for_operation) {
        report_export_failure(
            client,
            &queue,
            entries.len() as u64,
            total_for_operation,
            &error,
        );
        remove_staging(&stage);
        return Err(error);
    }

    entries.sort_by_key(|entry: &ExportEntry| entry.ordinal);
    let end_status = match client.status(&queue) {
        Ok(status) => status,
        Err(error) => {
            report_export_failure(
                client,
                &queue,
                entries.len() as u64,
                total_for_operation,
                &error,
            );
            remove_staging(&stage);
            return Err(error);
        }
    };
    let finished_at = match unix_seconds() {
        Ok(value) => value,
        Err(error) => {
            report_export_failure(
                client,
                &queue,
                entries.len() as u64,
                total_for_operation,
                &error,
            );
            remove_staging(&stage);
            return Err(error);
        }
    };
    let (start_state, end_state) = match (status_state(&start_status), status_state(&end_status)) {
        (Ok(start_state), Ok(end_state)) => (start_state, end_state),
        (Err(error), _) | (_, Err(error)) => {
            report_export_failure(
                client,
                &queue,
                entries.len() as u64,
                total_for_operation,
                &error,
            );
            remove_staging(&stage);
            return Err(error);
        }
    };
    let verification_errors = if let Some(expected) = &expected {
        verify_entries(&stage, &entries, expected)
    } else {
        Vec::new()
    };
    let partial =
        capture_is_partial(&start_status, &end_status) || entries.len() as u64 != completed_count;
    let verification_status = if !args.verify {
        "not_requested"
    } else if verification_errors.is_empty() {
        "verified"
    } else {
        "failed"
    };
    let manifest = json!({
        "schema_version": 2,
        "queue_id": queue,
        "queue_definition": definition,
        "queue_request_canonical_json": queue_request_canonical_json,
        "capture": {
            "started_at_unix_seconds": started_at,
            "finished_at_unix_seconds": finished_at,
            "start_state": start_state,
            "end_state": end_state,
            "partial": partial,
        },
        "results": entries,
        "verification": {
            "requested": args.verify,
            "status": verification_status,
            "errors": verification_errors,
        },
    });
    if let Err(error) = write_manifest(&stage, &manifest) {
        report_export_failure(
            client,
            &queue,
            entries.len() as u64,
            total_for_operation,
            &error,
        );
        remove_staging(&stage);
        return Err(error);
    }
    if let Err(error) = publish_directory(&stage, &args.output) {
        report_export_failure(
            client,
            &queue,
            entries.len() as u64,
            total_for_operation,
            &error,
        );
        remove_staging(&stage);
        return Err(error);
    }
    let failed = !verification_errors.is_empty();
    let operation_state = if failed { "failed" } else { "completed" };
    let mut operation = json!({
        "state": operation_state,
        "total_items": entries.len().max(1).min(u32::MAX as usize),
    });
    if failed {
        operation["completed_items"] = json!(entries.len().min(u32::MAX as usize));
        operation["message"] = json!("result export verification failed");
    }
    let catalog_reported = client.catalog_operation(&queue, operation).is_ok();
    let warnings = if catalog_reported {
        Vec::new()
    } else {
        vec!["export is published, but catalog status was not updated"]
    };
    let value = json!({
        "queue_id": queue,
        "output": args.output,
        "manifest": args.output.join("manifest.json"),
        "items": entries.len(),
        "partial": partial,
        "verification": verification_status,
        "verification_errors": verification_errors,
        "catalog_reported": catalog_reported,
        "warnings": warnings,
    });
    Ok(Outcome {
        value,
        verification_failed: failed,
        text: None,
    })
}

fn queue_definition(client: &ApiClient, queue: &str) -> Result<QueueDefinition, CliError> {
    let value = client.get(&format!("/v1/queues/{queue}/definition"))?;
    let definition: QueueDefinition = serde_json::from_value(value).map_err(|error| {
        CliError::internal(format!("queue definition response is invalid: {error}"))
    })?;
    definition
        .request
        .validate()
        .map_err(|error| CliError::internal(format!("queue definition is invalid: {error}")))?;
    if definition.request.queue_id.as_str() != queue {
        return Err(CliError::internal(
            "queue definition belongs to another queue",
        ));
    }
    let digest = definition
        .request
        .request_digest()
        .map_err(|error| CliError::internal(format!("cannot digest queue definition: {error}")))?;
    if digest != definition.request_digest {
        return Err(CliError::internal("queue definition digest does not match"));
    }
    Ok(definition)
}

fn report_export_failure(
    client: &ApiClient,
    queue: &str,
    completed_items: u64,
    total_items: u64,
    error: &CliError,
) {
    let _ = client.catalog_operation(
        queue,
        json!({
            "state":"failed",
            "completed_items":completed_items.min(total_items),
            "total_items":total_items,
            "message":sanitize_text(&error.to_string(), &client.token),
        }),
    );
}

fn remove_staging(stage: &Path) {
    let _ = fs::remove_dir_all(stage);
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)
}

fn publish_directory(stage: &Path, output: &Path) -> Result<(), CliError> {
    match rename_no_replace(stage, output) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Err(CliError::conflict_path(output))
        }
        Err(error) => Err(CliError::unavailable(format!(
            "cannot publish export directory: {error}"
        ))),
    }
}

fn rename_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "redox"))]
    return rustix::fs::renameat_with(
        rustix::fs::CWD,
        source,
        rustix::fs::CWD,
        destination,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(io::Error::from);

    #[cfg(windows)]
    return fs::rename(source, destination);

    #[cfg(not(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "redox",
        windows
    )))]
    {
        let _ = (source, destination);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic no-replace publication is not supported on this platform",
        ))
    }
}

#[derive(Clone, Debug, Serialize)]
struct ExportEntry {
    unit_id: String,
    ordinal: u64,
    result_digest: String,
    path: Option<String>,
}

#[derive(Clone, Debug)]
struct RawResult {
    unit_id: String,
    ordinal: u64,
    result_digest: String,
    bytes: Option<Vec<u8>>,
}

fn collect_results(
    client: &ApiClient,
    queue: &str,
    stage: &Path,
    entries: &mut Vec<ExportEntry>,
    total_for_operation: u64,
) -> Result<(), CliError> {
    let queue_id = parse_queue_id(queue)?;
    let mut cursor = None;
    let mut seen = BTreeSet::new();
    loop {
        let (response, version) =
            client.work_raw_action(WorkAction::UnitResults(UnitResultsRequest {
                queue_id: queue_id.clone(),
                after_ordinal: cursor,
                limit: 32,
            }))?;
        let page = raw_unit_result_page(&response, version)?;
        let page_queue = page.queue_id.parse::<WorkQueueId>().map_err(|_| {
            CliError::internal("unit result response has an invalid queue identity")
        })?;
        if page_queue != queue_id {
            return Err(CliError::internal(
                "unit result response belongs to another queue",
            ));
        }
        let result_count = page.results.len();
        let mut previous_ordinal = cursor;
        for result in page.results {
            let _ = result.unit_id.parse::<WorkUnitId>().map_err(|_| {
                CliError::internal("unit result response has an invalid unit identity")
            })?;
            let _ = result
                .result_digest
                .parse::<WorkPayloadDigest>()
                .map_err(|_| {
                    CliError::internal("unit result response has an invalid result digest")
                })?;
            if previous_ordinal.is_some_and(|previous| result.ordinal <= previous) {
                return Err(CliError::internal(
                    "unit result response is not in increasing ordinal order",
                ));
            }
            if !seen.insert(result.ordinal) {
                return Err(CliError::internal(format!(
                    "unit results repeated ordinal {}",
                    result.ordinal
                )));
            }
            previous_ordinal = Some(result.ordinal);
            let path = result
                .bytes
                .map(|bytes| {
                    let path = format!("results/{}.json", result.ordinal);
                    write_atomic(&stage.join(&path), &bytes).map_err(|error| {
                        CliError::unavailable(format!("cannot write {path}: {error}"))
                    })?;
                    Ok::<_, CliError>(path)
                })
                .transpose()?;
            entries.push(ExportEntry {
                unit_id: result.unit_id,
                ordinal: result.ordinal,
                result_digest: result.result_digest,
                path,
            });
        }
        client.catalog_operation(
            queue,
            json!({
                "state":"running",
                "completed_items":(entries.len() as u64).min(total_for_operation),
                "total_items":total_for_operation,
            }),
        )?;
        if page.next_after_ordinal.is_some()
            && (result_count == 0 || page.next_after_ordinal != previous_ordinal)
        {
            return Err(CliError::internal(
                "unit result response has an invalid next-page cursor",
            ));
        }
        if page.next_after_ordinal.is_none() || page.next_after_ordinal == cursor {
            break;
        }
        cursor = page.next_after_ordinal;
    }
    Ok(())
}

struct RawResultPage {
    queue_id: String,
    results: Vec<RawResult>,
    next_after_ordinal: Option<u64>,
}

fn raw_unit_result_page(
    body: &[u8],
    expected_version: WorkProtocolVersion,
) -> Result<RawResultPage, CliError> {
    let envelope: RawEnvelope = serde_json::from_slice(body).map_err(|error| {
        CliError::internal(format!("unit result response is invalid JSON: {error}"))
    })?;
    check_work_response_version(envelope.version, expected_version)?;
    if envelope.result != "unit_results" {
        return Err(CliError::internal(
            "unit result response has an unexpected result type",
        ));
    }
    let payload: RawUnitResultPayload = serde_json::from_str(envelope.payload.get())
        .map_err(|error| CliError::internal(format!("unit result payload is invalid: {error}")))?;
    Ok(RawResultPage {
        queue_id: payload.queue_id,
        results: payload
            .units
            .into_iter()
            .map(|unit| RawResult {
                unit_id: unit.unit_id,
                ordinal: unit.ordinal,
                result_digest: unit.result_digest,
                bytes: unit.result.map(|value| value.get().as_bytes().to_vec()),
            })
            .collect(),
        next_after_ordinal: payload.next_after_ordinal,
    })
}

#[derive(Debug, Deserialize)]
struct RawEnvelope {
    version: u16,
    result: String,
    payload: Box<RawValue>,
}

enum WorkResponseInspection {
    Other,
    UnsupportedVersion,
}

fn inspect_work_response(
    body: &[u8],
    expected_version: WorkProtocolVersion,
    successful: bool,
) -> Result<WorkResponseInspection, CliError> {
    let envelope = match serde_json::from_slice::<RawEnvelope>(body) {
        Ok(envelope) => envelope,
        Err(error) if successful => {
            return Err(CliError::internal(format!(
                "work response is not valid protocol JSON: {error}"
            )));
        }
        Err(_) => return Ok(WorkResponseInspection::Other),
    };
    check_work_response_version(envelope.version, expected_version)?;
    let typed = match serde_json::from_slice::<WorkProtocolResponse>(body) {
        Ok(response) => response,
        Err(error) if successful => {
            return Err(CliError::internal(format!(
                "work response does not match protocol version {expected_version}: {error}"
            )));
        }
        Err(_) => return Ok(WorkResponseInspection::Other),
    };
    if matches!(
        typed.result,
        WorkResult::Error(error) if error.code == WorkErrorCode::UnsupportedVersion
    ) {
        Ok(WorkResponseInspection::UnsupportedVersion)
    } else {
        Ok(WorkResponseInspection::Other)
    }
}

fn decode_work_response(
    body: &[u8],
    expected_version: WorkProtocolVersion,
) -> Result<WorkProtocolResponse, CliError> {
    let envelope: RawEnvelope = serde_json::from_slice(body).map_err(|error| {
        CliError::internal(format!(
            "work response does not match protocol version {expected_version}: {error}"
        ))
    })?;
    check_work_response_version(envelope.version, expected_version)?;
    serde_json::from_slice(body).map_err(|error| {
        CliError::internal(format!(
            "work response does not match protocol version {expected_version}: {error}"
        ))
    })
}

fn work_protocol_error(body: &[u8], expected_version: WorkProtocolVersion) -> CliError {
    match decode_work_response(body, expected_version) {
        Ok(WorkProtocolResponse {
            result: WorkResult::Error(error),
            ..
        }) => classify_remote(
            0,
            error.code.as_str(),
            &error.message,
            error.retryable,
            false,
        ),
        Ok(_) => CliError::internal("work response has an unexpected error result"),
        Err(error) => error,
    }
}

fn check_work_response_version(
    actual: u16,
    expected: WorkProtocolVersion,
) -> Result<WorkProtocolVersion, CliError> {
    if actual != expected.as_u16() {
        return Err(CliError::internal(format!(
            "work response protocol version {actual} does not match attempted version {expected}"
        )));
    }
    WorkProtocolVersion::try_from(actual).map_err(|error| {
        CliError::internal(format!(
            "work response has an unsupported protocol version: {error}"
        ))
    })
}

#[derive(Debug, Deserialize)]
struct RawUnitResultPayload {
    queue_id: String,
    units: Vec<RawCompletedResult>,
    next_after_ordinal: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawCompletedResult {
    unit_id: String,
    ordinal: u64,
    result_digest: String,
    result: Option<Box<RawValue>>,
}

fn completed_summary(client: &ApiClient, queue: &str) -> Result<BTreeMap<u64, String>, CliError> {
    let queue_id = parse_queue_id(queue)?;
    let mut cursor = None;
    let mut expected = BTreeMap::new();
    loop {
        let response = client.work_action(WorkAction::UnitSummaries(UnitSummariesRequest {
            queue_id: queue_id.clone(),
            states: Some(vec![WorkUnitState::Completed]),
            after_ordinal: cursor,
            limit: DEFAULT_PAGE_LIMIT,
        }))?;
        let page = protocol_payload(&response, "unit_summaries")?;
        let units = page
            .get("units")
            .and_then(Value::as_array)
            .ok_or_else(|| CliError::internal("unit summary response has no units"))?;
        for unit in units {
            if unit
                .get("status")
                .and_then(|status| status.get("state"))
                .and_then(Value::as_str)
                == Some("completed")
                && let (Some(ordinal), Some(digest)) = (
                    unit.get("ordinal").and_then(Value::as_u64),
                    unit.get("status")
                        .and_then(|status| status.get("result_digest"))
                        .and_then(Value::as_str),
                )
            {
                expected.insert(ordinal, digest.to_owned());
            }
        }
        let next = page.get("next_after_ordinal").and_then(Value::as_u64);
        if next.is_none() || next == cursor {
            break;
        }
        cursor = next;
    }
    Ok(expected)
}

fn verify_entries(
    stage: &Path,
    entries: &[ExportEntry],
    expected: &BTreeMap<u64, String>,
) -> Vec<String> {
    let mut errors = Vec::new();
    let actual = entries
        .iter()
        .map(|entry| entry.ordinal)
        .collect::<BTreeSet<_>>();
    for ordinal in expected.keys() {
        if !actual.contains(ordinal) {
            errors.push(format!("missing completed ordinal {ordinal}"));
        }
    }
    for ordinal in actual.difference(&expected.keys().copied().collect()) {
        errors.push(format!("unexpected completed ordinal {ordinal}"));
    }
    for entry in entries {
        let Some(expected_digest) = expected.get(&entry.ordinal) else {
            continue;
        };
        if expected_digest != &entry.result_digest {
            errors.push(format!(
                "ordinal {} advertises a different digest",
                entry.ordinal
            ));
        }
        let Some(path) = &entry.path else {
            errors.push(format!(
                "unit {} has no retained result body",
                entry.unit_id
            ));
            continue;
        };
        match fs::read(stage.join(path)) {
            Ok(bytes) => {
                let actual = sha256_hex(&bytes);
                if actual != entry.result_digest {
                    errors.push(format!(
                        "unit {} result digest does not match",
                        entry.unit_id
                    ));
                }
            }
            Err(_) => errors.push(format!("unit {} result file is missing", entry.unit_id)),
        }
    }
    errors
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    let digest = Sha256::digest(bytes);
    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in digest {
        encoded.push(HEX[usize::from(byte >> 4)] as char);
        encoded.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    encoded
}

fn list_catalog(client: &ApiClient) -> Result<Vec<String>, CliError> {
    let mut before: Option<String> = None;
    let mut queues = Vec::new();
    loop {
        let mut path = "/v1/queues?limit=100".to_owned();
        if let Some(cursor) = &before {
            path.push_str("&before_queue_id=");
            path.push_str(cursor);
        }
        let value = client.get(&path)?;
        let page = value
            .as_object()
            .ok_or_else(|| CliError::internal("catalog response is not an object"))?;
        let rows = page
            .get("queues")
            .and_then(Value::as_array)
            .ok_or_else(|| CliError::internal("catalog response has no queues"))?;
        for row in rows {
            if let Some(queue) = row.get("queue_id").and_then(Value::as_str) {
                queues.push(queue.to_owned());
            }
        }
        let next = page
            .get("next_before_queue_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if next.is_none() || next == before {
            break;
        }
        before = next;
    }
    Ok(queues)
}

fn protocol_payload(response: &Value, expected: &str) -> Result<Value, CliError> {
    let version = response
        .get("version")
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok())
        .and_then(|value| WorkProtocolVersion::try_from(value).ok());
    if version.is_none() {
        return Err(CliError::internal(
            "protocol response has an unsupported version",
        ));
    }
    if response.get("result").and_then(Value::as_str) != Some(expected) {
        if response.get("result").and_then(Value::as_str) == Some("error") {
            return Err(protocol_error(response));
        }
        return Err(CliError::internal(format!(
            "expected protocol result {expected}"
        )));
    }
    response
        .get("payload")
        .cloned()
        .ok_or_else(|| CliError::internal("protocol response has no payload"))
}

fn normalize_work_output(response: Value) -> Value {
    let Some(result) = response.get("result").and_then(Value::as_str) else {
        return response;
    };
    let Some(payload) = response.get("payload") else {
        return response;
    };
    let mut object = match payload.as_object() {
        Some(object) => object.clone(),
        None => return response,
    };
    object.insert("result".to_owned(), Value::String(result.to_owned()));
    Value::Object(object)
}

fn protocol_error(response: &Value) -> CliError {
    let payload = response.get("payload").cloned().unwrap_or_default();
    let code = payload
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("invalid_response");
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("cloudlease rejected the request.");
    classify_remote(
        0,
        code,
        message,
        payload
            .get("retryable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        false,
    )
}

fn resolve_queue(positional: Option<&str>, option: Option<&str>) -> Result<String, CliError> {
    match (positional, option) {
        (Some(_), Some(_)) => Err(CliError::usage("queue id was provided twice")),
        (None, None) => Err(CliError::usage(
            "a queue id is required; pass QUEUE_ID or --queue",
        )),
        (Some(queue), None) | (None, Some(queue)) => {
            validate_queue_id(queue)?;
            Ok(queue.to_owned())
        }
    }
}

fn validate_queue_id(value: &str) -> Result<(), CliError> {
    let _ = parse_queue_id(value)?;
    Ok(())
}

fn parse_queue_id(value: &str) -> Result<WorkQueueId, CliError> {
    value
        .parse()
        .map_err(|_| CliError::usage("queue id must be a canonical lowercase UUIDv7"))
}

fn parse_worker_id(value: &str) -> Result<WorkerId, CliError> {
    value
        .parse()
        .map_err(|_| CliError::usage("worker id must contain 1 to 128 non-control characters"))
}

fn parse_unit_id(value: &str) -> Result<WorkUnitId, CliError> {
    value
        .parse()
        .map_err(|_| CliError::usage("unit id must contain 1 to 128 non-control characters"))
}

fn mutation_id(value: Option<&str>) -> Result<String, CliError> {
    let id = value.map_or_else(|| Uuid::now_v7().to_string(), ToOwned::to_owned);
    let parsed: MutationId = id
        .parse()
        .map_err(|_| CliError::usage("mutation id must be a canonical lowercase UUIDv7"))?;
    Ok(parsed.as_str().to_owned())
}

fn parse_mutation_id(value: &str) -> Result<MutationId, CliError> {
    value
        .parse()
        .map_err(|_| CliError::usage("mutation id must be a canonical lowercase UUIDv7"))
}

fn parse_claim_mode(value: &str) -> Result<QueueClaimMode, CliError> {
    match value {
        "open" => Ok(QueueClaimMode::Open),
        "paused" => Ok(QueueClaimMode::Paused),
        _ => Err(CliError::usage("claim mode must be open or paused")),
    }
}

fn partial_path(output: &Path) -> Result<PathBuf, CliError> {
    let name = output
        .file_name()
        .ok_or_else(|| CliError::usage("export output must name a directory"))?
        .to_string_lossy();
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    Ok(parent.join(format!("{name}.partial-{}", Uuid::now_v7())))
}

fn status_state(status: &Value) -> Result<&str, CliError> {
    status
        .get("summary")
        .and_then(|summary| summary.get("state"))
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::internal("status response has no queue state"))
}

fn capture_is_partial(start: &Value, end: &Value) -> bool {
    let Ok(start_state) = status_state(start) else {
        return true;
    };
    let Ok(end_state) = status_state(end) else {
        return true;
    };
    let immutable = matches!(end_state, "completed" | "cancelled" | "deadline_exceeded");
    start_state != end_state || !immutable
}

fn unix_seconds() -> Result<u64, CliError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| CliError::internal("system clock is before the Unix epoch"))
}

fn write_manifest(stage: &Path, value: &Value) -> Result<(), CliError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| CliError::internal(format!("cannot encode export manifest: {error}")))?;
    write_atomic(&stage.join("manifest.json"), &bytes)
        .map_err(|error| CliError::unavailable(format!("cannot write export manifest: {error}")))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("output path has no parent"))?;
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("output path has no filename"))?
        .to_string_lossy();
    let temporary = parent.join(format!(".{name}.tmp-{}", Uuid::now_v7()));
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)
}

struct ApiClient {
    base_url: Endpoint,
    token: String,
    client: Client,
}

enum WorkResponse {
    Body(Vec<u8>),
    UnsupportedVersion(Vec<u8>),
}

impl ApiClient {
    fn new(base_url: Endpoint, token: &Token) -> Result<Self, CliError> {
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            // a redirect could carry the bearer token somewhere the config never named
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("cloudlease-cli/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| CliError::internal(format!("cannot create HTTP client: {error}")))?;
        Ok(Self {
            base_url,
            token: token.expose().to_owned(),
            client,
        })
    }

    fn endpoint(&self, path: &str) -> Result<Url, CliError> {
        self.base_url.join(path).map_err(CliError::internal)
    }

    fn get(&self, path: &str) -> Result<Value, CliError> {
        let body = self.request(self.client.get(self.endpoint(path)?), false)?;
        serde_json::from_slice(&body)
            .map_err(|error| CliError::internal(format!("API returned invalid JSON: {error}")))
    }

    fn post(&self, path: &str) -> Result<Value, CliError> {
        let body = self.request(self.client.post(self.endpoint(path)?), true)?;
        serde_json::from_slice(&body)
            .map_err(|error| CliError::internal(format!("API returned invalid JSON: {error}")))
    }

    fn status(&self, queue: &str) -> Result<Value, CliError> {
        let path = format!("/v1/status?queue_id={queue}");
        self.get(&path)
    }

    fn work_action(&self, action: WorkAction) -> Result<Value, CliError> {
        let (response, version) = self.work_request(action)?;
        let typed = decode_work_response(&response, version)?;
        serde_json::to_value(typed)
            .map_err(|error| CliError::internal(format!("cannot decode work response: {error}")))
    }

    fn work_raw_action(
        &self,
        action: WorkAction,
    ) -> Result<(Vec<u8>, WorkProtocolVersion), CliError> {
        self.work_request(action)
    }

    fn work_request(&self, action: WorkAction) -> Result<(Vec<u8>, WorkProtocolVersion), CliError> {
        let mut version = WorkProtocolVersion::V3;
        loop {
            let request =
                WorkProtocolRequest::for_version(version, action.clone()).map_err(|error| {
                    CliError::internal(format!(
                        "cannot encode work request for protocol version {version}: {error}"
                    ))
                })?;
            let body = serde_json::to_value(request).map_err(|error| {
                CliError::internal(format!("cannot encode work request: {error}"))
            })?;
            match self.request_work_version(
                self.client.post(self.endpoint("/v1/work")?).json(&body),
                version,
            )? {
                WorkResponse::Body(response) => return Ok((response, version)),
                WorkResponse::UnsupportedVersion(_) if version == WorkProtocolVersion::V3 => {
                    version = WorkProtocolVersion::LegacyV2;
                }
                WorkResponse::UnsupportedVersion(response) => {
                    return Err(work_protocol_error(&response, version));
                }
            }
        }
    }

    fn request_work_version(
        &self,
        request: RequestBuilder,
        expected_version: WorkProtocolVersion,
    ) -> Result<WorkResponse, CliError> {
        let mut last = None;
        for attempt in 0..MAX_ATTEMPTS {
            let request = request
                .try_clone()
                .ok_or_else(|| CliError::internal("HTTP request could not be cloned for retry"))?;
            match request
                .header(AUTHORIZATION, format!("Bearer {}", self.token))
                .header(CONTENT_TYPE, "application/json")
                .send()
            {
                Ok(response) => {
                    let status = response.status().as_u16();
                    let bytes = response
                        .bytes()
                        .map_err(|error| {
                            CliError::unavailable(format!(
                                "API response could not be read: {error}"
                            ))
                        })?
                        .to_vec();
                    let successful = (200..300).contains(&status);
                    let inspection = inspect_work_response(&bytes, expected_version, successful)?;
                    if successful {
                        return Ok(match inspection {
                            WorkResponseInspection::Other => WorkResponse::Body(bytes),
                            WorkResponseInspection::UnsupportedVersion => {
                                WorkResponse::UnsupportedVersion(bytes)
                            }
                        });
                    }
                    let remote = remote_error(status, &bytes);
                    let retryable =
                        remote.retryable || status == 408 || status == 429 || status >= 500;
                    let error = classify_remote(
                        status,
                        &remote.code,
                        &remote.message,
                        remote.retryable,
                        status >= 500 || remote.retryable,
                    );
                    if retryable && attempt + 1 < MAX_ATTEMPTS {
                        last = Some(error);
                        thread::sleep(RETRY_DELAY.saturating_mul((attempt + 1) as u32));
                        continue;
                    }
                    if matches!(inspection, WorkResponseInspection::UnsupportedVersion) {
                        return Ok(WorkResponse::UnsupportedVersion(bytes));
                    }
                    return Err(error);
                }
                Err(error) => {
                    let value = CliError::Unavailable {
                        message: sanitize_text(&error.to_string(), &self.token),
                    };
                    if attempt + 1 < MAX_ATTEMPTS {
                        last = Some(value);
                        thread::sleep(RETRY_DELAY.saturating_mul((attempt + 1) as u32));
                        continue;
                    }
                    return Err(value);
                }
            }
        }
        Err(last.unwrap_or_else(|| CliError::unavailable("API request failed")))
    }

    fn catalog_operation(&self, queue: &str, operation: Value) -> Result<Value, CliError> {
        let path = format!("/v1/queues/{queue}/operations/result_export");
        let response = self.request(
            self.client.put(self.endpoint(&path)?).json(&operation),
            true,
        )?;
        serde_json::from_slice(&response).map_err(|error| {
            CliError::internal(format!("catalog response is invalid JSON: {error}"))
        })
    }

    fn request(&self, request: RequestBuilder, mutating: bool) -> Result<Vec<u8>, CliError> {
        let mut last = None;
        for attempt in 0..MAX_ATTEMPTS {
            let request = request
                .try_clone()
                .ok_or_else(|| CliError::internal("HTTP request could not be cloned for retry"))?;
            match request
                .header(AUTHORIZATION, format!("Bearer {}", self.token))
                .header(CONTENT_TYPE, "application/json")
                .send()
            {
                Ok(response) => {
                    let status = response.status().as_u16();
                    let bytes = response
                        .bytes()
                        .map_err(|error| {
                            CliError::unavailable(format!(
                                "API response could not be read: {error}"
                            ))
                        })?
                        .to_vec();
                    if (200..300).contains(&status) {
                        return Ok(bytes);
                    }
                    let remote = remote_error(status, &bytes);
                    let retryable =
                        remote.retryable || status == 408 || status == 429 || status >= 500;
                    let error = classify_remote(
                        status,
                        &remote.code,
                        &remote.message,
                        remote.retryable,
                        mutating && (status >= 500 || remote.retryable),
                    );
                    if retryable && attempt + 1 < MAX_ATTEMPTS {
                        last = Some(error);
                        thread::sleep(RETRY_DELAY.saturating_mul((attempt + 1) as u32));
                        continue;
                    }
                    return Err(error);
                }
                Err(error) => {
                    let value = CliError::Unavailable {
                        message: sanitize_text(&error.to_string(), &self.token),
                    };
                    if attempt + 1 < MAX_ATTEMPTS {
                        last = Some(value);
                        thread::sleep(RETRY_DELAY.saturating_mul((attempt + 1) as u32));
                        continue;
                    }
                    return Err(value);
                }
            }
        }
        Err(last.unwrap_or_else(|| CliError::unavailable("API request failed")))
    }
}

struct RemoteError {
    code: String,
    message: String,
    retryable: bool,
}

fn remote_error(status: u16, body: &[u8]) -> RemoteError {
    let value: Value = serde_json::from_slice(body).unwrap_or_default();
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        return RemoteError {
            code: error.to_owned(),
            message: value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("cloudlease rejected the request.")
                .to_owned(),
            retryable: status >= 500,
        };
    }
    if value.get("result").and_then(Value::as_str) == Some("error") {
        let payload = value.get("payload").cloned().unwrap_or_default();
        return RemoteError {
            code: payload
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("invalid_response")
                .to_owned(),
            message: payload
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("cloudlease rejected the request.")
                .to_owned(),
            retryable: payload
                .get("retryable")
                .and_then(Value::as_bool)
                .unwrap_or(status >= 500),
        };
    }
    RemoteError {
        code: "invalid_response".to_owned(),
        message: "cloudlease returned an unreadable error.".to_owned(),
        retryable: status >= 500,
    }
}

fn classify_remote(
    status: u16,
    code: &str,
    message: &str,
    retryable: bool,
    outcome_unknown: bool,
) -> CliError {
    let message = message.to_owned();
    match code {
        "unauthorized" => CliError::Authentication { message },
        "queue_not_found" | "unknown_unit" | "worker_not_registered" => {
            CliError::NotFound { message }
        }
        "mutation_conflict" | "result_conflict" | "queue_closed" | "progress_conflict" => {
            CliError::Conflict { message }
        }
        "invalid_request" | "unsupported_version" | "request_too_large" => {
            CliError::Usage { message }
        }
        _ if retryable || status >= 500 || outcome_unknown => CliError::Unavailable { message },
        _ if status == 409 => CliError::Conflict { message },
        _ if status == 404 => CliError::NotFound { message },
        _ => CliError::Internal { message },
    }
}

fn write_output(
    stdout: &mut dyn Write,
    json_output: bool,
    value: &Value,
    token: &str,
) -> io::Result<()> {
    let sanitized = redact_value(value, token);
    if json_output {
        serde_json::to_writer_pretty(&mut *stdout, &sanitized)?;
        writeln!(stdout)
    } else {
        write_human(stdout, &sanitized)
    }
}

fn write_human(stdout: &mut dyn Write, value: &Value) -> io::Result<()> {
    if let Some(object) = value.as_object() {
        if let (Some(queue), Some(state)) = (
            object.get("queue_id").and_then(Value::as_str),
            object.get("state").and_then(Value::as_str),
        ) {
            writeln!(stdout, "queue {queue} state={state}")?;
        }
        if let Some(summary) = object.get("summary").and_then(Value::as_object) {
            if let (Some(queue), Some(state)) = (
                summary.get("queue_id").and_then(Value::as_str),
                summary.get("state").and_then(Value::as_str),
            ) {
                writeln!(stdout, "queue {queue} state={state}")?;
            }
            writeln!(
                stdout,
                "units total={} pending={} leased={} completed={} failed={} cancelled={}",
                number(summary, "total_units"),
                number(summary, "pending_units"),
                number(summary, "leased_units"),
                number(summary, "completed_units"),
                number(summary, "failed_units"),
                number(summary, "cancelled_units"),
            )?;
        }
        if let Some(workers) = object.get("workers").and_then(Value::as_array) {
            let now = unix_seconds().ok();
            for worker in workers {
                writeln!(stdout, "{}", human_worker(worker, now))?;
            }
        }
        if let Some(lines) = object.get("lines").and_then(Value::as_array) {
            for line in lines {
                writeln!(stdout, "{}", human_log_line(line))?;
            }
            if let Some(cursor) = object.get("next_after_sequence").and_then(Value::as_u64) {
                writeln!(stdout, "more lines remain; resume with --after {cursor}")?;
            }
        }
        if let Some(units) = object.get("units").and_then(Value::as_array) {
            for unit in units {
                let id = unit.get("unit_id").and_then(Value::as_str).unwrap_or("?");
                let state = unit
                    .get("status")
                    .and_then(|status| status.get("state"))
                    .and_then(Value::as_str)
                    .or_else(|| unit.get("state").and_then(Value::as_str))
                    .unwrap_or("?");
                writeln!(stdout, "unit {id} state={state}")?;
            }
        }
        if let Some(findings) = object.get("findings").and_then(Value::as_array) {
            for finding in findings {
                let id = finding
                    .get("unit_id")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                let ordinal = finding.get("ordinal").and_then(Value::as_u64).unwrap_or(0);
                let digest = finding
                    .get("result_digest")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                writeln!(stdout, "finding {ordinal} unit={id} digest={digest}")?;
                match finding.get("result") {
                    Some(Value::Null) | None => writeln!(stdout, "  result not retained")?,
                    Some(result) => writeln!(
                        stdout,
                        "{}",
                        serde_json::to_string_pretty(result).unwrap_or_default()
                    )?,
                }
            }
        }
        if let Some(events) = object.get("events").and_then(Value::as_array) {
            for event in events {
                writeln!(
                    stdout,
                    "event {} {}",
                    event.get("sequence").and_then(Value::as_u64).unwrap_or(0),
                    event.get("kind").and_then(Value::as_str).unwrap_or("?")
                )?;
            }
        }
        if let Some(mode) = object.get("claim_mode").and_then(Value::as_str) {
            writeln!(stdout, "claims {mode}")?;
        }
        if let Some(limit) = object.get("max_active_leases").and_then(Value::as_u64) {
            writeln!(stdout, "lease limit {limit}")?;
        }
        if let (Some(queue), Some(partial)) = (
            object.get("queue_id").and_then(Value::as_str),
            object.get("partial").and_then(Value::as_bool),
        ) {
            writeln!(stdout, "queue {queue} partial={partial}")?;
        }
        if let Some(output) = object.get("output").and_then(Value::as_str) {
            writeln!(stdout, "exported to {output}")?;
        }
        if let Some(verification) = object.get("verification").and_then(Value::as_str) {
            writeln!(stdout, "verification {verification}")?;
        }
        if let Some(warnings) = object.get("warnings").and_then(Value::as_array) {
            for warning in warnings.iter().filter_map(Value::as_str) {
                writeln!(stdout, "warning: {warning}")?;
            }
        }
        if object.get("mutation_id").is_some() {
            if let Some(mutation) = object.get("mutation_id").and_then(Value::as_str) {
                writeln!(stdout, "mutation {mutation}")?;
            } else {
                writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string_pretty(value).unwrap_or_default()
                )?;
            }
        }
        if object.is_empty() {
            writeln!(stdout, "{{}}")?;
        }
        return Ok(());
    }
    writeln!(stdout, "{}", value)
}

fn human_worker(value: &Value, now: Option<u64>) -> String {
    let mut line = format!(
        "worker {} state={}",
        value
            .get("worker_id")
            .and_then(Value::as_str)
            .unwrap_or("?"),
        value.get("state").and_then(Value::as_str).unwrap_or("?")
    );
    if let Some(seen) = value.get("last_seen_unix_seconds").and_then(Value::as_i64) {
        line.push_str(&format!(" last_seen={}", clock_time(seen)));
    }
    let Some(telemetry) = value.get("telemetry").filter(|value| value.is_object()) else {
        return line;
    };
    if let Some(name) = telemetry.get("gpu_name").and_then(Value::as_str) {
        line.push_str(&format!(" gpu={name}"));
    }
    // idle claims refresh liveness without replacing the last GPU sample
    let observed = telemetry
        .get("observed_at_unix_seconds")
        .and_then(Value::as_u64);
    match now.zip(observed).and_then(|(now, at)| now.checked_sub(at)) {
        Some(age) => line.push_str(&format!(" sample_age={age}s")),
        None => line.push_str(" sample_age=unknown"),
    }
    if let Some(percent) = telemetry
        .get("gpu_utilization_percent")
        .and_then(Value::as_u64)
    {
        line.push_str(&format!(" util={percent}%"));
    }
    if let Some(celsius) = telemetry
        .get("gpu_temperature_celsius")
        .and_then(Value::as_i64)
    {
        line.push_str(&format!(" temp={celsius}C"));
    }
    if let (Some(used), Some(total)) = (
        telemetry.get("gpu_memory_used_mib").and_then(Value::as_u64),
        telemetry
            .get("gpu_memory_total_mib")
            .and_then(Value::as_u64),
    ) {
        line.push_str(&format!(" memory={used}/{total}MiB"));
    }
    if let Some(instance) = telemetry
        .get("provider_instance_id")
        .and_then(Value::as_str)
    {
        line.push_str(&format!(" instance={instance}"));
    }
    line
}

fn human_log_line(value: &Value) -> String {
    let stream = match value.get("stream").and_then(Value::as_str) {
        Some("stdout") => "out",
        Some("stderr") => "err",
        Some("system") => "sys",
        _ => "?",
    };
    format!(
        "{} {stream} {}",
        clock_time(
            value
                .get("observed_at_unix_seconds")
                .and_then(Value::as_i64)
                .unwrap_or_default()
        ),
        value.get("text").and_then(Value::as_str).unwrap_or("")
    )
}

/// Formats a Unix time as a UTC `HH:MM:SS` wall clock reading
fn clock_time(unix_seconds: i64) -> String {
    let seconds_of_day = unix_seconds.rem_euclid(86_400);
    format!(
        "{:02}:{:02}:{:02}",
        seconds_of_day / 3_600,
        (seconds_of_day % 3_600) / 60,
        seconds_of_day % 60
    )
}

fn number(value: &Map<String, Value>, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn write_error(stderr: &mut dyn Write, json_output: bool, error: &CliError, token: Option<&str>) {
    let message = token.map_or_else(
        || error.to_string(),
        |token| sanitize_text(&error.to_string(), token),
    );
    if json_output {
        let value = json!({
            "error": error_code(error),
            "message": message,
            "exit_class": error.exit_class().code(),
            "outcome_unknown": matches!(error, CliError::Unavailable { .. }),
        });
        let _ = serde_json::to_writer_pretty(&mut *stderr, &value);
        let _ = writeln!(stderr);
    } else {
        let _ = writeln!(stderr, "{message}");
    }
}

fn error_code(error: &CliError) -> &'static str {
    match error {
        CliError::Usage { .. } => "invalid_request",
        CliError::Authentication { .. } => "unauthorized",
        CliError::NotFound { .. } => "not_found",
        CliError::Conflict { .. } => "conflict",
        CliError::Unavailable { .. } => "unavailable",
        CliError::Verification { .. } => "verification_failed",
        CliError::Internal { .. } => "internal",
    }
}

fn redact_value(value: &Value, token: &str) -> Value {
    match value {
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|value| redact_value(value, token))
                .collect(),
        ),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, value)| {
                    let sensitive = matches!(
                        key.to_ascii_lowercase().as_str(),
                        "token" | "operator_token" | "authorization" | "password" | "secret"
                    );
                    (
                        key.clone(),
                        if sensitive {
                            Value::String("<redacted>".to_owned())
                        } else {
                            redact_value(value, token)
                        },
                    )
                })
                .collect(),
        ),
        Value::String(string) => Value::String(sanitize_text(string, token)),
        _ => value.clone(),
    }
}

fn sanitize_text(value: &str, token: &str) -> String {
    if token.is_empty() {
        value.to_owned()
    } else {
        value.replace(token, "<redacted>")
    }
}

impl Outcome {
    fn success(value: Value) -> Self {
        Self {
            value,
            verification_failed: false,
            text: None,
        }
    }

    fn with_text(value: Value, text: String) -> Self {
        Self {
            value,
            verification_failed: false,
            text: Some(text),
        }
    }
}

impl CliError {
    fn unavailable(message: impl Into<String>) -> Self {
        Self::Unavailable {
            message: message.into(),
        }
    }

    fn conflict_path(path: &Path) -> Self {
        Self::Conflict {
            message: format!("output directory {} already exists", path.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, net::TcpListener, os::unix::fs::PermissionsExt as _};
    use tempfile::tempdir;

    fn token() -> Token {
        Token::parse(&"x".repeat(32)).expect("token")
    }

    #[test]
    fn endpoint_keeps_a_configured_path_prefix() {
        let client = ApiClient::new(
            Endpoint::parse("https://example.test/cloudeck").expect("base URL"),
            &token(),
        )
        .expect("API client");

        assert_eq!(
            client.endpoint("/v1/status").expect("endpoint").as_str(),
            "https://example.test/cloudeck/v1/status"
        );
    }

    #[test]
    fn help_is_successful_and_uses_standard_output() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let exit = run_from(
            ["cloudeck", "queue", "scale", "--help"],
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(exit, ExitClass::Success);
        assert!(
            String::from_utf8(stdout)
                .expect("UTF-8 help")
                .contains("--leases")
        );
        assert!(stderr.is_empty());
    }

    #[test]
    fn usage_errors_exit_by_command_family() {
        let cases: [(&[&str], ExitClass); 7] = [
            (&["cloudlease"], ExitClass::Usage),
            (&["cloudlease", "nope"], ExitClass::Usage),
            (
                &["cloudlease", "queue", "status", "--nope"],
                ExitClass::Usage,
            ),
            (&["cloudlease", "stage"], ExitClass::Failure),
            (
                &["cloudlease", "deploy", "verify", "dir"],
                ExitClass::Failure,
            ),
            (
                &["cloudlease", "--json", "pull", "--nope"],
                ExitClass::Failure,
            ),
            (&["cloudlease", "scratch", "a", "b"], ExitClass::Failure),
        ];
        for (arguments, expected) in cases {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let exit = run_from(arguments.iter().copied(), &mut stdout, &mut stderr);
            assert_eq!(exit, expected, "{arguments:?}");
            assert_eq!(
                expected.code(),
                if expected == ExitClass::Failure { 1 } else { 2 }
            );
            assert!(stdout.is_empty(), "{arguments:?}");
            assert!(!stderr.is_empty(), "{arguments:?}");
        }
    }

    #[test]
    fn operations_commands_refuse_the_queue_flags() {
        for flags in [
            &["--json"][..],
            &["--context", "default"][..],
            &["--config", "config.toml"][..],
        ] {
            let mut arguments = vec!["cloudlease"];
            arguments.extend_from_slice(flags);
            // a missing deploy directory would fail too, so the flag must be what is refused:
            // the queue flags come first, before anything touches the disk
            arguments.extend(["deploy", "check", "/nonexistent"]);
            let args = CliArgs::try_parse_from(&arguments).expect("flags parse globally");
            assert!(matches!(args.command, Command::Ops(_)), "{arguments:?}");
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            assert_eq!(
                run(args, &mut stdout, &mut stderr),
                ExitClass::Failure,
                "{arguments:?}"
            );
        }
    }

    #[test]
    fn requested_command_surface_parses() {
        let queue = "00000000-0000-7000-8000-000000000000";
        let commands = [
            vec![
                "cloudeck",
                "queue",
                "create",
                "--request",
                "queue.json",
                "--worker-token-file",
                "worker-token.txt",
            ],
            vec!["cloudeck", "queue", "status", queue],
            vec!["cloudeck", "queue", "scale", queue, "--leases", "8"],
            vec!["cloudeck", "queue", "findings", queue],
            vec![
                "cloudeck", "queue", "export", queue, "--output", "results", "--verify",
            ],
            vec!["cloudeck", "worker", "list", queue],
            vec!["cloudeck", "worker", "logs", "worker-1", "--queue", queue],
            vec![
                "cloudeck", "worker", "logs", "worker-1", "--queue", queue, "--after", "12",
                "--limit", "64", "--follow",
            ],
            vec!["cloudeck", "unit", "inspect", "unit-1"],
            vec!["cloudeck", "queue", "pause", queue],
            vec!["cloudeck", "queue", "resume", queue],
            vec!["cloudeck", "queue", "cancel", queue, "--yes"],
            vec!["cloudlease", "queue", "pools", "status", queue],
            vec!["cloudlease", "queue", "pools", "cancel", queue, "--yes"],
            vec!["cloudlease", "queue", "profiles", "list"],
            vec![
                "cloudlease",
                "queue",
                "profiles",
                "list",
                "--after",
                "modal-cpu",
            ],
            vec!["cloudlease", "queue", "profiles", "show", "modal-cpu"],
            vec!["cloudlease", "status"],
            vec!["cloudlease", "--context", "lab", "status", "--json"],
            vec!["cloudlease", "machines", "classes"],
            vec!["cloudlease", "machines", "classes", "--provider", "aws"],
            vec!["cloudlease", "machines", "runs"],
            vec!["cloudlease", "machines", "runs", "--all", "--since", "7d"],
            vec![
                "cloudlease",
                "machines",
                "spend",
                "--since",
                "2026-12-01T00:00:00Z",
            ],
            vec!["cloudlease", "stage", "put", "out.bin", "runs/out.bin"],
            vec!["cloudlease", "stage", "has", "runs/out.bin"],
            vec!["cloudlease", "stage", "seal"],
            vec!["cloudlease", "stage", "watch"],
            vec!["cloudlease", "stage", "mint", "run-1", "-"],
            vec!["cloudlease", "pull", "run-1", "out"],
            vec!["cloudlease", "pull", "sign", "run-1"],
            vec!["cloudlease", "scratch"],
            vec!["cloudlease", "deploy", "check", "dir"],
            vec!["cloudlease", "deploy", "deploy", "dir", "--message", "why"],
            vec!["cloudlease", "deploy", "verify", "dir", "version"],
        ];

        for command in commands {
            CliArgs::try_parse_from(command).expect("command must parse");
        }
    }

    #[test]
    fn removed_names_no_longer_parse() {
        let queue = "00000000-0000-7000-8000-000000000000";
        for command in [
            vec!["cloudlease", "--profile", "prod", "queue", "status", queue],
            vec!["cloudlease", "profile", "list"],
            vec!["cloudlease", "pool", "status", queue],
            vec!["cloudlease", "queue", "profile", "list"],
            vec!["cloudlease", "machines", "classes", "--provider", "vast"],
            vec!["cloudlease", "machines", "spend", "--since", "yesterday"],
        ] {
            let error = CliArgs::try_parse_from(&command).expect_err("removed name must fail");
            assert_ne!(error.kind(), ErrorKind::DisplayHelp, "{command:?}");
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            assert_eq!(
                run_from(command.iter().copied(), &mut stdout, &mut stderr),
                ExitClass::Usage,
                "{command:?}"
            );
        }
    }

    #[test]
    fn human_export_output_shows_catalog_warning() {
        let mut output = Vec::new();
        let value = json!({
            "output": "/tmp/results",
            "verification": "verified",
            "warnings": ["export is published, but catalog status was not updated"],
        });

        write_human(&mut output, &value).expect("human output");

        assert!(
            String::from_utf8(output)
                .expect("UTF-8 output")
                .contains("warning: export is published, but catalog status was not updated")
        );
    }

    #[test]
    fn human_log_page_shows_clock_stream_and_resume_cursor() {
        let mut output = Vec::new();
        let value = json!({
            "queue_id": "00000000-0000-7000-8000-000000000000",
            "worker_id": "worker-1",
            "lines": [
                {"sequence": 4, "stream": "stdout", "observed_at_unix_seconds": 1_755_000_061_i64, "text": "loading model"},
                {"sequence": 5, "stream": "system", "observed_at_unix_seconds": 1_755_000_062_i64, "text": "observation push recovered"},
            ],
            "next_after_sequence": 5,
        });

        write_human(&mut output, &value).expect("human output");

        let output = String::from_utf8(output).expect("UTF-8 output");
        assert!(output.contains("12:01:01 out loading model"));
        assert!(output.contains("12:01:02 sys observation push recovered"));
        assert!(output.contains("more lines remain; resume with --after 5"));
    }

    #[test]
    fn human_worker_distinguishes_a_fresh_claim_from_an_old_gpu_sample() {
        let row = human_worker(
            &json!({
                "worker_id": "worker-1",
                "state": "active",
                "last_seen_unix_seconds": 1_755_000_061_i64,
                "telemetry": {
                    "gpu_name": "RTX 4090",
                    "gpu_utilization_percent": 97,
                    "gpu_temperature_celsius": 71,
                    "gpu_memory_used_mib": 18_000,
                    "gpu_memory_total_mib": 24_564,
                    "provider_instance_id": "vast-42",
                    "observed_at_unix_seconds": 1_755_000_001_i64,
                },
            }),
            Some(1_755_000_061),
        );

        assert_eq!(
            row,
            "worker worker-1 state=active last_seen=12:01:01 gpu=RTX 4090 sample_age=60s util=97% temp=71C memory=18000/24564MiB instance=vast-42"
        );
    }

    #[test]
    fn human_worker_row_without_telemetry_keeps_the_short_form() {
        let row = human_worker(&json!({"worker_id": "worker-1", "state": "stale"}), None);

        assert_eq!(row, "worker worker-1 state=stale");
    }

    #[test]
    fn credentials_are_redacted_in_nested_output() {
        let value = json!({
            "operator_token": "token-token-token-token-token-token-token-token",
            "nested": ["token-token-token-token-token-token-token-token", {"text": "ok"}]
        });
        let token = "token-token-token-token-token-token-token-token";
        assert_eq!(redact_value(&value, token)["operator_token"], "<redacted>");
        assert_eq!(redact_value(&value, token)["nested"][0], "<redacted>");
    }

    #[test]
    fn raw_result_export_preserves_json_bytes() {
        let body = br#"{"version":3,"result":"unit_results","payload":{"queue_id":"01912345-6789-7abc-8def-0123456789ab","units":[{"unit_id":"u","ordinal":2,"result_digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","result": { "x": 1 }}],"next_after_ordinal":null}}"#;
        let page = raw_unit_result_page(body, WorkProtocolVersion::V3).expect("valid result page");
        assert_eq!(page.queue_id, "01912345-6789-7abc-8def-0123456789ab");
        assert_eq!(
            page.results[0].bytes.as_deref(),
            Some(br#"{ "x": 1 }"#.as_slice())
        );
    }

    #[test]
    fn raw_result_export_accepts_legacy_v2_and_preserves_json_bytes() {
        let body = br#"{"version":2,"result":"unit_results","payload":{"queue_id":"01912345-6789-7abc-8def-0123456789ab","units":[{"unit_id":"u","ordinal":2,"result_digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","result": { "x": 1 }}],"next_after_ordinal":null}}"#;
        let page = raw_unit_result_page(body, WorkProtocolVersion::LegacyV2)
            .expect("valid legacy result page");

        assert_eq!(page.queue_id, "01912345-6789-7abc-8def-0123456789ab");
        assert_eq!(
            page.results[0].bytes.as_deref(),
            Some(br#"{ "x": 1 }"#.as_slice())
        );
    }

    #[test]
    fn work_action_falls_back_to_v2_after_typed_unsupported_version() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("listener address");
        let server = thread::spawn(move || {
            let responses = [
                (
                    400,
                    br#"{"version":3,"result":"error","payload":{"code":"unsupported_version","message":"queue uses protocol v2","retryable":false}}"#.as_slice(),
                ),
                (
                    200,
                    br#"{"version":2,"result":"queue_summary","payload":{"queue_id":"01912345-6789-7abc-8def-0123456789ab","state":"active","total_units":0,"pending_units":0,"leased_units":0,"completed_units":0,"failed_units":0,"cancelled_units":0,"reschedule_count":0,"attempt_count":0,"active_workers":0,"stale_workers":0,"aggregate_rate":null,"eta_seconds":null}}"#.as_slice(),
                ),
            ];
            let mut versions = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().expect("request");
                let mut request = Vec::new();
                let mut buffer = [0_u8; 1024];
                loop {
                    let count = stream.read(&mut buffer).expect("request bytes");
                    assert_ne!(count, 0, "request ended before its body");
                    request.extend_from_slice(&buffer[..count]);
                    let Some(header_end) =
                        request.windows(4).position(|window| window == b"\r\n\r\n")
                    else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then_some(value.trim())
                        })
                        .and_then(|value| value.parse::<usize>().ok())
                        .expect("content length");
                    if request.len() >= header_end + 4 + length {
                        let body_start = header_end + 4;
                        let value: Value =
                            serde_json::from_slice(&request[body_start..body_start + length])
                                .expect("request JSON");
                        versions.push(value["version"].as_u64().expect("request version"));
                        break;
                    }
                }
                let reason = if status == 200 { "OK" } else { "Bad Request" };
                let headers = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream
                    .write_all(headers.as_bytes())
                    .expect("response headers");
                stream.write_all(body).expect("response body");
            }
            versions
        });

        let client = ApiClient::new(
            Endpoint::parse(&format!("http://{address}")).expect("base URL"),
            &token(),
        )
        .expect("API client");
        let queue_id = "01912345-6789-7abc-8def-0123456789ab"
            .parse()
            .expect("queue id");
        let response = client
            .work_action(WorkAction::QueueSummary(
                cloudlease_queue::QueueSummaryRequest { queue_id },
            ))
            .expect("legacy response");

        assert_eq!(response["version"], 2);
        assert_eq!(server.join().expect("server result"), [3, 2]);
    }

    #[test]
    fn export_files_are_staged_under_partial_directory() {
        let directory = tempdir().expect("temp directory");
        let output = directory.path().join("results");
        let partial = partial_path(&output).expect("partial path");
        assert_eq!(partial.parent(), Some(directory.path()));
        assert!(
            partial
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("results.partial-"))
        );
        fs::create_dir_all(partial.join("results")).expect("staging directory");
        write_atomic(&partial.join("results/0.json"), br#"{"ok":true}"#).expect("result");
        assert_eq!(
            fs::read(partial.join("results/0.json")).expect("read"),
            br#"{"ok":true}"#
        );
    }

    #[test]
    fn export_publication_never_replaces_an_existing_directory() {
        let directory = tempdir().expect("temp directory");
        let stage = directory.path().join("stage");
        let output = directory.path().join("output");
        fs::create_dir(&stage).expect("stage directory");
        fs::create_dir(&output).expect("output directory");
        fs::write(output.join("owner"), b"existing").expect("existing marker");

        assert!(matches!(
            publish_directory(&stage, &output),
            Err(CliError::Conflict { .. })
        ));
        assert!(stage.exists());
        assert_eq!(
            fs::read(output.join("owner")).expect("existing marker"),
            b"existing"
        );
    }

    #[test]
    fn no_replace_publication_preserves_an_existing_file() {
        let directory = tempdir().expect("temp directory");
        let source = directory.path().join("source");
        let destination = directory.path().join("destination");
        fs::write(&source, b"new").expect("source");
        fs::write(&destination, b"existing").expect("destination");

        assert_eq!(
            rename_no_replace(&source, &destination)
                .expect_err("destination exists")
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&source).expect("source"), b"new");
        assert_eq!(fs::read(&destination).expect("destination"), b"existing");
    }

    #[cfg(unix)]
    #[test]
    fn export_artifacts_deny_group_and_other_access() {
        let directory = tempdir().expect("temp directory");
        let stage = directory.path().join("stage");
        create_private_directory(&stage).expect("stage directory");
        write_atomic(&stage.join("manifest.json"), b"{}").expect("manifest");

        assert_eq!(
            fs::metadata(&stage).expect("metadata").permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(stage.join("manifest.json"))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn verification_hashes_exact_staged_result_bytes() {
        let directory = tempdir().expect("temp directory");
        fs::create_dir_all(directory.path().join("results")).expect("result directory");
        let bytes = br#"{ "answer": 42 }"#;
        fs::write(directory.path().join("results/3.json"), bytes).expect("result file");
        let digest = sha256_hex(bytes);
        let entries = [ExportEntry {
            unit_id: "unit-3".to_owned(),
            ordinal: 3,
            result_digest: digest.clone(),
            path: Some("results/3.json".to_owned()),
        }];
        let expected = BTreeMap::from([(3, digest)]);

        assert!(verify_entries(directory.path(), &entries, &expected).is_empty());
    }

    #[test]
    fn missing_retained_body_fails_verification() {
        let directory = tempdir().expect("temp directory");
        let digest = "a".repeat(64);
        let entries = [ExportEntry {
            unit_id: "unit-5".to_owned(),
            ordinal: 5,
            result_digest: digest.clone(),
            path: None,
        }];
        let expected = BTreeMap::from([(5, digest)]);

        assert_eq!(
            verify_entries(directory.path(), &entries, &expected),
            ["unit unit-5 has no retained result body"]
        );
    }

    #[test]
    fn active_and_changed_captures_are_partial() {
        let active = json!({"summary": {"state": "active"}});
        let completed = json!({"summary": {"state": "completed"}});

        assert!(capture_is_partial(&active, &active));
        assert!(capture_is_partial(&active, &completed));
        assert!(!capture_is_partial(&completed, &completed));
    }

    #[test]
    fn mutation_id_must_be_uuid_v7() {
        assert!(mutation_id(Some("00000000-0000-7000-8000-000000000000")).is_ok());
        assert!(mutation_id(Some("00000000-0000-4000-8000-000000000000")).is_err());
    }
}
