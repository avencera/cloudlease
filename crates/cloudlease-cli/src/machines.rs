//! `cloudlease machines`: read-only views of the machines Worker (`apps/machines`), which
//! rents temporary cloud machines to client apps such as homebased
//!
//! Renting goes through `homebased pool`; these commands only show what the Worker holds:
//! the classes a token may rent, the runs it can see and, for the operator, accrued spend

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Args as ClapArgs, Subcommand};
use cloudlease_core::time::UnixMillis;
use cloudlease_machines::{
    catalog::{LocalStorage, Range},
    inspect::{
        AccessScope, CapsView, ClassSpecs, ClassView, ClassesReport, GcpProvisioningView,
        RunFilter, RunSummary, RunsReport,
    },
    money::Dollars,
    provider::ProviderName,
    spend::{ProviderSpend, RunSpend, SpendReport, UnansweredRun},
    time::Timestamp,
};
use serde::Serialize;

use crate::{
    CliError,
    config::{Absent, Endpoint, MachinesAccess, MachinesRole, WorkerConfig},
    http::{ReadFailure, Reader},
    report::{Report, table},
};

const RENT_HINT: &str = "Rent temporary cloud machines with `homebased pool`; Vast.ai and Modal \
                         queue pools are under `cloudlease queue pools` and `cloudlease queue \
                         profiles`.";

/// The machines Worker's read-only views
#[derive(Clone, Debug, Subcommand)]
pub enum MachinesCommand {
    /// List the machine classes the token may rent: price, limits and specs
    Classes(ClassesArgs),
    /// List runs: active runs by default, or every run since a time with --all
    Runs(RunsArgs),
    /// Show accrued spend per provider and run; needs the machines operator token
    Spend(SpendArgs),
}

/// Arguments for `cloudlease machines classes`
#[derive(Clone, Debug, ClapArgs)]
pub struct ClassesArgs {
    /// Only classes of this provider: digitalocean, phoenixnap, latitude, aws or gcp
    #[arg(long, value_name = "PROVIDER", value_parser = parse_provider)]
    pub provider: Option<ProviderName>,
}

/// Arguments for `cloudlease machines runs`
#[derive(Clone, Debug, ClapArgs)]
pub struct RunsArgs {
    /// List released runs too, not only active ones
    #[arg(long)]
    pub all: bool,
    /// With --all, the start of the window: an RFC 3339 time or a duration ago such as 24h
    /// or 7d (default 24h)
    #[arg(long, value_name = "TIME", value_parser = parse_since)]
    pub since: Option<Since>,
}

/// Arguments for `cloudlease machines spend`
#[derive(Clone, Debug, ClapArgs)]
pub struct SpendArgs {
    /// The start of the window: an RFC 3339 time or a duration ago such as 24h or 7d
    /// (default 24h)
    #[arg(long, value_name = "TIME", value_parser = parse_since)]
    pub since: Option<Since>,
}

/// The start of a window, as typed
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Since {
    /// An RFC 3339 time
    At(Timestamp),
    /// A duration before now
    Ago(Duration),
}

impl Since {
    const DEFAULT: Self = Self::Ago(Duration::from_secs(24 * 60 * 60));

    pub(crate) fn resolve(self, now: UnixMillis) -> Timestamp {
        match self {
            Self::At(time) => time,
            Self::Ago(duration) => {
                let back = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
                Timestamp(
                    UnixMillis::new(now.as_millis().saturating_sub(back))
                        .unwrap_or(UnixMillis::EPOCH),
                )
            }
        }
    }
}

pub(crate) fn parse_since(raw: &str) -> Result<Since, String> {
    if let Ok(time) = Timestamp::parse(raw) {
        return Ok(Since::At(time));
    }
    let split = raw
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(raw.len());
    let (digits, unit) = raw.split_at(split);
    let seconds = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        "w" => 7 * 24 * 60 * 60,
        _ => 0,
    };
    let count = crate::env::positive(digits).map(|count| count.get());
    match count.and_then(|count| count.checked_mul(seconds)) {
        Some(total) if seconds > 0 => Ok(Since::Ago(Duration::from_secs(total))),
        _ => Err(format!(
            "{raw:?} is neither an RFC 3339 time (2026-12-07T15:00:00Z) nor a duration such as \
             90m, 24h or 7d"
        )),
    }
}

