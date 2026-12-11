//! `cloudlease status`: one diagnosis of the binary, the config and both Workers
//!
//! It always exits 0 once the diagnosis is done, so an agent reads a structured answer rather
//! than mistaking an unconfigured Worker for a usage error. Every state is a tagged variant
//! with only the fields that state has.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    thread,
};

use cloudlease_machines::{
    inspect::{AccessScope, CapsView, ClassesReport, RunsReport},
    provider::ProviderName,
    wire::HealthReport,
};
use cloudlease_queue::{QueueOverview, QueueOverviewPage, WorkerProfilePage};
use serde::{Deserialize, Serialize};

use crate::{
    build_info::{self, GitStamp, Staleness},
    config::{
        Config, ConfigLocation, Endpoint, LoadFailure, Lookup, MachinesAccess, MachinesRole,
        QueueAccess, SelectedContext, Token, WorkerConfig,
    },
    http::{ReadFailure, Reader},
    report::Report,
};

const MACHINES_POINTER: &str = "temporary cloud machines (DigitalOcean, phoenixNAP, Latitude.sh, \
                                AWS, GCP) are rented with `homebased pool`; list classes with \
                                `cloudlease machines classes` and runs with `cloudlease machines \
                                runs`";
const QUEUE_POINTER: &str = "Vast.ai and Modal managed queue pools are under `cloudlease queue \
                             pools` and `cloudlease queue profiles`; queues, workers and units \
                             under `cloudlease queue`, `worker` and `unit`";
const PROFILES_NOTE: &str = "worker profiles describe Vast.ai and Modal managed queue pools, not \
                             cloud machine classes (`cloudlease machines classes`)";

/// The whole diagnosis
#[derive(Debug, Serialize)]
pub(crate) struct StatusReport {
    cli: CliStatus,
    config: ConfigStatus,
    machines: MachinesStatus,
    queue: QueueStatus,
    pointers: Pointers,
}

#[derive(Debug, Serialize)]
struct Pointers {
    machines: &'static str,
    queue_pools: &'static str,
}

/// The binary
#[derive(Debug, Serialize)]
struct CliStatus {
    version: &'static str,
    git_sha: Option<String>,
    dirty: Option<bool>,
    staleness: Staleness,
}

/// Whether the config file loaded
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum ConfigState {
    /// The file was read
    Loaded,
    /// The search found no file, so only the environment configures the Workers
    NotFound,
    /// The file, or the selected context, could not be used
    Invalid {
        /// Why
        error: String,
    },
}

/// The config file and context
#[derive(Debug, Serialize)]
struct ConfigStatus {
    #[serde(flatten)]
    state: ConfigState,
    #[serde(flatten)]
    location: ConfigLocation,
    context: Option<SelectedContext>,
    available_contexts: Vec<String>,
}

/// What `GET /v1/health` answered
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum HealthCheck {
    /// It answered its report, `200` when every required setting works and `503` otherwise
    Answered {
        /// The HTTP status
        http_status: u16,
        /// The report
        report: HealthReport,
    },
    /// It answered something else
    Failed {
        /// What
        error: String,
    },
}

/// The machines Worker
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum MachinesStatus {
    /// No URL or no token is set
    Unconfigured {
        reason: String,
        endpoint: Option<Endpoint>,
        health: Option<HealthCheck>,
    },
    /// A setting is unusable: a bad URL, a malformed token or an unreadable token file
    Misconfigured {
        error: String,
        endpoint: Option<Endpoint>,
        health: Option<HealthCheck>,
    },
    /// The Worker did not answer
    Unreachable { endpoint: Endpoint, error: String },
    /// The Worker refused the token
    AuthFailed {
        endpoint: Endpoint,
        role: MachinesRole,
        health: HealthCheck,
        error: String,
    },
    /// The Worker answered a report with an error or with something unreadable
    Failing {
        endpoint: Endpoint,
        role: MachinesRole,
        health: HealthCheck,
        error: String,
    },
    /// Every report answered and the health report says every required setting works
    Ready(MachinesReports),
    /// Every report answered, but the health report says a required setting is broken, or
    /// it is unreadable
    Degraded(MachinesReports),
}

