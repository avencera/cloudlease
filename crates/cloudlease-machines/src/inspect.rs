//! Read-only inspection reports: the classes a caller may use and the runs it can see
//!
//! `GET /v1/classes` answers a [`ClassesReport`] and `GET /v1/runs` a [`RunsReport`]. Both
//! take the operator token or a client token, and the caller's [`AccessScope`] bounds what
//! each report holds: the operator sees every class and every run, a client only the classes
//! its app may use and its app's own runs. The reports apply the scope themselves, so a
//! caller that hands them more than the scope allows still answers only what it may see.
//!
//! Each report carries the Worker's build version, so a client can tell which code answered.

use std::time::Duration;

use cloudlease_core::time::UnixMillis;
use cloudlease_provider::{
    aws::{Architecture, Gp3Performance},
    gcp::GcpProvisioningModel,
};
use serde::{Deserialize, Serialize};

use crate::{
    catalog::{LocalStorage, Range},
    config::{MachineClass, MachinesConfig, ProviderClass},
    cpu::CpuHistory,
    ids::{AppName, ClassName, RunId},
    money::Dollars,
    provider::ProviderName,
    run::{MachineEntry, RunRecord},
    spend::{IndexEntry, RunAnswer, RunSpend, SpendWindow, UnansweredRun, run_spend_within},
    time::Timestamp,
    wire::{ReleaseReason, RunState},
};

/// How far back `GET /v1/runs?state=all` looks when the request names no `since`
pub const DEFAULT_ALL_RUNS_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// Whose view a report answers
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum AccessScope {
    /// The operator token: every class and every run
    Operator,
    /// A client token: the classes its app may use and its app's own runs
    Client {
        /// The app the token belongs to
        app: AppName,
    },
}

impl AccessScope {
    /// Reports whether the scope may see a run of `app`
    #[must_use]
    pub fn sees_app(&self, app: &AppName) -> bool {
        match self {
            Self::Operator => true,
            Self::Client { app: own } => own == app,
        }
    }
}

/// The caps every run and class is held to
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CapsView {
    /// The configured `HOURLY_SPEND_CAP_CENTS`, the most every machine together may cost per
    /// hour; the gate's override may hold it lower
    pub hourly_spend_cap_cents: u16,
    /// The most one run may spend unless it asks for less
    pub run_spend_cap_usd: Dollars,
    /// The latest run deadline, in hours from the run's creation
    pub max_run_hours: u64,
    /// The largest `max_machines` a run may ask for
    pub max_machines_per_run: u16,
    /// How long a lease lives after a renew
    pub heartbeat_ttl_secs: u64,
}

/// A DigitalOcean droplet class's machine
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DigitalOceanSpecs {
    /// The region slug
    pub region: String,
    /// The droplet size slug
    pub size: String,
    /// The image slug, or a custom image's ID
    pub image: String,
}

/// A phoenixNAP class's machine
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PhoenixNapSpecs {
    /// The server type
    pub server_type: String,
    /// The locations tried in order
    pub locations: Vec<String>,
    /// The OS image
    pub os: String,
}

/// A Latitude.sh class's machine
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LatitudeSpecs {
    /// The plan slug
    pub plan: String,
    /// The sites tried in order
    pub sites: Vec<String>,
    /// The operating system slug
    pub operating_system: String,
}

/// An AWS Spot class's requirements and the pools they expand to
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AwsSpecs {
    /// The region
    pub region: String,
    /// The architectures a job runs on
    pub architectures: Vec<Architecture>,
    /// The vCPUs
    pub vcpus: Range,
    /// The memory, in GiB
    pub memory_gib: Range,
    /// The instance store
    pub local_storage: LocalStorage,
    /// The least baseline network bandwidth, in Gbps
    pub min_network_gbps: Option<u32>,
    /// Whether burstable types match
    pub allow_burstable: bool,
    /// Whether bare metal types match
    pub allow_bare_metal: bool,
    /// Whether types with accelerators match
    pub allow_accelerators: bool,
    /// The type patterns that never match: the class's own, then its region's
    pub exclude_types: Vec<String>,
    /// Every instance type a launch offers, smallest first
    pub instance_types: Vec<String>,
    /// Every zone a launch offers
    pub zones: Vec<String>,
    /// How many Spot pools (instance type and zone) a launch offers
    pub pools: usize,
    /// The root volume's size
    pub root_volume_gib: u16,
    /// Effective gp3 performance, unknown for catalogs from older Workers
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_volume_performance: Option<Gp3Performance>,
    /// The most EC2 may charge for the instance per hour, as configured
    pub spot_max_price_usd: String,
}

/// A GCP Compute Engine VM's provisioning model, as `GET /v1/classes` reports it
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GcpProvisioningView {
    /// A Spot VM
    Spot,
    /// An On-Demand VM
    OnDemand,
    /// A Flex-start VM from the Dynamic Workload Scheduler
    FlexStart,
}