pub(crate) fn parse_provider(raw: &str) -> Result<ProviderName, String> {
    match raw {
        "digitalocean" => Ok(ProviderName::DigitalOcean),
        "phoenixnap" => Ok(ProviderName::PhoenixNap),
        "latitude" => Ok(ProviderName::Latitude),
        "aws" => Ok(ProviderName::Aws),
        "gcp" => Ok(ProviderName::Gcp),
        _ => Err("provider must be digitalocean, phoenixnap, latitude, aws or gcp".to_owned()),
    }
}

/// The current time, for windows typed as durations
pub(crate) fn now() -> Result<UnixMillis, CliError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .and_then(UnixMillis::new)
        .ok_or_else(|| CliError::internal("system clock is before the Unix epoch"))
}

/// A machines command's result
pub(crate) enum MachinesOutput {
    /// `machines classes`
    Classes(ClassesOutput),
    /// `machines runs`
    Runs(RunsOutput),
    /// `machines spend`
    Spend(SpendOutput),
    /// `report history` and `report sizing`
    Saved(crate::usage::Saved),
    /// `report github`
    GithubMetrics(Box<crate::github_metrics::GithubMetricsOutput>),
}

/// Takes the machines Worker settings, or the usage error that says what to set
pub(crate) fn require(config: WorkerConfig<MachinesAccess>) -> Result<MachinesAccess, CliError> {
    match config {
        WorkerConfig::Ready(access) => Ok(access),
        WorkerConfig::Unconfigured { reason, .. } => Err(CliError::usage(reason)),
        WorkerConfig::Invalid { error, .. } => Err(CliError::usage(error)),
    }
}

pub(crate) fn read_classes(
    reader: &Reader,
    access: &MachinesAccess,
) -> Result<ClassesReport, CliError> {
    let endpoint = &access.endpoint;
    let (role, token) = access.tokens.reader();
    reader
        .get_json(url(endpoint, "/v1/classes")?, Some(token))
        .map_err(|failure| read_error(endpoint, "/v1/classes", role, &failure))
}
pub(crate) fn read_runs(
    reader: &Reader,
    access: &MachinesAccess,
    filter: RunFilter,
) -> Result<RunsReport, CliError> {
    let endpoint = &access.endpoint;
    let (role, token) = access.tokens.reader();
    let path = match filter {
        RunFilter::Active => "/v1/runs?state=active".to_owned(),
        RunFilter::All { since } => format!("/v1/runs?state=all&since={}", since.to_rfc3339()),
    };
    reader
        .get_json(url(endpoint, &path)?, Some(token))
        .map_err(|failure| read_error(endpoint, "/v1/runs", role, &failure))
}

/// Runs one machines command
pub(crate) fn run(
    command: &MachinesCommand,
    access: &MachinesAccess,
    now: UnixMillis,
) -> Result<MachinesOutput, CliError> {
    let reader = Reader::new().map_err(CliError::internal)?;
    let endpoint = &access.endpoint;
    match command {
        MachinesCommand::Classes(args) => {
            let report = read_classes(&reader, access)?;
            Ok(MachinesOutput::Classes(ClassesOutput::new(
                endpoint.clone(),
                args.provider,
                report,
            )))
        }
        MachinesCommand::Runs(args) => {
            let filter = match (args.all, args.since) {
                (false, Some(_)) => {
                    return Err(CliError::usage(
                        "--since needs --all: active runs are listed as of now, while --all \
                         lists every run since a time",
                    ));
                }
                (false, None) => RunFilter::Active,
                (true, since) => {
                    let since = since.unwrap_or(Since::DEFAULT).resolve(now);
                    RunFilter::All { since }
                }
            };
            let report = read_runs(&reader, access, filter)?;
            Ok(MachinesOutput::Runs(RunsOutput::new(
                endpoint.clone(),
                report,
            )))
        }
        MachinesCommand::Spend(args) => {
            let token = match access.tokens.operator() {
                Ok(token) => token,
                Err(Absent::Broken(error)) => return Err(CliError::usage(error.clone())),
                Err(Absent::Unset) => {
                    return Err(CliError::usage(format!(
                        "`cloudlease machines spend` reads GET /v1/spend on {endpoint}, which needs \
                     the machines operator token, and only a client token is configured: set \
                     CLOUDLEASE_MACHINES_OPERATOR_TOKEN or operator_token_file under \
                     [machines]. A client token can still list classes and its own runs \
                     (`cloudlease machines runs --all` shows each run's accrued spend)"
                    )));
                }
            };
            let since = args.since.unwrap_or(Since::DEFAULT).resolve(now);
            let path = format!("/v1/spend?since={}", since.to_rfc3339());
            let report: SpendReport = reader
                .get_json(url(endpoint, &path)?, Some(token))
                .map_err(|failure| {
                    read_error(endpoint, "/v1/spend", MachinesRole::Operator, &failure)
                })?;
            Ok(MachinesOutput::Spend(SpendOutput::new(
                endpoint.clone(),
                report,
            )))
        }
    }
}