/// What the machines Worker's reports answered
#[derive(Debug, Serialize)]
struct MachinesReports {
    endpoint: Endpoint,
    auth_scope: AccessScope,
    worker_version: String,
    health: HealthCheck,
    caps: CapsView,
    class_count: usize,
    providers: Vec<ProviderName>,
    active_run_count: usize,
    runs_complete: bool,
    /// Why the other role's token, set but unusable, was not used
    unusable_token: Option<String>,
}

impl HealthCheck {
    /// Whether the Worker says every required setting works
    fn is_ok(&self) -> bool {
        matches!(self, Self::Answered { http_status: 200..=299, report } if report.ok)
    }
}

/// Which queue token a request carries
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum QueueRole {
    Operator,
    Admin,
}

/// How many queues are live, when the token may read the queue overviews
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum QueueCount {
    /// The operator token read the first page of queue overviews
    Counted {
        /// Queues not yet completed, failed, cancelled or past their deadline
        active_queue_count: usize,
        /// Queues whose status could not be read
        unreadable_queue_count: usize,
        /// Whether more queues exist past the first page
        queues_truncated: bool,
    },
    /// Only the admin token is set, and the overviews need the operator token
    NotRead {
        /// Why
        queues_note: &'static str,
    },
}

/// The queue Worker
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum QueueStatus {
    /// No URL or no token is set
    Unconfigured {
        reason: String,
        endpoint: Option<Endpoint>,
    },
    /// A setting is unusable
    Misconfigured {
        error: String,
        endpoint: Option<Endpoint>,
    },
    /// The Worker did not answer
    Unreachable { endpoint: Endpoint, error: String },
    /// The Worker refused the token
    AuthFailed {
        endpoint: Endpoint,
        role: QueueRole,
        error: String,
    },
    /// The Worker answered a read with an error or with something unreadable
    Failing {
        endpoint: Endpoint,
        role: QueueRole,
        error: String,
    },
    /// `GET /v1/ready` says the gateway is ready, and every read answered
    Ready(QueueReads),
    /// `GET /v1/ready` says the gateway lacks a setting, so its other routes cannot answer
    /// and are not read
    NotReady {
        endpoint: Endpoint,
        role: QueueRole,
        /// Why the other role's token, set but unusable, was not used
        unusable_token: Option<String>,
    },
}

/// What the queue Worker's reads answered
#[derive(Debug, Serialize)]
struct QueueReads {
    endpoint: Endpoint,
    role: QueueRole,
    worker_profile_count: usize,
    worker_profiles_truncated: bool,
    worker_profiles_note: &'static str,
    #[serde(flatten)]
    queues: QueueCount,
    /// Why the other role's token, set but unusable, was not used
    unusable_token: Option<String>,
}

/// Diagnoses everything, and returns every token it may have sent, for redaction; never
/// fails
pub(crate) fn diagnose(
    config: Result<Config, LoadFailure>,
    lookup: Lookup<'_>,
    cwd: Option<&Path>,
) -> (StatusReport, Vec<String>) {
    let stamp = build_info::stamp();
    let staleness = cwd.map_or_else(
        || Staleness::Unknown {
            reason: "the working directory is unreadable".to_owned(),
        },
        |cwd| build_info::staleness(cwd, stamp.as_ref()),
    );
    let cli = CliStatus {
        version: build_info::VERSION,
        git_sha: stamp.as_ref().map(|stamp: &GitStamp| stamp.sha.clone()),
        dirty: stamp.as_ref().map(|stamp| stamp.dirty),
        staleness,
    };
    let (config_status, machines, queue) = match config {
        Ok(config) => {
            let status = ConfigStatus {
                state: if config.location.resolved_path.is_some() {
                    ConfigState::Loaded
                } else {
                    ConfigState::NotFound
                },
                location: config.location.clone(),
                context: config.context.clone(),
                available_contexts: config.available_contexts(),
            };
            (status, config.machines(lookup), config.queue(lookup))
        }
        Err(failure) => {
            let error = format!("config is invalid: {}", failure.error);
            let status = ConfigStatus {
                state: ConfigState::Invalid {
                    error: failure.error,
                },
                location: failure.location,
                context: None,
                available_contexts: Vec::new(),
            };
            let machines = WorkerConfig::Invalid {
                endpoint: None,
                error: error.clone(),
            };
            let queue = WorkerConfig::Invalid {
                endpoint: None,
                error,
            };
            (status, machines, queue)
        }
    };
    let secrets = secrets(&machines, &queue);
    let (machines, queue) = match Reader::new() {
        Ok(reader) => thread::scope(|scope| {
            let machines_check = scope.spawn(|| check_machines(&reader, machines));
            let queue = check_queue(&reader, queue);
            let machines =
                machines_check
                    .join()
                    .unwrap_or_else(|_| MachinesStatus::Misconfigured {
                        error: "the machines check panicked".to_owned(),
                        endpoint: None,
                        health: None,
                    });
            (machines, queue)
        }),
        Err(error) => (
            MachinesStatus::Misconfigured {
                error: error.clone(),
                endpoint: None,
                health: None,
            },
            QueueStatus::Misconfigured {
                error,
                endpoint: None,
            },
        ),
    };
    let report = StatusReport {
        cli,
        config: config_status,
        machines,
        queue,
        pointers: Pointers {
            machines: MACHINES_POINTER,
            queue_pools: QUEUE_POINTER,
        },
    };
    (report, secrets)
}