/// An N1 VM's attached GPU accelerator, as `GET /v1/classes` reports it
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GcpAcceleratorView {
    /// The accelerator type, such as `nvidia-tesla-t4`
    #[serde(rename = "type")]
    pub accelerator_type: String,
    /// How many GPUs
    pub count: u8,
}

/// A GCP Compute Engine class's machine
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GcpSpecs {
    /// The pinned GCP project
    pub project: String,
    /// The explicit machine type, such as `n2-standard-8` or `g2-standard-4`
    pub machine_type: String,
    /// The ordered zones tried on stockout
    pub zones: Vec<String>,
    /// Spot, On-Demand or Flex-start
    pub provisioning: GcpProvisioningView,
    /// How long a Flex-start request waits for capacity, in seconds; absent for Spot and On-Demand
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flex_queue_secs: Option<u32>,
    /// Optional attached GPU accelerator (for N1 types)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accelerator: Option<GcpAcceleratorView>,
    /// The boot image
    pub image: String,
    /// The boot disk size, in GiB
    pub boot_disk_gib: u32,
    /// The boot disk type, such as `pd-balanced` or `hyperdisk-balanced`
    pub boot_disk_type: String,
    /// Local NVMe SSDs attached as scratch disks
    pub local_ssd_count: u8,
    /// Whether the network interface uses gVNIC
    pub gvnic: bool,
}

/// The provider of a class and the machine it asks that provider for
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "provider", content = "specs")]
pub enum ClassSpecs {
    /// A DigitalOcean droplet
    #[serde(rename = "digitalocean")]
    DigitalOcean(DigitalOceanSpecs),
    /// A phoenixNAP server
    #[serde(rename = "phoenixnap")]
    PhoenixNap(PhoenixNapSpecs),
    /// A Latitude.sh server
    #[serde(rename = "latitude")]
    Latitude(LatitudeSpecs),
    /// An AWS Spot instance
    #[serde(rename = "aws")]
    Aws(AwsSpecs),
    /// A GCP Compute Engine VM
    #[serde(rename = "gcp")]
    Gcp(GcpSpecs),
}

impl ClassSpecs {
    /// Returns the provider
    #[must_use]
    pub const fn provider(&self) -> ProviderName {
        match self {
            Self::DigitalOcean(_) => ProviderName::DigitalOcean,
            Self::PhoenixNap(_) => ProviderName::PhoenixNap,
            Self::Latitude(_) => ProviderName::Latitude,
            Self::Aws(_) => ProviderName::Aws,
            Self::Gcp(_) => ProviderName::Gcp,
        }
    }

    fn of(provider: &ProviderClass) -> Self {
        match provider {
            ProviderClass::DigitalOcean(class) => Self::DigitalOcean(DigitalOceanSpecs {
                region: class.region.as_str().to_owned(),
                size: class.size.as_str().to_owned(),
                image: match &class.image {
                    cloudlease_provider::digitalocean::DropletImage::Slug(slug) => {
                        slug.as_str().to_owned()
                    }
                    cloudlease_provider::digitalocean::DropletImage::Id(id) => id.to_string(),
                },
            }),
            ProviderClass::PhoenixNap(class) => Self::PhoenixNap(PhoenixNapSpecs {
                server_type: class.server_type.as_str().to_owned(),
                locations: strings(class.locations.as_slice(), |location| location.as_str()),
                os: class.os.as_str().to_owned(),
            }),
            ProviderClass::Latitude(class) => Self::Latitude(LatitudeSpecs {
                plan: class.plan.as_str().to_owned(),
                sites: strings(class.sites.as_slice(), |site| site.as_str()),
                operating_system: class.operating_system.as_str().to_owned(),
            }),
            ProviderClass::Aws(class) => {
                let requirements = &class.requirements;
                let pools = class.pools.as_slice();
                let mut instance_types: Vec<String> = Vec::new();
                let mut zones: Vec<String> = Vec::new();
                for pool in pools {
                    let instance_type = pool.instance_type.as_str();
                    if !instance_types.iter().any(|seen| seen == instance_type) {
                        instance_types.push(instance_type.to_owned());
                    }
                    let zone = pool.availability_zone.as_str();
                    if !zones.iter().any(|seen| seen == zone) {
                        zones.push(zone.to_owned());
                    }
                }
                zones.sort();
                Self::Aws(AwsSpecs {
                    region: class.region.as_str().to_owned(),
                    architectures: requirements.architectures().iter().copied().collect(),
                    vcpus: requirements.vcpus(),
                    memory_gib: requirements.memory_gib(),
                    local_storage: requirements.local_storage(),
                    min_network_gbps: requirements.min_network_gbps().map(|gbps| gbps.get()),
                    allow_burstable: requirements.burstable(),
                    allow_bare_metal: requirements.bare_metal(),
                    allow_accelerators: requirements.accelerators(),
                    exclude_types: strings(requirements.excluded(), |pattern| pattern.as_str()),
                    instance_types,
                    zones,
                    pools: pools.len(),
                    root_volume_gib: class.root_volume.size_gib().get(),
                    root_volume_performance: Some(class.root_volume.effective_performance()),
                    spot_max_price_usd: class.spot_max_price.as_str().to_owned(),
                })
            }
            ProviderClass::Gcp(class) => {
                let (provisioning, flex_queue_secs) = match class.provisioning {
                    GcpProvisioningModel::Spot => (GcpProvisioningView::Spot, None),
                    GcpProvisioningModel::OnDemand => (GcpProvisioningView::OnDemand, None),
                    GcpProvisioningModel::FlexStart(queue) => {
                        (GcpProvisioningView::FlexStart, Some(queue.as_secs()))
                    }
                };
                Self::Gcp(GcpSpecs {
                    project: class.project.as_str().to_owned(),
                    machine_type: class.machine_type.as_str().to_owned(),
                    zones: strings(class.zones.as_slice(), |zone| zone.as_str()),
                    provisioning,
                    flex_queue_secs,
                    accelerator: class.accelerator.as_ref().map(|acc| GcpAcceleratorView {
                        accelerator_type: acc.accelerator_type.as_str().to_owned(),
                        count: acc.count.get(),
                    }),
                    image: class.source_image.as_str().to_owned(),
                    boot_disk_gib: class.boot_disk.size_gib(),
                    boot_disk_type: class.boot_disk.disk_type().api_name().to_owned(),
                    local_ssd_count: class.local_ssd_count,
                    gvnic: class.network.gvnic,
                })
            }
        }
    }
}