fn url(endpoint: &Endpoint, path: &str) -> Result<url::Url, CliError> {
    endpoint.join(path).map_err(CliError::internal)
}

/// Turns a failed read into the CLI error class it belongs to
pub(crate) fn read_error(
    endpoint: &Endpoint,
    route: &str,
    role: MachinesRole,
    failure: &ReadFailure,
) -> CliError {
    let detail = failure.describe();
    match failure {
        ReadFailure::Unreachable(_) => CliError::Unavailable {
            message: format!("machines Worker {endpoint} did not answer {route}: {detail}"),
        },
        ReadFailure::Refused { .. } => CliError::Authentication {
            message: format!(
                "machines Worker {endpoint} refused the machines {} token on {route}: {detail}",
                role.as_str()
            ),
        },
        ReadFailure::Status { status: 404, .. } => CliError::NotFound {
            message: format!(
                "machines Worker {endpoint} has no {route} ({detail}); it may predate this \
                 CLI, see `cloudlease status`"
            ),
        },
        ReadFailure::Status { status: 400, .. } => CliError::Usage {
            message: format!("machines Worker {endpoint} refused {route}: {detail}"),
        },
        ReadFailure::Status { status, .. } if *status >= 500 => CliError::Unavailable {
            message: format!("machines Worker {endpoint} failed {route}: {detail}"),
        },
        ReadFailure::Status { .. } | ReadFailure::Decode(_) => CliError::Internal {
            message: format!("machines Worker {endpoint} answered {route} unexpectedly: {detail}"),
        },
    }
}

/// Formats an exact dollar amount with at least two and at most four decimals
/// Shows an AWS Spot run's actual cost, or `-` where it is unknown or the provider is not AWS
fn actual(amount: Option<Dollars>) -> String {
    amount.map_or_else(|| "-".to_owned(), usd)
}

pub(crate) fn usd(amount: Dollars) -> String {
    let micros = amount.0.micros();
    let whole = micros / 1_000_000;
    let fraction = format!("{:06}", micros % 1_000_000);
    let trimmed = fraction.trim_end_matches('0');
    let shown = if trimmed.len() <= 2 {
        &fraction[..2]
    } else {
        &fraction[..trimmed.len().min(4)]
    };
    format!("${whole}.{shown}")
}

fn range(range: Range) -> String {
    match range.max() {
        Some(max) if max == range.min() => max.to_string(),
        Some(max) => format!("{}-{max}", range.min()),
        None => format!("{}+", range.min()),
    }
}