fn secrets(
    machines: &WorkerConfig<MachinesAccess>,
    queue: &WorkerConfig<QueueAccess>,
) -> Vec<String> {
    let mut secrets = Vec::new();
    if let WorkerConfig::Ready(access) = machines {
        secrets.extend(
            access
                .tokens
                .all()
                .into_iter()
                .map(|token| token.expose().to_owned()),
        );
    }
    if let WorkerConfig::Ready(access) = queue {
        secrets.extend(
            access
                .tokens
                .all()
                .into_iter()
                .map(|token| token.expose().to_owned()),
        );
    }
    secrets
}

fn url(endpoint: &Endpoint, path: &str) -> Result<url::Url, String> {
    endpoint.join(path)
}

fn health(reader: &Reader, endpoint: &Endpoint) -> Result<HealthCheck, String> {
    let answer = reader
        .get(url(endpoint, "/v1/health")?, None)
        .map_err(|failure| failure.describe())?;
    Ok(match answer.decode::<HealthReport>() {
        Ok(report) => HealthCheck::Answered {
            http_status: answer.status,
            report,
        },
        Err(_) => HealthCheck::Failed {
            error: answer.success::<serde_json::Value>().err().map_or_else(
                || format!("HTTP {}: not a health report", answer.status),
                |failure| failure.describe(),
            ),
        },
    })
}

fn check_machines(reader: &Reader, config: WorkerConfig<MachinesAccess>) -> MachinesStatus {
    let access = match config {
        WorkerConfig::Ready(access) => access,
        WorkerConfig::Unconfigured { reason, endpoint } => {
            let health = endpoint.as_ref().map(|endpoint| {
                health(reader, endpoint).unwrap_or_else(|error| HealthCheck::Failed { error })
            });
            return MachinesStatus::Unconfigured {
                reason,
                endpoint,
                health,
            };
        }
        WorkerConfig::Invalid { endpoint, error } => {
            let health = endpoint.as_ref().map(|endpoint| {
                health(reader, endpoint).unwrap_or_else(|error| HealthCheck::Failed { error })
            });
            return MachinesStatus::Misconfigured {
                error,
                endpoint,
                health,
            };
        }
    };
    let endpoint = access.endpoint;
    let health = match health(reader, &endpoint) {
        Ok(health) => health,
        Err(error) => return MachinesStatus::Unreachable { endpoint, error },
    };
    let (role, token) = access.tokens.reader();
    let read = |path: &str| -> Result<url::Url, ReadFailure> {
        url(&endpoint, path).map_err(ReadFailure::Decode)
    };
    let classes =
        read("/v1/classes").and_then(|url| reader.get_json::<ClassesReport>(url, Some(token)));
    let runs = classes.as_ref().map_err(Clone::clone).and_then(|_| {
        read("/v1/runs?state=active")
            .and_then(|url| reader.get_json::<RunsReport>(url, Some(token)))
    });
    match (classes, runs) {
        (Ok(classes), Ok(runs)) => {
            let providers = classes
                .classes
                .iter()
                .map(|class| class.provider())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let healthy = health.is_ok();
            let reports = MachinesReports {
                endpoint,
                auth_scope: classes.scope,
                worker_version: classes.version,
                health,
                caps: classes.caps,
                class_count: classes.classes.len(),
                providers,
                active_run_count: runs.runs.len(),
                runs_complete: runs.complete,
                unusable_token: access.tokens.broken().map(ToOwned::to_owned),
            };
            if healthy {
                MachinesStatus::Ready(reports)
            } else {
                MachinesStatus::Degraded(reports)
            }
        }
        (Err(failure), _) | (Ok(_), Err(failure)) => match failure {
            ReadFailure::Unreachable(error) => MachinesStatus::Unreachable { endpoint, error },
            ReadFailure::Refused { .. } => MachinesStatus::AuthFailed {
                endpoint,
                role,
                health,
                error: failure.describe(),
            },
            ReadFailure::Status { .. } | ReadFailure::Decode(_) => MachinesStatus::Failing {
                endpoint,
                role,
                health,
                error: failure.describe(),
            },
        },
    }
}