fn strings<T>(items: &[T], text: impl Fn(&T) -> &str) -> Vec<String> {
    items.iter().map(|item| text(item).to_owned()).collect()
}

/// One machine class as a caller may see it
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClassView {
    /// The class
    pub name: ClassName,
    /// Its provider, as `provider`, and that provider's machine, as `specs`
    #[serde(flatten)]
    pub specs: ClassSpecs,
    /// What a machine of it costs per hour, as the run's spend counts it
    pub price_per_hour_usd: Dollars,
    /// The longest a machine of it may live, in hours
    pub max_hours: u64,
    /// Whether it is above a configured spend cap, so every create of it is refused until a
    /// deploy raises that cap
    pub needs_raised_cap: bool,
    /// How long a new lease waits for its machine's first renew
    pub boot_grace_secs: u64,
    /// The apps that may use it, sorted; a client sees only its own app
    pub apps: Vec<AppName>,
}

impl ClassView {
    /// Returns the class's provider
    #[must_use]
    pub const fn provider(&self) -> ProviderName {
        self.specs.provider()
    }

    fn of(name: &ClassName, class: &MachineClass, apps: Vec<AppName>) -> Self {
        Self {
            name: name.clone(),
            specs: ClassSpecs::of(&class.provider),
            price_per_hour_usd: Dollars(class.price_per_hour),
            max_hours: class.max_lifetime.as_secs() / 3600,
            needs_raised_cap: class.needs_raised_cap,
            // a lease's boot grace is cut to the class's lifetime
            boot_grace_secs: class
                .heartbeat
                .boot_grace()
                .min(class.max_lifetime)
                .as_secs(),
            apps,
        }
    }
}

/// `GET /v1/classes`: the configured caps and every class the caller may see
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClassesReport {
    /// The Worker's build version, such as `0.1.0+0123456789ab`
    pub version: String,
    /// The public base URL machines renew against
    pub api_base: String,
    /// Whose view this is
    pub scope: AccessScope,
    /// The caps every run and class is held to
    pub caps: CapsView,
    /// Each class the scope may see, by name
    pub classes: Vec<ClassView>,
}

impl ClassesReport {
    /// Builds the report of the classes `scope` may see
    ///
    /// The operator sees every class with every app that may use it; a client sees only the
    /// classes its app may use, each naming only that app.
    #[must_use]
    pub fn build(config: &MachinesConfig, scope: AccessScope, version: String) -> Self {
        let classes = config
            .classes()
            .iter()
            .filter_map(|(name, class)| {
                let apps = match &scope {
                    AccessScope::Operator => config
                        .apps()
                        .iter()
                        .filter(|(_, allowed)| allowed.contains(name))
                        .map(|(app, _)| app.clone())
                        .collect(),
                    AccessScope::Client { app } => {
                        config.class_for(app, name).ok()?;
                        vec![app.clone()]
                    }
                };
                Some(ClassView::of(name, class, apps))
            })
            .collect();

        Self {
            version,
            api_base: config.api_base.clone(),
            scope,
            caps: CapsView {
                hourly_spend_cap_cents: config.hourly_spend_cap.get(),
                run_spend_cap_usd: Dollars(config.run_spend_cap),
                max_run_hours: config.max_run_lifetime.as_secs() / 3600,
                max_machines_per_run: config.max_machines_per_run,
                heartbeat_ttl_secs: config.heartbeat_ttl.as_secs(),
            },
            classes,
        }
    }
}