/// One line describing what a class rents
pub(crate) fn specs(specs: &ClassSpecs) -> String {
    match specs {
        ClassSpecs::DigitalOcean(specs) => {
            format!("{} in {} ({})", specs.size, specs.region, specs.image)
        }
        ClassSpecs::PhoenixNap(specs) => format!(
            "{} in {} ({})",
            specs.server_type,
            specs.locations.join("/"),
            specs.os
        ),
        ClassSpecs::Latitude(specs) => format!(
            "{} in {} ({})",
            specs.plan,
            specs.sites.join("/"),
            specs.operating_system
        ),
        ClassSpecs::Aws(specs) => {
            let architectures = specs
                .architectures
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("/");
            let storage = match specs.local_storage {
                LocalStorage::Excluded => "no instance store".to_owned(),
                LocalStorage::Any => "any instance store".to_owned(),
                LocalStorage::Required { min_total_gb } => format!("{min_total_gb}+ GB NVMe"),
            };
            format!(
                "{} vCPU, {} GiB, {architectures}, {storage}, spot <= ${}/h in {}",
                range(specs.vcpus),
                range(specs.memory_gib),
                specs.spot_max_price_usd,
                specs.region
            )
        }
        ClassSpecs::Gcp(specs) => {
            let model = match specs.provisioning {
                GcpProvisioningView::Spot => "spot".to_owned(),
                GcpProvisioningView::OnDemand => "on_demand".to_owned(),
                GcpProvisioningView::FlexStart => match specs.flex_queue_secs {
                    Some(secs) if secs > 0 => format!("flex_start, queue {secs}s"),
                    _ => "flex_start".to_owned(),
                },
            };
            let gpu = specs
                .accelerator
                .as_ref()
                .map(|acc| format!(" + {}x {}", acc.count, acc.accelerator_type))
                .unwrap_or_default();
            let ssd = if specs.local_ssd_count > 0 {
                format!(", {}x local SSD", specs.local_ssd_count)
            } else {
                String::new()
            };
            format!(
                "{}{gpu} ({model}{ssd}) in {}",
                specs.machine_type,
                specs.zones.join("/")
            )
        }
    }
}

fn scope_text(scope: &AccessScope) -> String {
    match scope {
        AccessScope::Operator => "operator token: every app".to_owned(),
        AccessScope::Client { app } => format!("client token of app {}", app.as_str()),
    }
}

fn caps_text(caps: &CapsView) -> String {
    format!(
        "caps: ${}.{:02}/h across all machines, {} per run, runs up to {}h, up to {} machines \
         per run, lease heartbeat {}s",
        caps.hourly_spend_cap_cents / 100,
        caps.hourly_spend_cap_cents % 100,
        usd(caps.run_spend_cap_usd),
        caps.max_run_hours,
        caps.max_machines_per_run,
        caps.heartbeat_ttl_secs
    )
}

/// What a listing covers, for programs reading `--json`
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(crate) enum Listing {
    /// `machines classes`
    #[serde(rename = "machines_classes")]
    Classes,
    /// `machines runs`
    #[serde(rename = "machines_runs")]
    Runs,
    /// `machines spend`
    #[serde(rename = "machines_spend")]
    Spend,
}

impl Listing {
    const fn description(self) -> &'static str {
        match self {
            Self::Classes => {
                "machine classes the machines Worker rents through `homebased pool`, as \
                 MACHINES_CONFIG defines them, limited to what this token may use"
            }
            Self::Runs => {
                "runs on the machines Worker: temporary cloud machines rented through \
                 `homebased pool`, limited to what this token may see"
            }
            Self::Spend => {
                "accrued spend of machines Worker runs that may have had a machine in the window"
            }
        }
    }
}

/// `cloudlease machines classes`
#[derive(Debug, Serialize)]
pub(crate) struct ClassesOutput {
    scope: Listing,
    scope_description: &'static str,
    endpoint: Endpoint,
    provider_filter: Option<ProviderName>,
    auth_scope: AccessScope,
    version: String,
    api_base: String,
    caps: CapsView,
    classes: Vec<ClassView>,
}

impl ClassesOutput {
    fn new(endpoint: Endpoint, provider: Option<ProviderName>, report: ClassesReport) -> Self {
        let ClassesReport {
            version,
            api_base,
            scope,
            caps,
            classes,
        } = report;
        Self {
            scope: Listing::Classes,
            scope_description: Listing::Classes.description(),
            endpoint,
            provider_filter: provider,
            auth_scope: scope,
            version,
            api_base,
            caps,
            classes: classes
                .into_iter()
                .filter(|class| provider.is_none_or(|provider| class.provider() == provider))
                .collect(),
        }
    }
}