#[derive(Deserialize)]
struct Readiness {
    ready: bool,
}

fn queue_failure(
    endpoint: Endpoint,
    role: QueueRole,
    route: &str,
    failure: ReadFailure,
) -> QueueStatus {
    let error = format!("{route}: {}", failure.describe());
    match failure {
        ReadFailure::Unreachable(_) => QueueStatus::Unreachable { endpoint, error },
        ReadFailure::Refused { .. } => QueueStatus::AuthFailed {
            endpoint,
            role,
            error,
        },
        ReadFailure::Status { .. } | ReadFailure::Decode(_) => QueueStatus::Failing {
            endpoint,
            role,
            error,
        },
    }
}

fn check_queue(reader: &Reader, config: WorkerConfig<QueueAccess>) -> QueueStatus {
    let access = match config {
        WorkerConfig::Ready(access) => access,
        WorkerConfig::Unconfigured { reason, endpoint } => {
            return QueueStatus::Unconfigured { reason, endpoint };
        }
        WorkerConfig::Invalid { endpoint, error } => {
            return QueueStatus::Misconfigured { error, endpoint };
        }
    };
    let endpoint = access.endpoint;
    let (role, token): (QueueRole, &Token) = match access.tokens.operator() {
        Ok(operator) => (QueueRole::Operator, operator),
        Err(_) => (QueueRole::Admin, access.tokens.reader()),
    };
    let get = |path: &str| -> Result<crate::http::Answer, ReadFailure> {
        let url = url(&endpoint, path).map_err(ReadFailure::Decode)?;
        reader.get(url, Some(token))
    };
    // a gateway without its tokens answers 503 with {"ready": false}
    let ready = match get("/v1/ready").and_then(|answer| match answer.status {
        503 => answer.decode::<Readiness>().or_else(|_| answer.success()),
        _ => answer.success::<Readiness>(),
    }) {
        Ok(readiness) => readiness.ready,
        Err(failure) => return queue_failure(endpoint, role, "GET /v1/ready", failure),
    };
    let unusable_token = access.tokens.broken().map(ToOwned::to_owned);
    if !ready {
        return QueueStatus::NotReady {
            endpoint,
            role,
            unusable_token,
        };
    }
    let profiles = match get("/v1/worker-profiles")
        .and_then(|answer| answer.success::<WorkerProfilePage>())
    {
        Ok(profiles) => profiles,
        Err(failure) => return queue_failure(endpoint, role, "GET /v1/worker-profiles", failure),
    };
    let queues = match role {
        QueueRole::Admin => QueueCount::NotRead {
            queues_note: "queue overviews need the queue operator token",
        },
        QueueRole::Operator => {
            match get("/v1/queue-overviews?limit=100")
                .and_then(|answer| answer.success::<QueueOverviewPage>())
            {
                Ok(page) => QueueCount::Counted {
                    active_queue_count: page
                        .queues
                        .iter()
                        .filter_map(QueueOverview::status)
                        .filter(|status| !status.summary.state.is_terminal())
                        .count(),
                    unreadable_queue_count: page
                        .queues
                        .iter()
                        .filter(|queue| queue.status().is_none())
                        .count(),
                    queues_truncated: page.next_before_queue_id.is_some(),
                },
                Err(failure) => {
                    return queue_failure(endpoint, role, "GET /v1/queue-overviews", failure);
                }
            }
        }
    };
    let reads = QueueReads {
        endpoint,
        role,
        worker_profile_count: profiles.profiles.len(),
        worker_profiles_truncated: profiles.next_after_profile_id.is_some(),
        worker_profiles_note: PROFILES_NOTE,
        queues,
        unusable_token,
    };
    QueueStatus::Ready(reads)
}