/// Which runs `GET /v1/runs` lists
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RunFilter {
    /// Runs not yet released: open, or releasing while a machine may still exist
    Active,
    /// Every run that may have had a machine since `since`, released or not
    All {
        /// The start of the window
        since: Timestamp,
    },
}

impl RunFilter {
    /// Reports whether `run`, as its run object answered, is listed
    #[must_use]
    pub fn keeps(self, run: &RunSpend) -> bool {
        match self {
            Self::Active => run.state != RunState::Released,
            // the index lists a run until a report finds it released, so a run that ended
            // before the window may still be listed; its own answer decides
            Self::All { since } => run.ended_at.is_none_or(|ended_at| ended_at >= since),
        }
    }
}

/// A parsed `GET /v1/runs` query: the filter and the window of the run index it lists
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunQuery {
    filter: RunFilter,
    window: SpendWindow,
}

impl RunQuery {
    /// Parses the `state` and `since` parameters at `now`
    ///
    /// `state` is `active`, the default, or `all`; `since` is an RFC 3339 time no later than
    /// now, allowed only with `state=all`, which looks back [`DEFAULT_ALL_RUNS_WINDOW`]
    /// without it.
    ///
    /// # Errors
    ///
    /// Returns why the query is refused.
    pub fn parse(
        state: Option<&str>,
        since: Option<&str>,
        now: UnixMillis,
    ) -> Result<Self, String> {
        let filter = match (state, since) {
            (None | Some("active"), None) => RunFilter::Active,
            (None | Some("active"), Some(_)) => {
                return Err("since is allowed only with state=all".to_owned());
            }
            (Some("all"), since) => {
                let since = match since {
                    Some(since) => Timestamp::parse(since)?,
                    None => Timestamp(
                        UnixMillis::new(now.as_millis().saturating_sub(
                            u64::try_from(DEFAULT_ALL_RUNS_WINDOW.as_millis()).unwrap_or(u64::MAX),
                        ))
                        .unwrap_or(UnixMillis::EPOCH),
                    ),
                };
                RunFilter::All { since }
            }
            (Some(other), _) => {
                return Err(format!("state must be active or all, not {other:?}"));
            }
        };
        // an active run is one the index does not yet mark released, so it lists the moment now
        let since = match filter {
            RunFilter::Active => now,
            RunFilter::All { since } => since.0,
        };
        let window = SpendWindow::new(since, now).map_err(|error| error.to_string())?;

        Ok(Self { filter, window })
    }

    /// Returns the filter
    #[must_use]
    pub const fn filter(self) -> RunFilter {
        self.filter
    }

    /// Returns the window of the run index to list: the runs that may have had a machine in it
    #[must_use]
    pub const fn window(self) -> SpendWindow {
        self.window
    }
}

/// What the Worker asks a run object to summarize: the moment its runs report describes, so
/// no run counts a charge after the report's `as_of`
///
/// The run's state and end are still what its object holds when it answers, which may be a
/// moment later: a run released meanwhile shows released.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SummaryRequest {
    /// The report's `as_of`
    pub as_of: UnixMillis,
}

/// One admitted machine's lifecycle timestamps and release cause within a run summary
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MachineLifecycle {
    /// When cloudlease admitted the lease, before calling the provider
    pub created_at: Timestamp,
    /// When the machine first renewed its lease, once it has booted and called back
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_renewed_at: Option<Timestamp>,
    /// Why the lease ended, once it has
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_reason: Option<ReleaseReason>,
    /// When the lease ended, once it has
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_at: Option<Timestamp>,
    /// When every provider resource was confirmed gone
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gone_at: Option<Timestamp>,
    /// Whether the provider refused the create for lack of stock, so nothing existed or billed
    #[serde(default)]
    pub out_of_stock: bool,
    /// Elapsed wall-clock seconds from creation until confirmed gone (or summary `as_of`), zero on stockout
    pub elapsed_secs: u64,
}

/// A run as its run object summarizes it for the runs report
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RunSummary {
    /// Checks voluntarily saved by this run’s machines, newest first
    #[serde(default, skip_serializing_if = "CpuHistory::is_empty")]
    pub cpu_checks: CpuHistory,
    /// Lifecycle timestamps of each admitted machine in this run, oldest first
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub machines: Vec<MachineLifecycle>,
    /// Its identity, state and spend over its whole life up to the summary
    #[serde(flatten)]
    pub spend: RunSpend,
    /// No lease outlives this
    pub deadline_at: Timestamp,
    /// The most live leases at once
    pub max_machines: u16,
    /// How many of its machines take one of its `max_machines`: pending creates and leases
    /// whose resources may still exist
    pub live_machines: u16,
    /// What the run may spend before its machines are released
    pub spend_cap_usd: Dollars,
}

impl AsRef<RunSpend> for RunSummary {
    fn as_ref(&self) -> &RunSpend {
        &self.spend
    }
}