impl Report for ClassesOutput {
    fn write_text(&self, out: &mut String) {
        let filter = self
            .provider_filter
            .map(|provider| format!(" from provider {provider}"))
            .unwrap_or_default();
        if self.classes.is_empty() {
            out.push_str(&format!(
                "No machine classes{filter} on machines Worker {} for the {}. Classes come from \
                 MACHINES_CONFIG on that Worker. {RENT_HINT}\n",
                self.endpoint,
                scope_text(&self.auth_scope)
            ));
            return;
        }
        out.push_str(&format!(
            "Machine classes{filter} on machines Worker {} (version {}; {})\n{}\n\n",
            self.endpoint,
            self.version,
            scope_text(&self.auth_scope),
            caps_text(&self.caps)
        ));
        let operator = self.auth_scope == AccessScope::Operator;
        let mut header = [
            "CLASS",
            "PROVIDER",
            "PRICE/H",
            "MAX_H",
            "RAISED_CAP",
            "SPECS",
        ]
        .map(ToOwned::to_owned)
        .to_vec();
        if operator {
            header.push("APPS".to_owned());
        }
        let mut rows = vec![header];
        for class in &self.classes {
            let mut row = vec![
                class.name.as_str().to_owned(),
                class.provider().to_string(),
                usd(class.price_per_hour_usd),
                class.max_hours.to_string(),
                if class.needs_raised_cap { "yes" } else { "no" }.to_owned(),
                specs(&class.specs),
            ];
            if operator {
                let apps = class
                    .apps
                    .iter()
                    .map(|app| app.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                row.push(if apps.is_empty() {
                    "-".to_owned()
                } else {
                    apps
                });
            }
            rows.push(row);
        }
        table(out, &rows);
        out.push_str(
            "\nRent one with `homebased pool`; `cloudlease machines runs` lists live runs.\n",
        );
    }
}

/// `cloudlease machines runs`
#[derive(Debug, Serialize)]
pub(crate) struct RunsOutput {
    scope: Listing,
    scope_description: &'static str,
    endpoint: Endpoint,
    auth_scope: AccessScope,
    version: String,
    filter: RunFilter,
    as_of: Timestamp,
    complete: bool,
    runs: Vec<RunSummary>,
    unanswered: Vec<UnansweredRun>,
}

impl RunsOutput {
    fn new(endpoint: Endpoint, report: RunsReport) -> Self {
        let RunsReport {
            version,
            scope,
            filter,
            as_of,
            complete,
            runs,
            unanswered,
        } = report;
        Self {
            scope: Listing::Runs,
            scope_description: Listing::Runs.description(),
            endpoint,
            auth_scope: scope,
            version,
            filter,
            as_of,
            complete,
            runs,
            unanswered,
        }
    }