fn health_text(health: &HealthCheck) -> String {
    match health {
        HealthCheck::Answered { report, .. } if report.ok => {
            format!("health ok, Worker {}", report.version)
        }
        HealthCheck::Answered {
            http_status,
            report,
        } => format!(
            "health NOT ok (HTTP {http_status}), Worker {}; see GET /v1/health",
            report.version
        ),
        HealthCheck::Failed { error } => format!("health unreadable: {error}"),
    }
}

fn display_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

impl Report for StatusReport {
    fn write_text(&self, out: &mut String) {
        let cli = &self.cli;
        out.push_str(&format!("cloudlease {}\n", cli.version));
        let staleness = match &cli.staleness {
            Staleness::Current { repo_root, .. } => {
                format!("current with the checkout at {}", repo_root.display())
            }
            Staleness::Stale {
                binary_sha,
                head_sha,
                repo_root,
            } => format!(
                "STALE: built from {binary_sha}, but {} is at {head_sha}; reinstall with \
                 `cargo install --locked --path crates/cloudlease-cli`",
                repo_root.display()
            ),
            Staleness::NotInRepo => "not run from a cloudlease checkout".to_owned(),
            Staleness::Unknown { reason } => format!("unknown ({reason})"),
        };
        out.push_str(&format!("  binary: {staleness}\n"));

        let config = &self.config;
        let context = config.context.as_ref().map_or_else(
            || "top-level tables".to_owned(),
            |context| {
                let source = match context.source {
                    crate::config::ContextSource::Flag => "--context",
                    crate::config::ContextSource::Env => "CLOUDLEASE_CONTEXT",
                    crate::config::ContextSource::DefaultContext => "default_context",
                };
                format!("context {} (from {source})", context.name)
            },
        );
        match &config.state {
            ConfigState::Loaded => out.push_str(&format!(
                "config: {} ({context}{})\n",
                config
                    .location
                    .resolved_path
                    .as_ref()
                    .map_or_else(String::new, |path| path.display().to_string()),
                if config.available_contexts.is_empty() {
                    String::new()
                } else {
                    format!("; contexts: {}", config.available_contexts.join(", "))
                }
            )),
            ConfigState::NotFound => out.push_str(&format!(
                "config: none found, so only the environment applies; searched {}\n",
                display_paths(&config.location.searched_paths)
            )),
            ConfigState::Invalid { error } => {
                out.push_str(&format!("config: INVALID: {error}\n"));
            }
        }

        match &self.machines {
            MachinesStatus::Ready(reports) | MachinesStatus::Degraded(reports) => {
                let MachinesReports {
                    endpoint,
                    auth_scope,
                    health,
                    class_count,
                    providers,
                    active_run_count,
                    runs_complete,
                    unusable_token,
                    ..
                } = reports;
                let state = match &self.machines {
                    MachinesStatus::Ready(_) => "ready",
                    _ => "DEGRADED",
                };
                let scope = match auth_scope {
                    AccessScope::Operator => "operator token".to_owned(),
                    AccessScope::Client { app } => format!("client token of app {}", app.as_str()),
                };
                let providers = providers
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                out.push_str(&format!(
                    "machines Worker: {state} at {endpoint} ({scope}; {})\n  {class_count} \
                     classes ({providers}); {active_run_count} active runs{}\n",
                    health_text(health),
                    if *runs_complete {
                        ""
                    } else {
                        " (incomplete: some runs did not answer)"
                    }
                ));
                if let Some(error) = unusable_token {
                    out.push_str(&format!("  warning: unused machines token: {error}\n"));
                }
            }
            MachinesStatus::Unconfigured {
                reason,
                endpoint,
                health,
            } => {
                out.push_str(&format!("machines Worker: not configured: {reason}\n"));
                if let (Some(endpoint), Some(health)) = (endpoint, health) {
                    out.push_str(&format!("  {endpoint}: {}\n", health_text(health)));
                }
            }
            MachinesStatus::Misconfigured {
                error,
                endpoint,
                health,
            } => {
                out.push_str(&format!("machines Worker: misconfigured: {error}\n"));
                if let (Some(endpoint), Some(health)) = (endpoint, health) {
                    out.push_str(&format!("  {endpoint}: {}\n", health_text(health)));
                }
            }
            MachinesStatus::Unreachable { endpoint, error } => {
                out.push_str(&format!(
                    "machines Worker: unreachable at {endpoint}: {error}\n"
                ));
            }
            MachinesStatus::AuthFailed {
                endpoint,
                role,
                health,
                error,
            } => out.push_str(&format!(
                "machines Worker: {endpoint} refused the machines {} token: {error}\n  {}\n",
                role.as_str(),
                health_text(health)
            )),
            MachinesStatus::Failing {
                endpoint,
                health,
                error,
                ..
            } => out.push_str(&format!(
                "machines Worker: {endpoint} answered with an error: {error}\n  {}\n",
                health_text(health)
            )),
        }

        let queue_role = |role: &QueueRole| match role {
            QueueRole::Operator => "operator token",
            QueueRole::Admin => "admin token",
        };
        match &self.queue {
            QueueStatus::Ready(reads) => {
                let QueueReads {
                    endpoint,
                    role,
                    worker_profile_count,
                    worker_profiles_truncated,
                    queues,
                    unusable_token,
                    ..
                } = reads;

                let queues = match queues {
                    QueueCount::Counted {
                        active_queue_count,
                        unreadable_queue_count,
                        queues_truncated,
                    } => format!(
                        "{active_queue_count}{} active queues{}",
                        if *queues_truncated { "+" } else { "" },
                        if *unreadable_queue_count > 0 {
                            format!(", {unreadable_queue_count} unreadable")
                        } else {
                            String::new()
                        }
                    ),
                    QueueCount::NotRead { queues_note } => queues_note.to_string(),
                };
                out.push_str(&format!(
                    "queue Worker: ready at {endpoint} ({})\n  {worker_profile_count}{} worker \
                     profiles (Vast.ai/Modal managed pools); {queues}\n",
                    queue_role(role),
                    if *worker_profiles_truncated { "+" } else { "" }
                ));
                if let Some(error) = unusable_token {
                    out.push_str(&format!("  warning: unused queue token: {error}\n"));
                }
            }
            QueueStatus::NotReady {
                endpoint,
                role,
                unusable_token,
            } => {
                out.push_str(&format!(
                    "queue Worker: NOT ready at {endpoint} ({}): GET /v1/ready says the gateway \
                     lacks a setting\n",
                    queue_role(role)
                ));
                if let Some(error) = unusable_token {
                    out.push_str(&format!("  warning: unused queue token: {error}\n"));
                }
            }
            QueueStatus::Unconfigured { reason, .. } => {
                out.push_str(&format!("queue Worker: not configured: {reason}\n"));
            }
            QueueStatus::Misconfigured { error, .. } => {
                out.push_str(&format!("queue Worker: misconfigured: {error}\n"));
            }
            QueueStatus::Unreachable { endpoint, error } => {
                out.push_str(&format!(
                    "queue Worker: unreachable at {endpoint}: {error}\n"
                ));
            }
            QueueStatus::AuthFailed {
                endpoint,
                role,
                error,
            } => out.push_str(&format!(
                "queue Worker: {endpoint} refused the queue {}: {error}\n",
                queue_role(role)
            )),
            QueueStatus::Failing {
                endpoint, error, ..
            } => out.push_str(&format!(
                "queue Worker: {endpoint} answered with an error: {error}\n"
            )),
        }

        out.push_str(&format!(
            "\nMachines: {MACHINES_POINTER}.\nQueue pools: {QUEUE_POINTER}.\n"
        ));
    }
}