impl RunSummary {
    /// Returns the run's ID
    #[must_use]
    pub const fn run_id(&self) -> &RunId {
        &self.spend.run_id
    }
}

/// Summarizes a run as of `now`, its spend counted from its creation
#[must_use]
pub fn run_summary(run: &RunRecord, machines: &[MachineEntry<'_>], now: UnixMillis) -> RunSummary {
    // a run object's clock may trail the creation time another object stamped
    let window = SpendWindow::clamped(run.created_at, now);
    let live = machines
        .iter()
        .filter(|machine| machine.takes_a_slot())
        .count();

    let lifecycle = machines
        .iter()
        .filter_map(|machine| {
            let admitted = machine.record.admitted()?;
            let gone_at = machine.released_at();
            let end = gone_at.unwrap_or(window.until()).min(window.until());
            let elapsed_secs = if admitted.out_of_stock {
                0
            } else {
                end.as_millis()
                    .saturating_sub(admitted.created_at.as_millis())
                    / 1_000
            };
            Some(MachineLifecycle {
                created_at: Timestamp(admitted.created_at),
                first_renewed_at: admitted.first_renewed_at.map(Timestamp),
                release_reason: admitted.release.map(|release| release.reason),
                released_at: admitted.release.map(|release| Timestamp(release.at)),
                gone_at: gone_at.map(Timestamp),
                out_of_stock: admitted.out_of_stock,
                elapsed_secs,
            })
        })
        .collect();

    RunSummary {
        cpu_checks: run.cpu_checks.clone(),
        machines: lifecycle,
        spend: run_spend_within(run, machines, window),
        deadline_at: Timestamp(run.deadline_at),
        max_machines: run.max_machines,
        live_machines: u16::try_from(live).unwrap_or(u16::MAX),
        spend_cap_usd: Dollars(run.spend_cap),
    }
}

/// `GET /v1/runs`: the runs the caller may see that match its filter, newest first
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RunsReport {
    /// The Worker's build version, such as `0.1.0+0123456789ab`
    pub version: String,
    /// Whose view this is
    pub scope: AccessScope,
    /// Which runs are listed
    pub filter: RunFilter,
    /// The moment the report was made
    pub as_of: Timestamp,
    /// Whether every run the report asked answered
    pub complete: bool,
    /// Each run that answered and matches the filter, newest first
    pub runs: Vec<RunSummary>,
    /// Each run that gave no answer, whatever its state, newest first
    pub unanswered: Vec<UnansweredRun>,
}

impl RunsReport {
    /// Builds the report from each indexed run's answer, keeping only the runs `scope` may
    /// see that `query`'s filter keeps
    #[must_use]
    pub fn build(
        version: String,
        scope: AccessScope,
        query: RunQuery,
        answers: Vec<(IndexEntry, RunAnswer<RunSummary>)>,
    ) -> Self {
        let filter = query.filter();
        let mut runs = Vec::new();
        let mut unanswered = Vec::new();
        for (entry, answer) in answers {
            if !scope.sees_app(&entry.run.app) {
                continue;
            }
            match answer {
                // the run object answers for the run it holds, which must be the entry's
                RunAnswer::Answered(summary)
                    if summary.run_id() != &entry.run.run_id
                        || summary.spend.app != entry.run.app =>
                {
                    let error = format!("the run object answered for {}", summary.run_id());
                    unanswered.push(UnansweredRun::of(entry, error));
                }
                RunAnswer::Answered(summary) => {
                    if filter.keeps(&summary.spend) {
                        runs.push(summary);
                    }
                }
                RunAnswer::Unanswered(error) => unanswered.push(UnansweredRun::of(entry, error)),
            }
        }
        runs.sort_by(|left, right| {
            (right.spend.created_at, &right.spend.run_id)
                .cmp(&(left.spend.created_at, &left.spend.run_id))
        });
        unanswered.sort_by(|left, right| {
            (right.created_at, &right.run_id).cmp(&(left.created_at, &left.run_id))
        });

        Self {
            version,
            scope,
            filter,
            as_of: Timestamp(query.window().until()),
            complete: unanswered.is_empty(),
            runs,
            unanswered,
        }
    }
}

#[cfg(test)]
mod tests {
    use cloudlease_core::time::UnixMillis;
    use serde_json::json;

    use super::{
        AccessScope, ClassSpecs, ClassesReport, RunFilter, RunQuery, RunSummary, RunsReport,
    };
    use crate::{
        config::{
            MachinesConfig,
            tests::{hourly_cap, sample},
        },
        ids::{AppName, ClassName, RequestId, RunId, RunName},
        money::{Dollars, MicroUsd},
        provider::ProviderName,
        spend::{IndexEntry, IndexedRun, RunAnswer, RunSpend},
        time::Timestamp,
        wire::RunState,
    };

    const HOUR_MS: u64 = 60 * 60 * 1000;

    fn at(millis: u64) -> UnixMillis {
        UnixMillis::new(millis).unwrap()
    }

    fn app(name: &str) -> AppName {
        AppName::parse(name).unwrap()
    }

    // the sample config plus an app "other" that may use one droplet class
    fn config() -> MachinesConfig {
        let mut json = sample();
        json["apps"]["other"] = json!({ "classes": ["do-c16"] });
        MachinesConfig::parse(&json.to_string(), hourly_cap()).unwrap()
    }

    #[test]
    fn the_operator_sees_every_class_with_the_apps_that_may_use_it() {
        let report = ClassesReport::build(&config(), AccessScope::Operator, "0.1.0+abc".into());
        let json = serde_json::to_value(&report).unwrap();

        assert_eq!(json["version"], "0.1.0+abc");
        assert_eq!(json["api_base"], "https://machines.example.test");
        assert_eq!(json["scope"], json!({ "role": "operator" }));
        assert_eq!(
            json["caps"],
            json!({
                "hourly_spend_cap_cents": 1000,
                "run_spend_cap_usd": "25.000000",
                "max_run_hours": 24,
                "max_machines_per_run": 64,
                "heartbeat_ttl_secs": 180,
            })
        );
        let names: Vec<_> = report
            .classes
            .iter()
            .map(|class| class.name.as_str())
            .collect();
        assert_eq!(
            names,
            ["aws-c8a", "do-c16", "do-c16-image", "lat-m4", "pnap-s2"]
        );

        // a droplet class lists both apps, sorted, and its provider beside its specs
        let droplet = &json["classes"][1];
        assert_eq!(
            droplet,
            &json!({
                "name": "do-c16",
                "provider": "digitalocean",
                "specs": { "region": "nyc3", "size": "c-16", "image": "ubuntu-24-04-x64" },
                "price_per_hour_usd": "0.500000",
                "max_hours": 12,
                "needs_raised_cap": false,
                "boot_grace_secs": 480,
                "apps": ["homebased", "other"],
            })
        );
        assert_eq!(json["classes"][2]["specs"]["image"], "212345678");
        assert_eq!(
            json["classes"][4]["specs"],
            json!({ "server_type": "s2.c2.large", "locations": ["SEA", "NLD"], "os": "ubuntu/jammy" })
        );
        assert_eq!(json["classes"][4]["boot_grace_secs"], 1200);
        assert_eq!(json["classes"][3]["specs"]["sites"], json!(["DAL", "CHI"]));

        // an AWS class reports its requirements and the pools they expand to
        let ClassSpecs::Aws(spot) = &report.classes[0].specs else {
            panic!("aws-c8a is an AWS class");
        };
        assert_eq!(report.classes[0].provider(), ProviderName::Aws);
        assert_eq!(spot.region, "us-east-1");
        assert_eq!((spot.vcpus.min(), spot.vcpus.max()), (16, Some(16)));
        assert_eq!(spot.root_volume_gib, 150);
        assert_eq!(
            json["classes"][0]["specs"]["root_volume_performance"],
            json!({"iops":3000,"throughput_mibps":125})
        );
        assert_eq!(spot.spot_max_price_usd, "0.45");
        assert_eq!(spot.zones, ["us-east-1a", "us-east-1b"]);
        assert!(spot.pools >= spot.instance_types.len() && !spot.instance_types.is_empty());
        assert_eq!(
            json["classes"][0]["specs"]["local_storage"],
            json!({ "mode": "excluded" })
        );

        // the report reads back as the same typed value
        let parsed: ClassesReport = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, report);
    }

    #[test]
    fn catalog_reports_provisioned_gp3_performance() {
        let mut raw = sample();
        let class = &mut raw["classes"]["aws-c8a"];
        class["root_volume_iops"] = json!(16000);
        class["root_volume_throughput_mibps"] = json!(1000);
        class["price_per_hour_usd"] = json!("0.63");
        let config = MachinesConfig::parse(&raw.to_string(), hourly_cap()).unwrap();
        let report = ClassesReport::build(&config, AccessScope::Operator, "0.1.0".into());
        let catalog = serde_json::to_value(report).unwrap();
        assert_eq!(
            catalog["classes"][0]["specs"]["root_volume_performance"],
            json!({"iops":16000,"throughput_mibps":1000})
        );
    }

    #[test]
    fn a_gcp_class_reports_its_provisioning_accelerator_and_disks() {
        let mut raw = sample();
        raw["gcp_launch"] = json!({
            "project": "my-gcp-project",
            "network": "global/networks/cloudlease-machines",
            "vm_service_account": "cloudlease-vm@my-gcp-project.iam.gserviceaccount.com",
            "image": "projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64",
        });
        raw["classes"]["gcp-l4-flex"] = json!({
            "provider": "gcp",
            "machine_type": "g2-standard-4",
            "zones": ["us-central1-a", "us-east1-b"],
            "provisioning": "flex_start",
            "flex_queue_secs": 300,
            "accelerator": { "type": "nvidia-l4", "count": 1 },
            "boot_disk_gib": 100,
            "local_ssd_count": 1,
            "gvnic": true,
            "price_per_hour_usd": "0.70",
            "max_hours": 4,
        });
        raw["apps"]["homebased"]["classes"]
            .as_array_mut()
            .unwrap()
            .push(json!("gcp-l4-flex"));
        let cfg = MachinesConfig::parse(&raw.to_string(), hourly_cap()).unwrap();
        let report = ClassesReport::build(&cfg, AccessScope::Operator, "0.1.0".into());

        let gcp = report
            .classes
            .iter()
            .find(|class| class.name.as_str() == "gcp-l4-flex")
            .expect("gcp-l4-flex listed");
        assert_eq!(gcp.provider(), ProviderName::Gcp);
        let ClassSpecs::Gcp(specs) = &gcp.specs else {
            panic!("expected GCP specs");
        };
        assert_eq!(specs.project, "my-gcp-project");
        assert_eq!(specs.machine_type, "g2-standard-4");
        assert_eq!(specs.zones, ["us-central1-a", "us-east1-b"]);
        assert_eq!(specs.flex_queue_secs, Some(300));
        assert_eq!(
            specs
                .accelerator
                .as_ref()
                .map(|acc| (acc.accelerator_type.as_str(), acc.count)),
            Some(("nvidia-l4", 1))
        );
        assert_eq!(specs.boot_disk_gib, 100);
        assert_eq!(specs.boot_disk_type, "pd-balanced");
        assert_eq!(specs.local_ssd_count, 1);
        assert!(specs.gvnic);

        let wire = serde_json::to_value(&report).unwrap();
        let round_trip: ClassesReport = serde_json::from_value(wire).unwrap();
        assert_eq!(round_trip, report);
    }

    #[test]
    fn a_client_sees_only_its_own_classes_and_its_own_app() {
        let scope = AccessScope::Client { app: app("other") };
        let report = ClassesReport::build(&config(), scope.clone(), "0.1.0".into());

        assert_eq!(report.scope, scope);
        assert_eq!(report.classes.len(), 1);
        assert_eq!(report.classes[0].name, ClassName::parse("do-c16").unwrap());
        assert_eq!(report.classes[0].apps, [app("other")]);

        // an app the config does not name may use nothing
        let stranger = AccessScope::Client {
            app: app("stranger"),
        };
        assert!(
            ClassesReport::build(&config(), stranger, "0.1.0".into())
                .classes
                .is_empty()
        );
    }

    #[test]
    fn a_runs_query_defaults_to_active_and_bounds_all_to_a_window() {
        let now = at(100 * HOUR_MS);

        let active = RunQuery::parse(None, None, now).unwrap();
        assert_eq!(active.filter(), RunFilter::Active);
        assert_eq!(
            (active.window().since(), active.window().until()),
            (now, now)
        );
        assert_eq!(RunQuery::parse(Some("active"), None, now).unwrap(), active);

        let all = RunQuery::parse(Some("all"), None, now).unwrap();
        assert_eq!(
            all.filter(),
            RunFilter::All {
                since: Timestamp(at(76 * HOUR_MS))
            }
        );
        let since = Timestamp(at(99 * HOUR_MS));
        let all = RunQuery::parse(Some("all"), Some(&since.to_rfc3339()), now).unwrap();
        assert_eq!(all.filter(), RunFilter::All { since });
        assert_eq!(all.window().since(), since.0);
        assert_eq!(
            serde_json::to_value(all.filter()).unwrap(),
            json!({ "state": "all", "since": since.to_rfc3339() })
        );

        assert!(RunQuery::parse(Some("open"), None, now).is_err());
        assert!(RunQuery::parse(None, Some(&since.to_rfc3339()), now).is_err());
        assert!(RunQuery::parse(Some("all"), Some("yesterday"), now).is_err());
        let future = Timestamp(at(101 * HOUR_MS)).to_rfc3339();
        assert!(RunQuery::parse(Some("all"), Some(&future), now).is_err());
    }

    fn entry(owner: &str, request: u128, created_hour: u64) -> IndexEntry {
        let owner = app(owner);
        let request_id = RequestId::parse(&uuid::Uuid::from_u128(request).to_string()).unwrap();
        IndexEntry {
            run: IndexedRun {
                run_id: RunId::derive(&owner, request_id),
                app: owner,
                name: RunName::parse("pool").unwrap(),
                class: ClassName::parse("do-c16").unwrap(),
                provider: ProviderName::DigitalOcean,
                created_at: at(created_hour * HOUR_MS),
                deadline_at: at((created_hour + 12) * HOUR_MS),
            },
            ended_at: None,
        }
    }

    fn summary(entry: &IndexEntry, state: RunState) -> RunAnswer<RunSummary> {
        let run = &entry.run;
        RunAnswer::Answered(RunSummary {
            cpu_checks: Default::default(),
            machines: Vec::new(),
            spend: RunSpend {
                run_id: run.run_id.clone(),
                app: run.app.clone(),
                name: run.name.clone(),
                class: run.class.clone(),
                provider: run.provider,
                state,
                created_at: Timestamp(run.created_at),
                ended_at: None,
                accrued_usd: Dollars(MicroUsd::new(10_000)),
                per_hour_usd: Dollars(MicroUsd::new(500_000)),
                actual_accrued_usd: None,
                actual_per_hour_usd: None,
            },
            deadline_at: Timestamp(run.deadline_at),
            max_machines: 4,
            live_machines: 1,
            spend_cap_usd: Dollars(MicroUsd::new(25_000_000)),
        })
    }

    fn answers() -> Vec<(IndexEntry, RunAnswer<RunSummary>)> {
        let old = entry("homebased", 1, 10);
        let new = entry("homebased", 2, 20);
        let released = entry("homebased", 3, 30);
        let silent = entry("homebased", 4, 40);
        let foreign = entry("other", 5, 50);
        let foreign_silent = entry("other", 6, 60);
        vec![
            (old.clone(), summary(&old, RunState::Open)),
            (released.clone(), summary(&released, RunState::Released)),
            (new.clone(), summary(&new, RunState::Releasing)),
            (silent, RunAnswer::Unanswered("timed out".into())),
            (foreign.clone(), summary(&foreign, RunState::Open)),
            (foreign_silent, RunAnswer::Unanswered("timed out".into())),
        ]
    }

    fn hours(report: &RunsReport) -> Vec<u64> {
        report
            .runs
            .iter()
            .map(|run| run.spend.created_at.0.as_millis() / HOUR_MS)
            .collect()
    }

    #[test]
    fn the_runs_report_keeps_active_runs_newest_first_and_lists_silent_ones() {
        let now = at(100 * HOUR_MS);
        let query = RunQuery::parse(None, None, now).unwrap();
        let report = RunsReport::build("v".into(), AccessScope::Operator, query, answers());

        assert_eq!(hours(&report), [50, 20, 10]);
        assert!(!report.complete);
        let silent: Vec<_> = report
            .unanswered
            .iter()
            .map(|run| run.created_at.0.as_millis() / HOUR_MS)
            .collect();
        assert_eq!(silent, [60, 40]);
        assert_eq!(report.as_of, Timestamp(now));

        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["filter"], json!({ "state": "active" }));
        assert_eq!(json["runs"][2]["state"], "open");
        assert_eq!(json["runs"][2]["live_machines"], 1);
        assert_eq!(json["runs"][2]["accrued_usd"], "0.010000");
        let parsed: RunsReport = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, report);

        // state=all keeps released runs too
        let all = RunQuery::parse(Some("all"), None, now).unwrap();
        let report = RunsReport::build("v".into(), AccessScope::Operator, all, answers());
        assert_eq!(hours(&report), [50, 30, 20, 10]);

        // but not one that ended before the window, which the index may still list
        let since = Timestamp(at(25 * HOUR_MS));
        let all = RunQuery::parse(Some("all"), Some(&since.to_rfc3339()), now).unwrap();
        let mut answers = answers();
        for (entry, answer) in &mut answers {
            if let RunAnswer::Answered(summary) = answer {
                match entry.run.created_at.as_millis() / HOUR_MS {
                    10 => summary.spend.ended_at = Some(Timestamp(at(24 * HOUR_MS))),
                    20 => summary.spend.ended_at = Some(since),
                    _ => {}
                }
            }
        }
        let report = RunsReport::build("v".into(), AccessScope::Operator, all, answers);
        assert_eq!(hours(&report), [50, 30, 20]);
    }

    #[test]
    fn a_client_never_sees_another_apps_runs_or_silent_runs() {
        let query = RunQuery::parse(Some("all"), None, at(100 * HOUR_MS)).unwrap();
        let scope = AccessScope::Client {
            app: app("homebased"),
        };
        let report = RunsReport::build("v".into(), scope, query, answers());

        assert_eq!(hours(&report), [30, 20, 10]);
        assert!(
            report
                .runs
                .iter()
                .all(|run| run.spend.app == app("homebased"))
        );
        assert_eq!(report.unanswered.len(), 1);
        assert_eq!(report.unanswered[0].app, app("homebased"));
    }

    #[test]
    fn an_answer_for_another_run_counts_as_no_answer() {
        let listed = entry("homebased", 1, 10);
        let other = entry("homebased", 2, 20);
        let query = RunQuery::parse(None, None, at(100 * HOUR_MS)).unwrap();
        let report = RunsReport::build(
            "v".into(),
            AccessScope::Operator,
            query,
            vec![(listed.clone(), summary(&other, RunState::Open))],
        );

        assert!(report.runs.is_empty());
        assert_eq!(report.unanswered[0].run_id, listed.run.run_id);
        assert!(!report.complete);
    }
}