    fn filter_text(&self) -> String {
        match self.filter {
            RunFilter::Active => "active runs".to_owned(),
            RunFilter::All { since } => format!("all runs since {}", since.to_rfc3339()),
        }
    }
}

pub(crate) fn write_unanswered(out: &mut String, complete: bool, unanswered: &[UnansweredRun]) {
    if complete {
        return;
    }
    out.push_str(&format!(
        "\nwarning: incomplete: {} run(s) did not answer, so the list and totals leave them out:\n",
        unanswered.len()
    ));
    for run in unanswered {
        out.push_str(&format!(
            "  {} app={} name={} class={} provider={} created={}: {}\n",
            run.run_id,
            run.app.as_str(),
            run.name.as_str(),
            run.class.as_str(),
            run.provider,
            run.created_at.to_rfc3339(),
            run.error
        ));
    }
}

impl Report for RunsOutput {
    fn write_text(&self, out: &mut String) {
        if self.runs.is_empty() {
            out.push_str(&format!(
                "No {} on machines Worker {} for the {} (as of {}). {RENT_HINT}\n",
                self.filter_text(),
                self.endpoint,
                scope_text(&self.auth_scope),
                self.as_of.to_rfc3339()
            ));
            write_unanswered(out, self.complete, &self.unanswered);
            return;
        }
        out.push_str(&format!(
            "{} on machines Worker {} (version {}; {}; as of {})\n\n",
            capitalize(&self.filter_text()),
            self.endpoint,
            self.version,
            scope_text(&self.auth_scope),
            self.as_of.to_rfc3339()
        ));
        let mut rows = vec![
            [
                "RUN", "APP", "NAME", "CLASS", "STATE", "MACHINES", "ACCRUED", "ACTUAL", "PER_H",
                "CREATED", "DEADLINE",
            ]
            .map(ToOwned::to_owned)
            .to_vec(),
        ];
        for run in &self.runs {
            let spend = &run.spend;
            rows.push(vec![
                spend.run_id.to_string(),
                spend.app.as_str().to_owned(),
                spend.name.as_str().to_owned(),
                spend.class.as_str().to_owned(),
                run_state(spend),
                format!("{}/{}", run.live_machines, run.max_machines),
                usd(spend.accrued_usd),
                actual(spend.actual_accrued_usd),
                usd(spend.per_hour_usd),
                spend.created_at.to_rfc3339(),
                run.deadline_at.to_rfc3339(),
            ]);
        }
        table(out, &rows);
        let mut checks = vec![
            [
                "LEASE", "RECORDED", "SAMPLES", "CPUS", "AVG", "P90", "PEAK", "RAM_GiB",
            ]
            .map(ToOwned::to_owned)
            .to_vec(),
        ];
        for check in self.runs.iter().flat_map(|run| run.cpu_checks.checks()) {
            let reading = check.window.reading();
            let cpus = |milli| format!("{:.1}", f64::from(milli) / 1000.0);
            checks.push(vec![
                check.lease_id.to_string(),
                check.recorded_at.to_rfc3339(),
                reading.samples.to_string(),
                reading.logical_cpus.to_string(),
                cpus(reading.average_millicpus),
                cpus(reading.p90_millicpus),
                cpus(reading.peak_millicpus),
                reading.peak_memory_mib.map_or_else(
                    || "-".to_owned(),
                    |mib| format!("{:.1}", f64::from(mib) / 1024.0),
                ),
            ]);
        }
        if checks.len() > 1 {
            out.push_str("\nSaved host CPU checks (busy logical CPUs and peak RAM)\n");
            table(out, &checks);
        }
        write_unanswered(out, self.complete, &self.unanswered);
    }
}

fn run_state(spend: &RunSpend) -> String {
    serde_json::to_value(spend.state)
        .ok()
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| "?".to_owned())
}

fn capitalize(text: &str) -> String {
    let mut characters = text.chars();
    characters
        .next()
        .map(|first| first.to_uppercase().chain(characters).collect())
        .unwrap_or_default()
}

/// `cloudlease machines spend`
#[derive(Debug, Serialize)]
pub(crate) struct SpendOutput {
    scope: Listing,
    scope_description: &'static str,
    endpoint: Endpoint,
    auth_scope: AccessScope,
    since: Timestamp,
    until: Timestamp,
    complete: bool,
    providers: Vec<ProviderSpend>,
    runs: Vec<RunSpend>,
    unanswered: Vec<UnansweredRun>,
}

impl SpendOutput {
    fn new(endpoint: Endpoint, report: SpendReport) -> Self {
        let SpendReport {
            since,
            until,
            complete,
            providers,
            runs,
            unanswered,
        } = report;
        Self {
            scope: Listing::Spend,
            scope_description: Listing::Spend.description(),
            endpoint,
            auth_scope: AccessScope::Operator,
            since,
            until,
            complete,
            providers,
            runs,
            unanswered,
        }
    }
}

impl Report for SpendOutput {
    fn write_text(&self, out: &mut String) {
        let window = format!("{} to {}", self.since.to_rfc3339(), self.until.to_rfc3339());
        if self.runs.is_empty() && self.providers.is_empty() {
            out.push_str(&format!(
                "No machine spend on machines Worker {} from {window}: no run had a machine in \
                 the window. {RENT_HINT}\n",
                self.endpoint
            ));
            write_unanswered(out, self.complete, &self.unanswered);
            return;
        }
        out.push_str(&format!(
            "Machine spend on machines Worker {} from {window}\n\n",
            self.endpoint
        ));
        let mut rows = vec![
            [
                "PROVIDER",
                "ACCRUED",
                "ACTUAL",
                "PER_H",
                "RUNS",
                "UNANSWERED",
                "COMPLETE",
            ]
            .map(ToOwned::to_owned)
            .to_vec(),
        ];
        for provider in &self.providers {
            rows.push(vec![
                provider.provider.to_string(),
                usd(provider.accrued_usd),
                actual(provider.actual_accrued_usd),
                usd(provider.per_hour_usd),
                provider.runs.to_string(),
                provider.unanswered.to_string(),
                if provider.complete { "yes" } else { "no" }.to_owned(),
            ]);
        }
        table(out, &rows);
        if !self.runs.is_empty() {
            out.push('\n');
            let mut rows = vec![
                [
                    "RUN", "APP", "NAME", "CLASS", "PROVIDER", "STATE", "ACCRUED", "ACTUAL",
                    "PER_H", "CREATED", "ENDED",
                ]
                .map(ToOwned::to_owned)
                .to_vec(),
            ];
            for run in &self.runs {
                rows.push(vec![
                    run.run_id.to_string(),
                    run.app.as_str().to_owned(),
                    run.name.as_str().to_owned(),
                    run.class.as_str().to_owned(),
                    run.provider.to_string(),
                    run_state(run),
                    usd(run.accrued_usd),
                    actual(run.actual_accrued_usd),
                    usd(run.per_hour_usd),
                    run.created_at.to_rfc3339(),
                    run.ended_at
                        .map_or_else(|| "-".to_owned(), Timestamp::to_rfc3339),
                ]);
            }
            table(out, &rows);
        }
        write_unanswered(out, self.complete, &self.unanswered);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cloudlease_core::time::UnixMillis;
    use cloudlease_machines::{
        money::{Dollars, MicroUsd},
        time::Timestamp,
    };

    use super::{Since, parse_since, usd};

    #[test]
    fn since_takes_rfc3339_or_a_duration_ago() {
        assert_eq!(
            parse_since("2026-12-07T15:00:00Z"),
            Ok(Since::At(Timestamp::parse("2026-12-07T15:00:00Z").unwrap()))
        );
        assert_eq!(
            parse_since("24h"),
            Ok(Since::Ago(Duration::from_secs(86_400)))
        );
        assert_eq!(
            parse_since("7d"),
            Ok(Since::Ago(Duration::from_secs(7 * 86_400)))
        );
        assert_eq!(
            parse_since("90m"),
            Ok(Since::Ago(Duration::from_secs(5400)))
        );
        for bad in ["", "h", "0h", "24", "24x", "-1h", "yesterday"] {
            assert!(parse_since(bad).is_err(), "{bad:?}");
        }
        let now = UnixMillis::new(1_795_572_000_000).unwrap();
        assert_eq!(
            Since::Ago(Duration::from_secs(3600))
                .resolve(now)
                .to_rfc3339(),
            "2026-11-25T01:00:00Z"
        );
    }

    #[test]
    fn dollars_show_cents_or_up_to_four_decimals() {
        let dollars = |text: &str| Dollars(MicroUsd::parse_dollars(text).unwrap());
        assert_eq!(usd(dollars("5")), "$5.00");
        assert_eq!(usd(dollars("1.25")), "$1.25");
        assert_eq!(usd(dollars("0.0179")), "$0.0179");
        assert_eq!(usd(dollars("0.017912")), "$0.0179");
        assert_eq!(usd(dollars("0.5")), "$0.50");
    }

    #[test]
    fn spend_shows_actual_cost_beside_the_ceiling_and_a_dash_where_unknown() {
        use cloudlease_machines::{
            ids::{AppName, ClassName, RequestId, RunId, RunName},
            provider::ProviderName,
            spend::{ProviderSpend, RunSpend, SpendReport},
            wire::RunState,
        };

        use super::SpendOutput;
        use crate::{config::Endpoint, report::Report};

        let dollars = |text: &str| Dollars(MicroUsd::parse_dollars(text).unwrap());
        let at = |millis: u64| Timestamp(UnixMillis::new(millis).unwrap());
        let app = AppName::parse("homebased").unwrap();
        let run = |request: &str, provider, actual: Option<&str>| RunSpend {
            run_id: RunId::derive(&app, RequestId::parse(request).unwrap()),
            app: app.clone(),
            name: RunName::parse("pool").unwrap(),
            class: ClassName::parse("small").unwrap(),
            provider,
            state: RunState::Released,
            created_at: at(1_795_572_000_000),
            ended_at: Some(at(1_795_575_600_000)),
            accrued_usd: dollars("1.5"),
            per_hour_usd: dollars("0"),
            actual_accrued_usd: actual.map(dollars),
            actual_per_hour_usd: actual.map(|_| dollars("0")),
        };
        let provider = |provider, actual: Option<&str>| ProviderSpend {
            provider,
            accrued_usd: dollars("1.5"),
            per_hour_usd: dollars("0"),
            actual_accrued_usd: actual.map(dollars),
            actual_per_hour_usd: actual.map(|_| dollars("0")),
            runs: 1,
            unanswered: 0,
            complete: true,
        };
        let report = SpendReport {
            since: at(1_795_500_000_000),
            until: at(1_795_580_000_000),
            complete: true,
            providers: vec![
                provider(ProviderName::DigitalOcean, None),
                provider(ProviderName::Aws, Some("0.4123")),
            ],
            runs: vec![
                run(
                    "0193a2b4-1c2d-7e3f-8a9b-0c1d2e3f4a5b",
                    ProviderName::Aws,
                    Some("0.4123"),
                ),
                run(
                    "0193a2b4-1c2d-7e3f-8a9b-0c1d2e3f4a5c",
                    ProviderName::DigitalOcean,
                    None,
                ),
            ],
            unanswered: Vec::new(),
        };
        let output = SpendOutput::new(Endpoint::parse("https://machines.example").unwrap(), report);

        let mut text = String::new();
        output.write_text(&mut text);
        let lines: Vec<_> = text.lines().collect();
        let header = |name: &str| {
            lines
                .iter()
                .position(|line| line.starts_with(name))
                .unwrap()
        };
        let providers = header("PROVIDER");
        assert!(lines[providers].contains("ACCRUED  ACTUAL"), "{text}");
        assert!(lines[providers + 1].starts_with("digitalocean"), "{text}");
        assert!(lines[providers + 1].contains("$1.50    -"), "{text}");
        assert!(lines[providers + 2].contains("$1.50    $0.4123"), "{text}");
        let runs = header("RUN");
        assert!(lines[runs].contains("ACCRUED  ACTUAL"), "{text}");
        assert!(lines[runs + 1].contains("$1.50    $0.4123"), "{text}");
        assert!(lines[runs + 2].contains("$1.50    -"), "{text}");

        let json = serde_json::to_value(&output).unwrap();
        assert_eq!(json["providers"][1]["actual_accrued_usd"], "0.412300");
        assert!(json["providers"][0].get("actual_accrued_usd").is_none());
    }

    #[test]
    fn gcp_provider_and_specs_format_clearly() {
        use cloudlease_machines::{
            inspect::{ClassSpecs, GcpAcceleratorView, GcpProvisioningView, GcpSpecs},
            provider::ProviderName,
        };

        use super::{parse_provider, specs};

        assert_eq!(parse_provider("gcp"), Ok(ProviderName::Gcp));

        let spot = ClassSpecs::Gcp(GcpSpecs {
            project: "cl-proj".to_owned(),
            machine_type: "g2-standard-4".to_owned(),
            zones: vec!["us-central1-a".to_owned(), "us-east1-b".to_owned()],
            provisioning: GcpProvisioningView::Spot,
            flex_queue_secs: None,
            accelerator: None,
            image: "projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64".to_owned(),
            boot_disk_gib: 100,
            boot_disk_type: "pd-balanced".to_owned(),
            local_ssd_count: 1,
            gvnic: true,
        });
        assert_eq!(
            specs(&spot),
            "g2-standard-4 (spot, 1x local SSD) in us-central1-a/us-east1-b"
        );

        let flex = ClassSpecs::Gcp(GcpSpecs {
            project: "cl-proj".to_owned(),
            machine_type: "n1-standard-8".to_owned(),
            zones: vec!["us-central1-a".to_owned()],
            provisioning: GcpProvisioningView::FlexStart,
            flex_queue_secs: Some(600),
            accelerator: Some(GcpAcceleratorView {
                accelerator_type: "nvidia-tesla-t4".to_owned(),
                count: 1,
            }),
            image: "projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64".to_owned(),
            boot_disk_gib: 100,
            boot_disk_type: "hyperdisk-balanced".to_owned(),
            local_ssd_count: 0,
            gvnic: false,
        });
        assert_eq!(
            specs(&flex),
            "n1-standard-8 + 1x nvidia-tesla-t4 (flex_start, queue 600s) in us-central1-a"
        );
    }
}
