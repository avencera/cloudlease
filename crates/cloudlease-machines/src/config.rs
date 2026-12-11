//! Classes, providers, prices, caps and the lease policy
//!
//! The Worker reads one JSON object, `MACHINES_CONFIG`, and checks all of it before serving a
//! request, so a bad price or class fails loudly instead of creating a machine. The hourly
//! spend cap is the capacity gate's limit (`HOURLY_SPEND_CAP_CENTS`), not part of this
//! object, so it can be lowered with the gate's override without a deploy.
//!
//! Every class must fit the configured caps: its price in whole cents per hour at most the
//! hourly cap, and one hour of it at most `run_spend_cap_usd`. A class priced above either
//! sets `"needs_raised_cap": true`, and a class that sets it must be above one, so the
//! config always says which classes the caps it deploys with refuse. The check uses the
//! configured hourly cap, not the gate's override.
//!
//! Cloudflare caps each Worker variable at 5 KB, so `class_vars` may name more variables,
//! each starting with [`CLASS_VAR_PREFIX`] and holding a JSON object of further classes. A
//! class name may appear only once across all of them.
//!
//! Each class names its provider (`digitalocean` when it names none) and that provider's
//! machine, its price, its billing increment and its boot grace; the last two default to the
//! provider's. An AWS class names its region, and takes the zones, AMI and launch template
//! from that region's `aws_launch` entry: the `class_fields` output of `infra/aws-machines`
//! without its `provider` and `region`.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::{NonZeroU8, NonZeroU16, NonZeroU32, NonZeroU64},
    time::Duration,
};

use cloudlease_core::{
    capacity::{CapacityLimit, PermitUnits},
    ids::ResourceId,
    lease::{LeaseError, LeasePolicy},
};
use cloudlease_provider::{
    aws::{
        AmiId, Architecture, AvailabilityZone, AwsRegion, Gp3Error, Gp3Performance, Gp3RootVolume,
        LaunchImage, LaunchPools, LaunchTemplate, LaunchTemplateId, SpotMaxPrice, SubnetId,
        UserData,
    },
    digitalocean::{BootScript, DropletImage, Slug},
    gcp::{
        GcpAccelerator, GcpAcceleratorType, GcpBootDisk, GcpDiskType, GcpFlexQueue,
        GcpHyperdiskPerformance, GcpImageRef, GcpMachineType, GcpNetworkConfig, GcpNetworkName,
        GcpProjectId, GcpProvisioningModel, GcpServiceAccountEmail, GcpStartupScript, GcpZone,
        GcpZones, MIN_FLEX_RUN_DURATION,
    },
    latitude,
    phoenixnap::{Location, OsImage, ServerType, SshKeyIds},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use thiserror::Error;

use crate::{
    boot::{BootError, MachineReport},
    catalog::{
        Catalog, LocalStorage, Range, Requirements, RequirementsError, RequirementsParts,
        TypePattern,
    },
    ids::{AppName, ClassName},
    money::{Billing, MicroUsd},
    provider::{AwsZone, Locations, ProviderName},
};

/// The heartbeat window when `MACHINES_CONFIG` sets none; machines renew every 30 seconds
pub const DEFAULT_HEARTBEAT_TTL: Duration = Duration::from_secs(3 * 60);

/// The boot grace of a DigitalOcean class when neither it nor `MACHINES_CONFIG` sets one
pub const DEFAULT_BOOT_GRACE: Duration = Duration::from_secs(8 * 60);

/// The boot grace of a phoenixNAP class that sets none
///
/// phoenixNAP quotes 60 seconds to 15 minutes to provision, by OS, and applies cloud-init
/// with a reboot on top.
pub const PHOENIXNAP_BOOT_GRACE: Duration = Duration::from_secs(20 * 60);

/// The boot grace of a Latitude.sh class that sets none
///
/// Latitude.sh deploys in under 10 seconds when the plan, site and OS are listed in the
/// plan's `deploys_instantly`, and in about 10 minutes otherwise.
pub const LATITUDE_BOOT_GRACE: Duration = Duration::from_secs(15 * 60);

/// The boot grace of an AWS class that sets none
///
/// A Spot instance from a stock Ubuntu AMI is usually running a minute after launch and
/// has run its user data a minute or two later.
pub const AWS_BOOT_GRACE: Duration = Duration::from_secs(8 * 60);

/// The boot grace of a GCP class that sets none (before adding any queued Flex-start wait)
///
/// A Compute Engine VM from a stock Ubuntu image is usually running within a minute or two.
pub const GCP_BOOT_GRACE: Duration = Duration::from_secs(8 * 60);

/// The most attachable local NVMe SSD partitions Compute Engine allows on one VM
pub const MAX_GCP_LOCAL_SSDS: u8 = 24;

/// The root device of Canonical's Ubuntu AMIs, used when an AWS class names none
pub const UBUNTU_ROOT_DEVICE: &str = "/dev/sda1";

/// The smallest root volume an AWS class may ask for, the size of Canonical's Ubuntu AMI
/// snapshots
pub const MIN_ROOT_VOLUME_GIB: u16 = 8;

/// The shortest heartbeat window a config may set, so a few lost renews do not end a lease
pub const MIN_HEARTBEAT_TTL: Duration = Duration::from_secs(60);

/// The longest run deadline any configuration may allow
pub const MAX_RUN_LIFETIME: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The prefix of every variable `class_vars` may name, so the config can never point the
/// parser, and its error messages, at a secret
pub const CLASS_VAR_PREFIX: &str = "MACHINES_CLASSES_";

const HOUR: u64 = 60 * 60;

/// A configuration the Worker refuses to run with
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ConfigError {
    /// The JSON does not match the schema
    #[error("MACHINES_CONFIG does not parse: {0}")]
    Json(String),
    /// A value is out of range or malformed
    #[error("MACHINES_CONFIG {field}: {message}")]
    Invalid {
        /// The offending field
        field: String,
        /// What is wrong
        message: String,
    },
}

impl ConfigError {
    fn invalid(field: impl Into<String>, message: impl ToString) -> Self {
        Self::Invalid {
            field: field.into(),
            message: message.to_string(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    api_base: String,
    max_run_hours: u64,
    max_machines_per_run: u16,
    run_spend_cap_usd: String,
    #[serde(default)]
    heartbeat_ttl_secs: Option<u64>,
    // the default of DigitalOcean classes only, which predates per-class boot graces
    #[serde(default)]
    boot_grace_secs: Option<u64>,
    // keyed by region; every AWS class of the region launches with these
    #[serde(default)]
    aws_launch: BTreeMap<String, RawAwsLaunch>,
    // single pinned GCP project and VPC; every GCP class launches with these
    #[serde(default)]
    gcp_launch: Option<RawGcpLaunch>,
    #[serde(default)]
    class_vars: Vec<String>,
    classes: UniqueClasses,
    apps: BTreeMap<AppName, RawApp>,
}

/// A JSON object of classes that names no class twice: a map read by serde keeps the last of
/// two entries with the same key, which would let a repeated class silently replace the first
struct UniqueClasses(BTreeMap<ClassName, Value>);

impl<'de> Deserialize<'de> for UniqueClasses {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Classes;

        impl<'de> serde::de::Visitor<'de> for Classes {
            type Value = UniqueClasses;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an object of classes")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<UniqueClasses, A::Error> {
                let mut classes = BTreeMap::new();
                while let Some((class, value)) = map.next_entry::<ClassName, Value>()? {
                    if classes.contains_key(&class) {
                        return Err(serde::de::Error::custom(format!(
                            "{class} is configured twice"
                        )));
                    }
                    classes.insert(class, value);
                }
                Ok(UniqueClasses(classes))
            }
        }

        deserializer.deserialize_map(Classes)
    }
}

/// The fields every class has, whatever its provider
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCommon {
    price_per_hour_usd: String,
    max_hours: u64,
    // the caps refuse the class until a deploy raises them
    #[serde(default)]
    needs_raised_cap: bool,
}

const COMMON_FIELDS: [&str; 3] = ["price_per_hour_usd", "max_hours", "needs_raised_cap"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDigitalOceanClass {
    region: String,
    size: String,
    image: String,
    #[serde(default)]
    ssh_key_ids: Vec<NonZeroU64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPhoenixNapClass {
    server_type: String,
    locations: Vec<String>,
    os: String,
    #[serde(default)]
    ssh_key_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLatitudeClass {
    plan: String,
    sites: Vec<String>,
    operating_system: String,
    #[serde(default)]
    ssh_key_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAwsClass {
    region: String,
    requirements: RawRequirements,
    root_volume_gib: u16,
    #[serde(default)]
    root_volume_iops: Option<u32>,
    #[serde(default)]
    root_volume_throughput_mibps: Option<u32>,
    spot_max_price_usd: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRequirements {
    architectures: Vec<Architecture>,
    vcpus: RawRange,
    #[serde(default)]
    memory_gib: Option<RawRange>,
    #[serde(default)]
    local_storage: Option<RawLocalStorage>,
    #[serde(default)]
    min_network_gbps: Option<NonZeroU32>,
    #[serde(default)]
    allow_burstable: bool,
    #[serde(default)]
    allow_bare_metal: bool,
    #[serde(default)]
    allow_accelerators: bool,
    #[serde(default)]
    exclude_types: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRange {
    min: u32,
    #[serde(default)]
    max: Option<u32>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawLocalStorage {
    Mode(RawStorageMode),
    Required(RawRequiredStorage),
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum RawStorageMode {
    Any,
    Excluded,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRequiredStorage {
    min_total_gb: NonZeroU32,
}

// the class_fields output of infra/aws-machines, less the provider and region
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAwsLaunch {
    zones: Vec<RawAwsZone>,
    images: BTreeMap<Architecture, RawAwsImage>,
    // families the account can't launch in this region, such as one with no Spot quota
    #[serde(default)]
    exclude_types: Vec<String>,
    launch_template_id: String,
    launch_template_version: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAwsImage {
    image_id: String,
    #[serde(default)]
    root_device_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAwsZone {
    zone: String,
    subnet_id: String,
}

const fn default_true() -> bool {
    true
}

// the class_fields output of infra/gcp-machines, plus optional launch defaults
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGcpLaunch {
    project: String,
    #[serde(default)]
    service_account_email: Option<String>,
    network: String,
    #[serde(default)]
    subnetwork: Option<String>,
    #[serde(default)]
    vm_service_account: Option<String>,
    #[serde(default = "default_true")]
    external_ip: bool,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    boot_disk_type: Option<RawGcpDiskType>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGcpClass {
    machine_type: String,
    zones: Vec<String>,
    provisioning: RawGcpProvisioning,
    #[serde(default)]
    flex_queue_secs: Option<u32>,
    #[serde(default)]
    accelerator: Option<RawGcpAccelerator>,
    #[serde(default)]
    image: Option<String>,
    boot_disk_gib: u32,
    #[serde(default)]
    boot_disk_type: Option<RawGcpDiskType>,
    #[serde(default)]
    boot_disk_iops: Option<NonZeroU32>,
    #[serde(default)]
    boot_disk_throughput_mibps: Option<NonZeroU32>,
    #[serde(default)]
    local_ssd_count: u8,
    #[serde(default)]
    gvnic: bool,
    #[serde(default)]
    boot_grace_secs: Option<u64>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawGcpProvisioning {
    Spot,
    OnDemand,
    FlexStart,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
enum RawGcpDiskType {
    PdBalanced,
    PdSsd,
    PdStandard,
    HyperdiskBalanced,
}

impl RawGcpDiskType {
    const fn default_disk_type(self) -> GcpDiskType {
        match self {
            Self::PdBalanced => GcpDiskType::PdBalanced,
            Self::PdSsd => GcpDiskType::PdSsd,
            Self::PdStandard => GcpDiskType::PdStandard,
            Self::HyperdiskBalanced => GcpDiskType::HyperdiskBalanced(GcpHyperdiskPerformance {
                provisioned_iops: None,
                provisioned_throughput_mibps: None,
            }),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGcpAccelerator {
    #[serde(rename = "type")]
    accelerator_type: String,
    count: NonZeroU8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawApp {
    classes: BTreeSet<ClassName>,
}

/// A DigitalOcean droplet, which works on its local disk
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DigitalOceanClass {
    /// The region slug
    pub region: Slug,
    /// The droplet size slug
    pub size: Slug,
    /// The boot image
    pub image: DropletImage,
    /// SSH keys installed for break-glass access
    pub ssh_key_ids: Vec<NonZeroU64>,
}

/// A phoenixNAP Bare Metal Cloud server, billed hourly
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PhoenixNapClass {
    /// The server type, such as `s2.c2.large`
    pub server_type: ServerType,
    /// The locations to try in order; one without stock moves the create to the next
    pub locations: Locations,
    /// The OS image, which must support cloud-init, such as `ubuntu/jammy`
    pub os: OsImage,
    /// IDs of account SSH keys installed for break-glass access; phoenixNAP refuses a Linux
    /// server without one
    pub ssh_key_ids: SshKeyIds,
}

/// A Latitude.sh bare metal server, billed hourly
///
/// The server boots from a user data record the lease creates first, in the Worker's
/// Latitude.sh project.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LatitudeClass {
    /// The plan slug, such as `m4-metal-medium`
    pub plan: latitude::Slug,
    /// The sites to try in order, such as `DAL`; one without stock moves the create on
    pub sites: Locations<latitude::Slug>,
    /// The operating system slug, which must support user data, such as
    /// `ubuntu_24_04_x64_lts`
    pub operating_system: latitude::Slug,
    /// IDs of project SSH keys installed for break-glass access
    pub ssh_key_ids: Vec<ResourceId>,
}

/// An AWS EC2 Spot instance, billed per second
///
/// Each machine is a one-time Spot request that EC2 terminates when it needs the capacity
/// back, with its root volume. The class names what a job needs, and one instant fleet
/// offers every pool (instance type and zone) of the region's catalog that meets it; EC2
/// picks the pool least likely to be interrupted. Each pool boots the region's AMI for its
/// type's architecture. The instance has a public IPv4 address from its subnet and the
/// launch template's security group, which should allow no inbound traffic: machines reach
/// their coordinator outbound.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AwsClass {
    /// The region, which the Worker's `AWS_REGIONS` must list, such as `us-east-1`
    pub region: AwsRegion,
    /// What a job needs
    pub requirements: Requirements,
    /// Every pool that meets the requirements in the region's zones, each with the subnet to
    /// launch into and the AMI of its architecture, smallest types first
    pub pools: LaunchPools,
    /// The most a pool's burstable type bills per hour in surplus credits beyond the Spot
    /// price, every vCPU above its baseline; zero when the class matches no burstable type
    pub surplus_credits_per_hour: MicroUsd,
    /// The encrypted gp3 root volume, deleted with the instance: its size, and its
    /// provisioned IOPS and throughput when the class sets them
    pub root_volume: Gp3RootVolume,
    /// The launch template every launch uses, pinned to one version; it holds the security
    /// group, which a fleet cannot override
    pub launch_template: LaunchTemplate,
    /// The most EC2 may charge for the instance per hour in any pool; at most the class's
    /// price, so the Worker's spend never counts less than EC2 bills for the instance
    pub spot_max_price: SpotMaxPrice,
}

/// The single pinned GCP project, VPC and launch defaults every GCP class shares
///
/// Mirrors `terraform output -json class_fields` from `infra/gcp-machines`, plus optional
/// image, disk type and network defaults.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcpLaunch {
    /// The single pinned GCP project every GCP class launches into
    pub project: GcpProjectId,
    /// Optional extra pin for the Worker's own service account email
    pub service_account_email: Option<GcpServiceAccountEmail>,
    /// The VPC network name in the pinned project
    pub network: GcpNetworkName,
    /// Optional subnetwork name in each zone's region
    pub subnetwork: Option<GcpNetworkName>,
    /// Optional zero-privilege VM runtime service account in the pinned project
    pub vm_service_account: Option<GcpServiceAccountEmail>,
    /// Whether VMs get an ephemeral public IPv4 address
    pub external_ip: bool,
    /// Optional default boot image for GCP classes that omit `image`
    pub image: Option<GcpImageRef>,
    /// Optional default boot disk type for GCP classes that omit `boot_disk_type`
    pub boot_disk_type: Option<GcpDiskType>,
}

/// A GCP Compute Engine VM, billed per second (minimum 60 seconds)
///
/// Launches a Spot, On-Demand or Flex-start VM into the single pinned project from
/// `gcp_launch`, trying its ordered `zones` in turn on stockout. Its boot disk and local
/// NVMe SSDs are deleted with the VM, and Compute Engine deletes it at `maxRunDuration` as a
/// backstop even if every sweep fails.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcpClass {
    /// The single pinned GCP project, from `gcp_launch`
    pub project: GcpProjectId,
    /// Optional pinned Worker service account email, from `gcp_launch`
    pub service_account_email: Option<GcpServiceAccountEmail>,
    /// The explicit machine type, such as `n2-standard-8` or `g2-standard-4`
    pub machine_type: GcpMachineType,
    /// The ordered zones tried in turn on stockout
    pub zones: GcpZones,
    /// Spot, On-Demand or Flex-start (immediate or queued)
    pub provisioning: GcpProvisioningModel,
    /// Optional GPU accelerator attached to an N1 VM
    pub accelerator: Option<GcpAccelerator>,
    /// The boot image
    pub source_image: GcpImageRef,
    /// The boot disk, deleted with the VM
    pub boot_disk: GcpBootDisk,
    /// Local NVMe SSDs attached as scratch disks
    pub local_ssd_count: u8,
    /// The network interface in the pinned project
    pub network: GcpNetworkConfig,
    /// Optional zero-privilege VM runtime service account in the pinned project
    pub vm_service_account: Option<GcpServiceAccountEmail>,
}

/// The provider a class uses and the machine it asks that provider for
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProviderClass {
    /// A DigitalOcean droplet
    DigitalOcean(DigitalOceanClass),
    /// A phoenixNAP server
    PhoenixNap(PhoenixNapClass),
    /// A Latitude.sh server
    Latitude(LatitudeClass),
    /// An AWS Spot instance
    Aws(AwsClass),
    /// A GCP Compute Engine VM
    Gcp(GcpClass),
}

impl ProviderClass {
    /// Returns the provider's name
    #[must_use]
    pub const fn name(&self) -> ProviderName {
        match self {
            Self::DigitalOcean(_) => ProviderName::DigitalOcean,
            Self::PhoenixNap(_) => ProviderName::PhoenixNap,
            Self::Latitude(_) => ProviderName::Latitude,
            Self::Aws(_) => ProviderName::Aws,
            Self::Gcp(_) => ProviderName::Gcp,
        }
    }

    /// Returns what the boot script records about the machine before the client's files:
    /// on AWS and GCP the instance type, zone and architecture read from instance metadata
    #[must_use]
    pub const fn machine_report(&self) -> MachineReport {
        match self {
            Self::DigitalOcean(_) | Self::PhoenixNap(_) | Self::Latitude(_) => MachineReport::None,
            Self::Aws(_) => MachineReport::Aws,
            Self::Gcp(_) => MachineReport::Gcp,
        }
    }

    /// Checks that a rendered boot script, in the form this provider sends it, fits the
    /// provider's user data limit
    ///
    /// # Errors
    ///
    /// Returns [`BootError::UserDataTooLarge`] when it does not.
    pub fn check_user_data(&self, script: &BootScript) -> Result<(), BootError> {
        match self {
            Self::DigitalOcean(_) | Self::PhoenixNap(_) => Ok(()),
            // Latitude.sh boots the script base64-encoded inside a cloud-config document
            Self::Latitude(_) => latitude::BootScript::shell(script.as_str())
                .map(drop)
                .map_err(|_| BootError::UserDataTooLarge),
            // EC2 takes at most 16 KiB of user data before its base64 encoding
            Self::Aws(_) => UserData::parse(script.as_str())
                .map(drop)
                .map_err(|_| BootError::UserDataTooLarge),
            // Compute Engine takes at most 256 KiB of startup-script metadata
            Self::Gcp(_) => GcpStartupScript::parse(script.as_str())
                .map(drop)
                .map_err(|_| BootError::UserDataTooLarge),
        }
    }
}

/// What one class of machine is and costs
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MachineClass {
    /// The provider and its machine
    pub provider: ProviderClass,
    /// The machine, per hour
    pub price_per_hour: MicroUsd,
    /// The price in whole cents per hour, the machine's weight in the hourly spend gate
    pub gate_units: PermitUnits,
    /// How the provider rounds a machine's life into billed time
    pub billing: Billing,
    /// The heartbeat window and this class's boot grace
    pub heartbeat: Heartbeat,
    /// The longest a machine of this class may live
    pub max_lifetime: Duration,
    /// Whether the class is above a configured spend cap, so every create of it is refused
    /// until a deploy raises that cap
    pub needs_raised_cap: bool,
}

/// How long a lease lives without a renew, fixed on a run when it is created
///
/// A run keeps the windows it was created with, so renews never read the configuration: a
/// bad config deploy cannot make every live lease lapse.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Heartbeat {
    ttl_secs: u64,
    boot_grace_secs: u64,
}

impl Heartbeat {
    /// Checks a heartbeat window and boot grace
    ///
    /// The window is at least [`MIN_HEARTBEAT_TTL`], and the boot grace at least the window
    /// and at most [`MAX_RUN_LIFETIME`].
    pub fn new(ttl: Duration, boot_grace: Duration) -> Result<Self, ConfigError> {
        if ttl < MIN_HEARTBEAT_TTL || ttl > MAX_RUN_LIFETIME {
            return Err(ConfigError::invalid(
                "heartbeat_ttl_secs",
                format!(
                    "must be from {} seconds through 168 hours",
                    MIN_HEARTBEAT_TTL.as_secs()
                ),
            ));
        }
        if boot_grace < ttl || boot_grace > MAX_RUN_LIFETIME {
            return Err(ConfigError::invalid(
                "boot_grace_secs",
                "must be from heartbeat_ttl_secs through 168 hours",
            ));
        }

        Ok(Self {
            ttl_secs: ttl.as_secs(),
            boot_grace_secs: boot_grace.as_secs(),
        })
    }

    /// How long a lease lives after a renew
    #[must_use]
    pub const fn ttl(self) -> Duration {
        Duration::from_secs(self.ttl_secs)
    }

    /// How long a new lease waits for its machine's first renew
    #[must_use]
    pub const fn boot_grace(self) -> Duration {
        Duration::from_secs(self.boot_grace_secs)
    }

    /// Returns the policy a lease of a class with `max_lifetime` starts under
    ///
    /// Both windows are cut to the class's lifetime: a run keeps the windows of the config it
    /// was created under, and a later config may shorten the class below them.
    pub fn lease_policy(self, max_lifetime: Duration) -> Result<LeasePolicy, LeaseError> {
        LeasePolicy::new(self.ttl().min(max_lifetime), max_lifetime)?
            .with_boot_grace(self.boot_grace().min(max_lifetime))
    }

    /// Returns the policy renews are checked against
    ///
    /// A renew uses only the heartbeat window, so it needs no class: a lease keeps working
    /// even if its class was removed from the configuration after the lease began.
    pub fn renew_policy(self) -> Result<LeasePolicy, LeaseError> {
        self.lease_policy(MAX_RUN_LIFETIME)
    }
}

impl Default for Heartbeat {
    fn default() -> Self {
        Self {
            ttl_secs: DEFAULT_HEARTBEAT_TTL.as_secs(),
            boot_grace_secs: DEFAULT_BOOT_GRACE.as_secs(),
        }
    }
}

/// The Worker's validated configuration
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MachinesConfig {
    /// The public base URL machines renew against, written into `lease.json`
    pub api_base: String,
    /// The latest run deadline, counted from the run's creation
    pub max_run_lifetime: Duration,
    /// The largest `max_machines` a run may ask for
    pub max_machines_per_run: u16,
    /// What one run may spend before its machines are released
    pub run_spend_cap: MicroUsd,
    /// The heartbeat window new runs take; each class adds its own boot grace
    pub heartbeat_ttl: Duration,
    /// The configured `HOURLY_SPEND_CAP_CENTS` the classes were checked against; the gate's
    /// override may hold it lower
    pub hourly_spend_cap: CapacityLimit,
    gcp_launch: Option<GcpLaunch>,
    classes: BTreeMap<ClassName, MachineClass>,
    apps: BTreeMap<AppName, BTreeSet<ClassName>>,
}

/// Why an app may not use a class
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnknownClass;

impl MachinesConfig {
    /// Parses and checks `MACHINES_CONFIG` alone against the configured hourly spend cap,
    /// refusing a config that names `class_vars`
    pub fn parse(json: &str, hourly_cap: CapacityLimit) -> Result<Self, ConfigError> {
        Self::parse_with_vars(json, hourly_cap, |_| None)
    }

    /// Parses and checks `MACHINES_CONFIG` with the classes of every variable its
    /// `class_vars` names, which `var` returns as JSON text, or `None` when it is not set,
    /// against the configured hourly spend cap in cents per hour
    pub fn parse_with_vars(
        json: &str,
        hourly_cap: CapacityLimit,
        var: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        let mut raw: RawConfig =
            serde_json::from_str(json).map_err(|error| ConfigError::Json(error.to_string()))?;
        let class_vars = std::mem::take(&mut raw.class_vars);
        for name in &class_vars {
            add_class_var(&mut raw.classes.0, &class_vars, name, &var)?;
        }

        if !raw.api_base.starts_with("https://") || raw.api_base.ends_with('/') {
            return Err(ConfigError::invalid(
                "api_base",
                "must be an https URL without a trailing slash",
            ));
        }
        let max_run_lifetime = hours("max_run_hours", raw.max_run_hours)?;
        if raw.max_machines_per_run == 0 {
            return Err(ConfigError::invalid(
                "max_machines_per_run",
                "must be positive",
            ));
        }
        let run_spend_cap = MicroUsd::parse_dollars(&raw.run_spend_cap_usd)
            .map_err(|error| ConfigError::invalid("run_spend_cap_usd", error))?;
        let heartbeat_ttl = raw
            .heartbeat_ttl_secs
            .map_or(DEFAULT_HEARTBEAT_TTL, Duration::from_secs);
        // checked on its own so a bad window is named even with no class to carry it
        let digitalocean_boot_grace = raw
            .boot_grace_secs
            .map_or(DEFAULT_BOOT_GRACE, Duration::from_secs);
        Heartbeat::new(heartbeat_ttl, digitalocean_boot_grace)?;
        let aws_launch = raw
            .aws_launch
            .into_iter()
            .map(|(region, launch)| {
                let launch = aws_launch(&region, launch)?;
                let region = AwsRegion::parse(region.as_str()).map_err(|error| {
                    ConfigError::invalid(format!("aws_launch.{region}"), error.message())
                })?;
                Ok((region, launch))
            })
            .collect::<Result<BTreeMap<_, _>, ConfigError>>()?;
        let gcp_launch = raw.gcp_launch.map(gcp_launch).transpose()?;
        let defaults = ClassDefaults {
            heartbeat_ttl,
            digitalocean_boot_grace,
            aws_launch: &aws_launch,
            gcp_launch: gcp_launch.as_ref(),
            caps: Caps {
                hourly: hourly_cap,
                run: run_spend_cap,
            },
        };

        let classes = raw
            .classes
            .0
            .into_iter()
            .map(|(name, class)| {
                let class = machine_class(&name, class, defaults)?;
                Ok((name, class))
            })
            .collect::<Result<BTreeMap<_, _>, ConfigError>>()?;
        let apps = raw
            .apps
            .into_iter()
            .map(|(app, allowed)| {
                if let Some(missing) = allowed.classes.iter().find(|c| !classes.contains_key(*c)) {
                    return Err(ConfigError::invalid(
                        format!("apps.{app}.classes"),
                        format!("{missing} is not a configured class"),
                    ));
                }
                Ok((app, allowed.classes))
            })
            .collect::<Result<_, _>>()?;

        Ok(Self {
            api_base: raw.api_base,
            max_run_lifetime,
            max_machines_per_run: raw.max_machines_per_run,
            run_spend_cap,
            heartbeat_ttl,
            hourly_spend_cap: hourly_cap,
            gcp_launch,
            classes,
            apps,
        })
    }

    /// Returns the pinned GCP launch configuration, when `gcp_launch` is set
    #[must_use]
    pub const fn gcp_launch(&self) -> Option<&GcpLaunch> {
        self.gcp_launch.as_ref()
    }

    /// Returns every provider some class uses
    #[must_use]
    pub fn providers(&self) -> BTreeSet<ProviderName> {
        self.classes
            .values()
            .map(|class| class.provider.name())
            .collect()
    }

    /// Returns every AWS region some class launches in
    #[must_use]
    pub fn aws_regions(&self) -> BTreeSet<&AwsRegion> {
        self.classes
            .values()
            .filter_map(|class| match &class.provider {
                ProviderClass::Aws(aws) => Some(&aws.region),
                _ => None,
            })
            .collect()
    }

    /// Returns every class, by name
    #[must_use]
    pub const fn classes(&self) -> &BTreeMap<ClassName, MachineClass> {
        &self.classes
    }

    /// Returns the classes each app may use, by app
    #[must_use]
    pub const fn apps(&self) -> &BTreeMap<AppName, BTreeSet<ClassName>> {
        &self.apps
    }

    /// Returns the class when `app` may use it
    pub fn class_for(
        &self,
        app: &AppName,
        class: &ClassName,
    ) -> Result<&MachineClass, UnknownClass> {
        let allowed = self
            .apps
            .get(app)
            .is_some_and(|classes| classes.contains(class));
        if !allowed {
            return Err(UnknownClass);
        }

        self.classes.get(class).ok_or(UnknownClass)
    }
}

fn hours(field: &str, value: u64) -> Result<Duration, ConfigError> {
    let duration = Duration::from_secs(value.saturating_mul(HOUR));
    if value == 0 || duration > MAX_RUN_LIFETIME {
        return Err(ConfigError::invalid(
            field,
            "must be from 1 through 168 hours",
        ));
    }

    Ok(duration)
}

/// Adds the classes of the variable `name`, one of `class_vars`, to `classes`
fn add_class_var(
    classes: &mut BTreeMap<ClassName, Value>,
    class_vars: &[String],
    name: &str,
    var: impl Fn(&str) -> Option<String>,
) -> Result<(), ConfigError> {
    let field = || format!("class_vars.{name}");
    let named = name
        .strip_prefix(CLASS_VAR_PREFIX)
        .is_some_and(|rest| !rest.is_empty());
    if !named {
        return Err(ConfigError::invalid(
            field(),
            format!("must be a variable name starting with {CLASS_VAR_PREFIX}"),
        ));
    }
    if class_vars.iter().filter(|other| *other == name).count() > 1 {
        return Err(ConfigError::invalid(field(), "is named twice"));
    }
    let json = var(name).ok_or_else(|| ConfigError::invalid(field(), "is not set"))?;
    let UniqueClasses(more) =
        serde_json::from_str(&json).map_err(|error| ConfigError::invalid(field(), error))?;
    for (class, value) in more {
        if classes.contains_key(&class) {
            return Err(ConfigError::invalid(
                field(),
                format!("{class} is configured twice"),
            ));
        }
        classes.insert(class, value);
    }

    Ok(())
}

/// What a class takes from the configuration's top level
#[derive(Clone, Copy)]
struct ClassDefaults<'a> {
    heartbeat_ttl: Duration,
    digitalocean_boot_grace: Duration,
    aws_launch: &'a BTreeMap<AwsRegion, AwsLaunch>,
    gcp_launch: Option<&'a GcpLaunch>,
    caps: Caps,
}

/// The spend caps every class must fit unless it says it needs them raised
#[derive(Clone, Copy)]
struct Caps {
    /// `HOURLY_SPEND_CAP_CENTS`, in the gate's cents per hour
    hourly: CapacityLimit,
    /// `run_spend_cap_usd`
    run: MicroUsd,
}

impl Caps {
    /// Names each cap the class is above, empty when it fits both
    fn exceeded(self, price_per_hour: MicroUsd, gate_units: PermitUnits) -> Vec<String> {
        let mut exceeded = Vec::new();
        if gate_units.get() > self.hourly.get() {
            exceeded.push(format!("HOURLY_SPEND_CAP_CENTS {}", self.hourly.get()));
        }
        if price_per_hour > self.run {
            exceeded.push(format!("run_spend_cap_usd {}", self.run));
        }
        exceeded
    }
}

/// What every AWS class of one region launches with
struct AwsLaunch {
    zones: Locations<AwsZone>,
    // at most one per architecture
    images: Vec<LaunchImage>,
    // left out of every class of the region, on top of the class's own exclude_types
    excluded: Vec<TypePattern>,
    launch_template: LaunchTemplate,
}

fn aws_launch(region: &str, raw: RawAwsLaunch) -> Result<AwsLaunch, ConfigError> {
    let field = |key: &str| format!("aws_launch.{region}.{key}");
    let invalid = |key: &str| {
        let field = field(key);
        move |error: cloudlease_provider::error::ProviderError| {
            ConfigError::invalid(field, error.message())
        }
    };

    let zones = raw
        .zones
        .into_iter()
        .map(|zone| {
            // a fleet goes to the region's endpoint, which knows no other region's zones, so a
            // zone copied from another region would fail every launch of every class here
            let in_region = zone.zone.strip_prefix(region).is_some_and(|letter| {
                letter.len() == 1 && letter.bytes().all(|b| b.is_ascii_lowercase())
            });
            if !in_region {
                return Err(ConfigError::invalid(
                    field("zones"),
                    format!("{} is not a lettered zone of {region}", zone.zone),
                ));
            }
            Ok(AwsZone {
                zone: AvailabilityZone::parse(zone.zone).map_err(invalid("zones"))?,
                subnet_id: SubnetId::parse(zone.subnet_id).map_err(invalid("zones"))?,
            })
        })
        .collect::<Result<Vec<_>, ConfigError>>()?;
    let zones =
        Locations::new(zones).map_err(|error| ConfigError::invalid(field("zones"), error))?;
    if raw.images.is_empty() {
        return Err(ConfigError::invalid(
            field("images"),
            "must name an image for x86_64, arm64 or both",
        ));
    }
    let images = raw
        .images
        .into_iter()
        .map(|(architecture, image)| {
            let field = field(&format!("images.{architecture}"));
            let root_device_name = image
                .root_device_name
                .unwrap_or_else(|| UBUNTU_ROOT_DEVICE.to_owned());
            if !root_device_name.starts_with("/dev/") {
                return Err(ConfigError::invalid(
                    format!("{field}.root_device_name"),
                    "must be a device path such as /dev/sda1",
                ));
            }
            Ok(LaunchImage {
                architecture,
                image_id: AmiId::parse(image.image_id).map_err(|error| {
                    ConfigError::invalid(format!("{field}.image_id"), error.message())
                })?,
                root_device_name,
            })
        })
        .collect::<Result<Vec<_>, ConfigError>>()?;

    let excluded = raw
        .exclude_types
        .iter()
        .map(|pattern| TypePattern::parse(pattern))
        .collect::<Result<_, _>>()
        .map_err(|error| ConfigError::invalid(field("exclude_types"), error))?;

    Ok(AwsLaunch {
        zones,
        images,
        excluded,
        launch_template: LaunchTemplate {
            id: LaunchTemplateId::parse(raw.launch_template_id)
                .map_err(invalid("launch_template_id"))?,
            // a number only: `$Latest` would let a template edit change running deployments
            version: NonZeroU32::new(raw.launch_template_version).ok_or_else(|| {
                ConfigError::invalid(field("launch_template_version"), "must be at least 1")
            })?,
        },
    })
}

fn machine_class(
    name: &ClassName,
    raw: Value,
    defaults: ClassDefaults<'_>,
) -> Result<MachineClass, ConfigError> {
    let field = |key: &str| format!("classes.{name}.{key}");
    let Value::Object(mut raw) = raw else {
        return Err(ConfigError::invalid(
            format!("classes.{name}"),
            "must be an object",
        ));
    };
    let provider = match raw.remove("provider") {
        None => ProviderName::DigitalOcean,
        Some(value) => ProviderName::deserialize(value).map_err(|_| {
            ConfigError::invalid(
                field("provider"),
                "must be digitalocean, phoenixnap, latitude, aws or gcp",
            )
        })?,
    };
    // the common fields are split off, so each part is checked for unknown fields alone
    let common = COMMON_FIELDS
        .iter()
        .filter_map(|key| raw.remove_entry(*key))
        .collect();
    let common: RawCommon = parse_class(name, Value::Object(common))?;
    let max_lifetime = hours(&field("max_hours"), common.max_hours)?;
    let raw = Value::Object(raw);

    let (provider, billing, boot_grace) = match provider {
        ProviderName::DigitalOcean => (
            ProviderClass::DigitalOcean(digitalocean_class(name, parse_class(name, raw)?)?),
            Billing::DIGITALOCEAN,
            defaults.digitalocean_boot_grace,
        ),
        ProviderName::PhoenixNap => (
            ProviderClass::PhoenixNap(phoenixnap_class(name, parse_class(name, raw)?)?),
            Billing::PHOENIXNAP,
            PHOENIXNAP_BOOT_GRACE,
        ),
        ProviderName::Latitude => (
            ProviderClass::Latitude(latitude_class(name, parse_class(name, raw)?)?),
            Billing::LATITUDE,
            LATITUDE_BOOT_GRACE,
        ),
        ProviderName::Aws => (
            ProviderClass::Aws(aws_class(
                name,
                parse_class(name, raw)?,
                defaults.aws_launch,
            )?),
            Billing::AWS,
            AWS_BOOT_GRACE,
        ),
        ProviderName::Gcp => {
            let (class, boot_grace) = gcp_class(
                name,
                parse_class(name, raw)?,
                defaults.gcp_launch,
                defaults.heartbeat_ttl,
                max_lifetime,
            )?;
            (ProviderClass::Gcp(class), Billing::GCP, boot_grace)
        }
    };

    let price_per_hour = MicroUsd::parse_dollars(&common.price_per_hour_usd)
        .map_err(|error| ConfigError::invalid(field("price_per_hour_usd"), error))?;
    if price_per_hour == MicroUsd::ZERO {
        return Err(ConfigError::invalid(
            field("price_per_hour_usd"),
            "must be positive",
        ));
    }
    if let ProviderClass::Aws(aws) = &provider {
        let cap = MicroUsd::parse_dollars(aws.spot_max_price.as_str())
            .map_err(|error| ConfigError::invalid(field("spot_max_price_usd"), error))?;
        // EC2 may pick any pool at up to the cap, and the root volume, the public IPv4 address
        // and a burstable type's surplus credits bill on top, so a lower price would let AWS
        // bill more than the run's spend shows
        let least = cap
            .saturating_add(aws_overhead_per_hour(aws.root_volume))
            .saturating_add(aws.surplus_credits_per_hour);
        if price_per_hour < least {
            let burstable = if aws.surplus_credits_per_hour > MicroUsd::ZERO {
                ", the root volume, the public IPv4 address and a burstable type's surplus \
                 credits"
            } else {
                " plus the root volume and public IPv4 address"
            };
            return Err(ConfigError::invalid(
                field("price_per_hour_usd"),
                format!("must be at least {least}: spot_max_price_usd{burstable}"),
            ));
        }
    }
    let gate_units = price_per_hour
        .cents_per_hour()
        .map_err(|error| ConfigError::invalid(field("price_per_hour_usd"), error))?;
    // a class above a cap answers spend_cap_reached on every create, so the config must say
    // so, and a stale mark would hide that the class launches
    let exceeded = defaults.caps.exceeded(price_per_hour, gate_units);
    match (exceeded.is_empty(), common.needs_raised_cap) {
        (false, false) => {
            return Err(ConfigError::invalid(
                field("price_per_hour_usd"),
                format!(
                    "{price_per_hour} an hour is above {}; raise the cap or set \
                     needs_raised_cap",
                    exceeded.join(" and ")
                ),
            ));
        }
        (true, true) => {
            return Err(ConfigError::invalid(
                field("needs_raised_cap"),
                format!(
                    "{price_per_hour} an hour fits HOURLY_SPEND_CAP_CENTS {} and \
                     run_spend_cap_usd {}; remove the mark",
                    defaults.caps.hourly.get(),
                    defaults.caps.run
                ),
            ));
        }
        _ => {}
    }
    let heartbeat = Heartbeat::new(defaults.heartbeat_ttl, boot_grace)?;

    let class = MachineClass {
        provider,
        price_per_hour,
        gate_units,
        billing,
        heartbeat,
        max_lifetime,
        needs_raised_cap: common.needs_raised_cap,
    };
    heartbeat
        .lease_policy(class.max_lifetime)
        .map_err(|error| ConfigError::invalid(field("max_hours"), error))?;

    Ok(class)
}

fn parse_class<T: DeserializeOwned>(name: &ClassName, raw: Value) -> Result<T, ConfigError> {
    serde_json::from_value(raw)
        .map_err(|error| ConfigError::invalid(format!("classes.{name}"), error))
}

fn digitalocean_class(
    name: &ClassName,
    raw: RawDigitalOceanClass,
) -> Result<DigitalOceanClass, ConfigError> {
    let field = |key: &str| format!("classes.{name}.{key}");
    let slug = |key: &str, value: String| {
        Slug::parse(value).map_err(|error| ConfigError::invalid(field(key), error))
    };

    let image = match raw.image.parse::<u64>().ok().and_then(NonZeroU64::new) {
        Some(id) => DropletImage::Id(id),
        None => DropletImage::Slug(slug("image", raw.image)?),
    };

    Ok(DigitalOceanClass {
        region: slug("region", raw.region)?,
        size: slug("size", raw.size)?,
        image,
        ssh_key_ids: raw.ssh_key_ids,
    })
}

fn phoenixnap_class(
    name: &ClassName,
    raw: RawPhoenixNapClass,
) -> Result<PhoenixNapClass, ConfigError> {
    let field = |key: &str| format!("classes.{name}.{key}");

    let locations = raw
        .locations
        .into_iter()
        .map(|location| {
            Location::parse(location)
                .map_err(|error| ConfigError::invalid(field("locations"), error))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let ssh_key_ids = raw
        .ssh_key_ids
        .into_iter()
        .map(|id| {
            ResourceId::parse(id).map_err(|error| ConfigError::invalid(field("ssh_key_ids"), error))
        })
        .collect::<Result<_, _>>()?;
    let ssh_key_ids = SshKeyIds::new(ssh_key_ids)
        .map_err(|error| ConfigError::invalid(field("ssh_key_ids"), error))?;

    Ok(PhoenixNapClass {
        server_type: ServerType::parse(raw.server_type)
            .map_err(|error| ConfigError::invalid(field("server_type"), error))?,
        locations: Locations::new(locations)
            .map_err(|error| ConfigError::invalid(field("locations"), error))?,
        os: OsImage::parse(raw.os).map_err(|error| ConfigError::invalid(field("os"), error))?,
        ssh_key_ids,
    })
}

fn latitude_class(name: &ClassName, raw: RawLatitudeClass) -> Result<LatitudeClass, ConfigError> {
    let field = |key: &str| format!("classes.{name}.{key}");
    let slug = |key: &str, value: String| {
        latitude::Slug::parse(value).map_err(|error| ConfigError::invalid(field(key), error))
    };

    let sites = raw
        .sites
        .into_iter()
        .map(|site| slug("sites", site))
        .collect::<Result<Vec<_>, _>>()?;
    let ssh_key_ids = raw
        .ssh_key_ids
        .into_iter()
        .map(|id| {
            ResourceId::parse(id).map_err(|error| ConfigError::invalid(field("ssh_key_ids"), error))
        })
        .collect::<Result<_, _>>()?;

    Ok(LatitudeClass {
        plan: slug("plan", raw.plan)?,
        sites: Locations::new(sites)
            .map_err(|error| ConfigError::invalid(field("sites"), error))?,
        operating_system: slug("operating_system", raw.operating_system)?,
        ssh_key_ids,
    })
}

fn aws_class(
    name: &ClassName,
    raw: RawAwsClass,
    launches: &BTreeMap<AwsRegion, AwsLaunch>,
) -> Result<AwsClass, ConfigError> {
    let field = |key: &str| format!("classes.{name}.{key}");
    let invalid = |key: &str| {
        let field = field(key);
        move |error: cloudlease_provider::error::ProviderError| {
            ConfigError::invalid(field, error.message())
        }
    };

    let region = AwsRegion::parse(raw.region).map_err(invalid("region"))?;
    let launch = launches.get(&region).ok_or_else(|| {
        ConfigError::invalid(
            field("region"),
            format!("aws_launch has no entry for {}", region.as_str()),
        )
    })?;
    let requirements = requirements(raw.requirements, &launch.excluded)
        .map_err(|error| ConfigError::invalid(field("requirements"), error))?;
    let expansion = Catalog::for_region(&region)
        .and_then(|catalog| catalog.pools(&requirements, launch.zones.as_slice(), &launch.images))
        .map_err(|error| ConfigError::invalid(field("requirements"), error))?;
    let pools = LaunchPools::new(expansion.pools).map_err(invalid("requirements"))?;
    // gp3 allows up to 65,536 GiB, above any u16, so only the floor needs a check
    let root_volume_gib = NonZeroU16::new(raw.root_volume_gib)
        .filter(|size| size.get() >= MIN_ROOT_VOLUME_GIB)
        .ok_or_else(|| {
            ConfigError::invalid(
                field("root_volume_gib"),
                format!("must be at least {MIN_ROOT_VOLUME_GIB}"),
            )
        })?;
    let root_volume = match (raw.root_volume_iops, raw.root_volume_throughput_mibps) {
        (None, None) => Gp3RootVolume::baseline(root_volume_gib),
        (Some(iops), Some(throughput_mibps)) => Gp3Performance::new(iops, throughput_mibps)
            .and_then(|performance| Gp3RootVolume::provisioned(root_volume_gib, performance))
            .map_err(|error| ConfigError::invalid(field(gp3_field(error)), error))?,
        (Some(_), None) => {
            return Err(ConfigError::invalid(
                field("root_volume_throughput_mibps"),
                "must be set with root_volume_iops; 125 is gp3's baseline",
            ));
        }
        (None, Some(_)) => {
            return Err(ConfigError::invalid(
                field("root_volume_iops"),
                "must be set with root_volume_throughput_mibps; 3000 is gp3's baseline",
            ));
        }
    };

    Ok(AwsClass {
        region,
        requirements,
        pools,
        surplus_credits_per_hour: expansion.surplus_credits_per_hour,
        root_volume,
        launch_template: launch.launch_template.clone(),
        spot_max_price: SpotMaxPrice::parse(raw.spot_max_price_usd)
            .map_err(invalid("spot_max_price_usd"))?,
    })
}

fn gcp_launch(raw: RawGcpLaunch) -> Result<GcpLaunch, ConfigError> {
    let field = |key: &str| format!("gcp_launch.{key}");
    let invalid = |key: &str| {
        let field = field(key);
        move |error: cloudlease_provider::error::ProviderError| {
            ConfigError::invalid(field, error.message())
        }
    };

    let project = GcpProjectId::parse(raw.project).map_err(invalid("project"))?;
    let service_account_email = raw
        .service_account_email
        .map(|email| {
            let email =
                GcpServiceAccountEmail::parse(email).map_err(invalid("service_account_email"))?;
            if !email.belongs_to(&project) {
                return Err(ConfigError::invalid(
                    field("service_account_email"),
                    format!("must belong to project {}", project.as_str()),
                ));
            }
            Ok(email)
        })
        .transpose()?;
    // accept either a bare VPC name or the partial GCE path `global/networks/<name>` that
    // `infra/gcp-machines` outputs; stripping once rejects `projects/...` and nested paths
    let network_name = raw
        .network
        .strip_prefix("global/networks/")
        .unwrap_or(&raw.network);
    let network = GcpNetworkName::parse(network_name).map_err(invalid("network"))?;
    let subnetwork = raw
        .subnetwork
        .map(|name| GcpNetworkName::parse(name).map_err(invalid("subnetwork")))
        .transpose()?;
    let vm_service_account = raw
        .vm_service_account
        .map(|email| {
            let email =
                GcpServiceAccountEmail::parse(email).map_err(invalid("vm_service_account"))?;
            if !email.belongs_to(&project) {
                return Err(ConfigError::invalid(
                    field("vm_service_account"),
                    format!("must belong to project {}", project.as_str()),
                ));
            }
            Ok(email)
        })
        .transpose()?;
    let image = raw
        .image
        .map(|image| GcpImageRef::parse(image).map_err(invalid("image")))
        .transpose()?;
    let boot_disk_type = raw.boot_disk_type.map(RawGcpDiskType::default_disk_type);

    Ok(GcpLaunch {
        project,
        service_account_email,
        network,
        subnetwork,
        vm_service_account,
        external_ip: raw.external_ip,
        image,
        boot_disk_type,
    })
}

fn gcp_class(
    name: &ClassName,
    raw: RawGcpClass,
    launch: Option<&GcpLaunch>,
    heartbeat_ttl: Duration,
    max_lifetime: Duration,
) -> Result<(GcpClass, Duration), ConfigError> {
    let field = |key: &str| format!("classes.{name}.{key}");
    let invalid = |key: &str| {
        let field = field(key);
        move |error: cloudlease_provider::error::ProviderError| {
            ConfigError::invalid(field, error.message())
        }
    };

    let launch = launch.ok_or_else(|| {
        ConfigError::invalid(
            field("provider"),
            "gcp_launch must be configured for gcp classes",
        )
    })?;
    let machine_type = GcpMachineType::parse(raw.machine_type).map_err(invalid("machine_type"))?;
    let zones = raw
        .zones
        .into_iter()
        .map(|zone| GcpZone::parse(zone).map_err(invalid("zones")))
        .collect::<Result<Vec<_>, _>>()?;
    let zones = GcpZones::new(zones).map_err(invalid("zones"))?;

    let provisioning = match (raw.provisioning, raw.flex_queue_secs) {
        (RawGcpProvisioning::Spot, None) => GcpProvisioningModel::Spot,
        (RawGcpProvisioning::OnDemand, None) => GcpProvisioningModel::OnDemand,
        (RawGcpProvisioning::Spot | RawGcpProvisioning::OnDemand, Some(_)) => {
            return Err(ConfigError::invalid(
                field("flex_queue_secs"),
                "is allowed only when provisioning is flex_start",
            ));
        }
        (RawGcpProvisioning::FlexStart, None | Some(0)) => {
            GcpProvisioningModel::FlexStart(GcpFlexQueue::IMMEDIATE)
        }
        (RawGcpProvisioning::FlexStart, Some(seconds)) => {
            let queue = GcpFlexQueue::new(Duration::from_secs(u64::from(seconds)))
                .map_err(invalid("flex_queue_secs"))?;
            GcpProvisioningModel::FlexStart(queue)
        }
    };

    if let GcpProvisioningModel::FlexStart(queue) = provisioning {
        let queue_duration = Duration::from_secs(u64::from(queue.as_secs()));
        // admission rounds `now_millis` up to the next second before subtracting from the
        // floor-rounded ceiling, so require a 1-second margin above the minimum run duration
        let minimum = queue_duration
            .saturating_add(MIN_FLEX_RUN_DURATION)
            .saturating_add(Duration::from_secs(1));
        if max_lifetime < minimum {
            return Err(ConfigError::invalid(
                field("max_hours"),
                format!(
                    "must leave more than {} minutes after flex_queue_secs ({} seconds)",
                    MIN_FLEX_RUN_DURATION.as_secs() / 60,
                    queue.as_secs()
                ),
            ));
        }
    }

    let accelerator = raw
        .accelerator
        .map(|acc| {
            Ok(GcpAccelerator {
                accelerator_type: GcpAcceleratorType::parse(acc.accelerator_type)
                    .map_err(invalid("accelerator.type"))?,
                count: acc.count,
            })
        })
        .transpose()?;
    let source_image = match raw.image {
        Some(image) => GcpImageRef::parse(image).map_err(invalid("image"))?,
        None => launch.image.clone().ok_or_else(|| {
            ConfigError::invalid(field("image"), "must be set on the class or in gcp_launch")
        })?,
    };

    let base_disk_type = raw
        .boot_disk_type
        .map(RawGcpDiskType::default_disk_type)
        .or(launch.boot_disk_type)
        .unwrap_or(GcpDiskType::PdBalanced);
    let disk_type = match (
        base_disk_type,
        raw.boot_disk_iops,
        raw.boot_disk_throughput_mibps,
    ) {
        (GcpDiskType::HyperdiskBalanced(_), iops, throughput) => {
            GcpDiskType::HyperdiskBalanced(GcpHyperdiskPerformance {
                provisioned_iops: iops.map(NonZeroU32::get),
                provisioned_throughput_mibps: throughput.map(NonZeroU32::get),
            })
        }
        (_, Some(_), _) => {
            return Err(ConfigError::invalid(
                field("boot_disk_iops"),
                "is allowed only when boot_disk_type is hyperdisk-balanced",
            ));
        }
        (_, _, Some(_)) => {
            return Err(ConfigError::invalid(
                field("boot_disk_throughput_mibps"),
                "is allowed only when boot_disk_type is hyperdisk-balanced",
            ));
        }
        (disk_type, None, None) => disk_type,
    };
    let boot_disk =
        GcpBootDisk::new(raw.boot_disk_gib, disk_type).map_err(invalid("boot_disk_gib"))?;

    if raw.local_ssd_count > MAX_GCP_LOCAL_SSDS {
        return Err(ConfigError::invalid(
            field("local_ssd_count"),
            format!("must be at most {MAX_GCP_LOCAL_SSDS}"),
        ));
    }

    let queue_wait = provisioning.queue().map_or(Duration::ZERO, |queue| {
        Duration::from_secs(u64::from(queue.as_secs()))
    });
    let boot_grace = match raw.boot_grace_secs {
        Some(seconds) => {
            let grace = Duration::from_secs(seconds);
            let min_grace = queue_wait.saturating_add(heartbeat_ttl);
            if !queue_wait.is_zero() && grace < min_grace {
                return Err(ConfigError::invalid(
                    field("boot_grace_secs"),
                    format!(
                        "must be at least {} seconds to cover flex_queue_secs plus heartbeat_ttl_secs",
                        min_grace.as_secs()
                    ),
                ));
            }
            grace
        }
        None => {
            let base = if queue_wait.is_zero() {
                GCP_BOOT_GRACE
            } else {
                GCP_BOOT_GRACE.max(heartbeat_ttl)
            };
            base.saturating_add(queue_wait)
        }
    };

    Ok((
        GcpClass {
            project: launch.project.clone(),
            service_account_email: launch.service_account_email.clone(),
            machine_type,
            zones,
            provisioning,
            accelerator,
            source_image,
            boot_disk,
            local_ssd_count: raw.local_ssd_count,
            network: GcpNetworkConfig {
                network: launch.network.clone(),
                subnetwork: launch.subnetwork.clone(),
                assign_public_ip: launch.external_ip,
                gvnic: raw.gvnic,
            },
            vm_service_account: launch.vm_service_account.clone(),
        },
        boot_grace,
    ))
}

fn requirements(
    raw: RawRequirements,
    region_excluded: &[TypePattern],
) -> Result<Requirements, RequirementsError> {
    let range = |raw: RawRange| Range::new(raw.min, raw.max);
    let local_storage = match raw.local_storage {
        None | Some(RawLocalStorage::Mode(RawStorageMode::Any)) => LocalStorage::Any,
        Some(RawLocalStorage::Mode(RawStorageMode::Excluded)) => LocalStorage::Excluded,
        Some(RawLocalStorage::Required(required)) => LocalStorage::Required {
            min_total_gb: required.min_total_gb,
        },
    };

    Requirements::new(RequirementsParts {
        architectures: raw.architectures,
        vcpus: range(raw.vcpus)?,
        memory_gib: raw.memory_gib.map_or(Range::new(0, None), range)?,
        local_storage,
        min_network_gbps: raw.min_network_gbps,
        burstable: raw.allow_burstable,
        bare_metal: raw.allow_bare_metal,
        accelerators: raw.allow_accelerators,
        excluded: raw
            .exclude_types
            .iter()
            .map(|pattern| TypePattern::parse(pattern))
            .chain(region_excluded.iter().cloned().map(Ok))
            .collect::<Result<_, _>>()?,
    })
}

/// Hours in a 28-day month: AWS prorates monthly prices by the second, so the shortest month
/// bills the most per hour
const SHORTEST_MONTH_HOURS: u64 = 672;

/// What an AWS machine costs per hour besides its instance, at us-east-1 list prices on
/// 2026-12-01, rounded up: its gp3 root at $0.08 per GiB-month, $0.005 per IOPS-month above
/// 3,000 and $0.04 per MiB/s-month above 125, and its public IPv4 address at $0.005 an hour
#[must_use]
pub fn aws_overhead_per_hour(root: Gp3RootVolume) -> MicroUsd {
    const GIB_MONTH: u64 = 80_000;
    const IOPS_MONTH: u64 = 5_000;
    const MIBPS_MONTH: u64 = 40_000;
    const PUBLIC_IPV4_HOUR: u64 = 5_000;

    let (iops, throughput_mibps) = root.performance().map_or((0, 0), |performance| {
        (
            u64::from(performance.iops().saturating_sub(3_000)),
            u64::from(performance.throughput_mibps().saturating_sub(125)),
        )
    });
    let monthly = u64::from(root.size_gib().get()) * GIB_MONTH
        + iops * IOPS_MONTH
        + throughput_mibps * MIBPS_MONTH;

    MicroUsd::new(monthly.div_ceil(SHORTEST_MONTH_HOURS) + PUBLIC_IPV4_HOUR)
}

/// The class field a gp3 limit is about
const fn gp3_field(error: Gp3Error) -> &'static str {
    match error {
        Gp3Error::IopsOutOfRange(_) | Gp3Error::IopsAboveSize { .. } => "root_volume_iops",
        Gp3Error::ThroughputOutOfRange(_) | Gp3Error::ThroughputAboveIops { .. } => {
            "root_volume_throughput_mibps"
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{collections::BTreeSet, time::Duration};

    use cloudlease_core::capacity::CapacityLimit;
    use serde_json::{Value, json};

    use super::{ConfigError, Heartbeat, MachinesConfig, ProviderClass, UnknownClass};
    use crate::{
        ids::{AppName, ClassName},
        money::{Billing, MicroUsd},
    };

    /// The hourly cap the sample config is checked against, $10 an hour
    pub(crate) fn hourly_cap() -> CapacityLimit {
        CapacityLimit::new(1000, u16::MAX).unwrap()
    }

    pub(crate) fn sample() -> Value {
        json!({
            "api_base": "https://machines.example.test",
            "max_run_hours": 24,
            "max_machines_per_run": 64,
            "run_spend_cap_usd": "25.00",
            "aws_launch": {
                "us-east-1": {
                    "zones": [
                        { "zone": "us-east-1a", "subnet_id": "subnet-0123456789abcdef0" },
                        { "zone": "us-east-1b", "subnet_id": "subnet-0123456789abcdef1" }
                    ],
                    "images": {
                        "x86_64": { "image_id": "ami-0123456789abcdef0" },
                        "arm64": {
                            "image_id": "ami-0123456789abcdef1",
                            "root_device_name": "/dev/sda1"
                        }
                    },
                    "launch_template_id": "lt-0123456789abcdef0",
                    "launch_template_version": 2
                }
            },
            "classes": {
                "do-c16": {
                    "region": "nyc3",
                    "size": "c-16",
                    "image": "ubuntu-24-04-x64",
                    "price_per_hour_usd": "0.50",
                    "max_hours": 12
                },
                "do-c16-image": {
                    "provider": "digitalocean",
                    "region": "nyc3",
                    "size": "c-16",
                    "image": "212345678",
                    "price_per_hour_usd": "0.514",
                    "max_hours": 12
                },
                "pnap-s2": {
                    "provider": "phoenixnap",
                    "server_type": "s2.c2.large",
                    "locations": ["SEA", "NLD"],
                    "os": "ubuntu/jammy",
                    "ssh_key_ids": ["5fa54d1e91867c03a0a7b4a4"],
                    "price_per_hour_usd": "0.40",
                    "max_hours": 12
                },
                "lat-m4": {
                    "provider": "latitude",
                    "plan": "m4-metal-medium",
                    "sites": ["DAL", "CHI"],
                    "operating_system": "ubuntu_24_04_x64_lts",
                    "price_per_hour_usd": "1.25",
                    "max_hours": 12
                },
                "aws-c8a": {
                    "provider": "aws",
                    "region": "us-east-1",
                    "requirements": {
                        "architectures": ["x86_64", "arm64"],
                        "vcpus": { "min": 16, "max": 16 },
                        "memory_gib": { "min": 32, "max": 32 },
                        "local_storage": "excluded"
                    },
                    "root_volume_gib": 150,
                    "spot_max_price_usd": "0.45",
                    "price_per_hour_usd": "0.48",
                    "max_hours": 12
                }
            },
            "apps": {
                "homebased": {
                    "classes": ["do-c16", "do-c16-image", "pnap-s2", "lat-m4", "aws-c8a"]
                }
            }
        })
    }

    #[test]
    fn a_valid_config_names_the_classes_each_app_may_use() {
        let config = MachinesConfig::parse(&sample().to_string(), hourly_cap()).unwrap();
        let homebased = AppName::parse("homebased").unwrap();
        let class = ClassName::parse("do-c16-image").unwrap();

        assert_eq!(config.heartbeat_ttl, Duration::from_secs(180));

        let droplet = config.class_for(&homebased, &class).unwrap();
        assert_eq!(droplet.gate_units.get(), 52);
        assert_eq!(droplet.heartbeat.boot_grace(), Duration::from_secs(480));
        assert_eq!(droplet.billing, Billing::DIGITALOCEAN);

        // a phoenixNAP class bills by the started hour and waits 20 minutes for its boot
        let pnap = config
            .class_for(&homebased, &ClassName::parse("pnap-s2").unwrap())
            .unwrap();
        assert_eq!(pnap.billing, Billing::PHOENIXNAP);
        assert_eq!(pnap.heartbeat.boot_grace(), Duration::from_secs(1_200));
        assert_eq!(pnap.heartbeat.ttl(), Duration::from_secs(180));
        let ProviderClass::PhoenixNap(server) = &pnap.provider else {
            panic!("pnap-s2 is a phoenixNAP class");
        };
        let locations: Vec<&str> = server
            .locations
            .as_slice()
            .iter()
            .map(|l| l.as_str())
            .collect();
        assert_eq!(locations, ["SEA", "NLD"]);

        // a Latitude.sh class bills by the hour for now and waits 15 minutes for its boot
        let lat = config
            .class_for(&homebased, &ClassName::parse("lat-m4").unwrap())
            .unwrap();
        assert_eq!(lat.billing, Billing::LATITUDE);
        assert_eq!(lat.heartbeat.boot_grace(), Duration::from_secs(900));
        assert_eq!(lat.gate_units.get(), 125);
        let ProviderClass::Latitude(server) = &lat.provider else {
            panic!("lat-m4 is a Latitude.sh class");
        };
        let sites: Vec<&str> = server.sites.as_slice().iter().map(|s| s.as_str()).collect();
        assert_eq!(sites, ["DAL", "CHI"]);

        // an AWS class bills per second, boots in 8 minutes and caps its Spot price
        let spot = config
            .class_for(&homebased, &ClassName::parse("aws-c8a").unwrap())
            .unwrap();
        assert_eq!(spot.billing, Billing::AWS);
        assert_eq!(spot.heartbeat.boot_grace(), Duration::from_secs(480));
        assert_eq!(spot.gate_units.get(), 48);
        let ProviderClass::Aws(instance) = &spot.provider else {
            panic!("aws-c8a is an AWS class");
        };
        assert_eq!(instance.spot_max_price.as_str(), "0.45");
        // every 16 vCPU, 32 GiB type without instance store in the committed catalog, in
        // both zones where offered, x86 and Graviton alike, each with its architecture's AMI
        let pools: Vec<_> = instance
            .pools
            .as_slice()
            .iter()
            .map(|pool| {
                format!(
                    "{}@{}@{}@{}",
                    pool.instance_type.as_str(),
                    pool.availability_zone.as_str(),
                    pool.subnet_id.as_str(),
                    pool.image.image_id.as_str()
                )
            })
            .collect();
        for expected in [
            "c8a.4xlarge@us-east-1a@subnet-0123456789abcdef0@ami-0123456789abcdef0",
            "c8a.4xlarge@us-east-1b@subnet-0123456789abcdef1@ami-0123456789abcdef0",
            "c7a.4xlarge@us-east-1b@subnet-0123456789abcdef1@ami-0123456789abcdef0",
            "c7i.4xlarge@us-east-1a@subnet-0123456789abcdef0@ami-0123456789abcdef0",
            "c7g.4xlarge@us-east-1a@subnet-0123456789abcdef0@ami-0123456789abcdef1",
            "c8g.4xlarge@us-east-1b@subnet-0123456789abcdef1@ami-0123456789abcdef1",
        ] {
            assert!(
                pools.iter().any(|pool| pool == expected),
                "{expected} in {pools:?}"
            );
        }
        // instance store, other sizes and burstable types never match
        for absent in [
            "c6id.4xlarge@",
            "c8a.2xlarge@",
            "m7a.4xlarge@",
            "t3.2xlarge@",
        ] {
            assert!(
                !pools.iter().any(|pool| pool.starts_with(absent)),
                "{absent}"
            );
        }
        assert!(pools.len() > 20 && pools.len() <= 300, "{}", pools.len());
        assert_eq!(instance.launch_template.id.as_str(), "lt-0123456789abcdef0");
        assert_eq!(instance.launch_template.version.get(), 2);
        let regions: Vec<&str> = config.aws_regions().iter().map(|r| r.as_str()).collect();
        assert_eq!(regions, ["us-east-1"]);
        assert_eq!(
            config.class_for(&AppName::parse("other").unwrap(), &class),
            Err(UnknownClass)
        );
        assert_eq!(
            config.class_for(&homebased, &ClassName::parse("do-gpu").unwrap()),
            Err(UnknownClass)
        );
    }

    #[test]
    fn classes_may_come_from_the_class_vars_the_config_names() {
        let homebased = AppName::parse("homebased").unwrap();
        let mut config = sample();
        let spot = config["classes"]
            .as_object_mut()
            .unwrap()
            .remove("aws-c8a")
            .unwrap();
        config["class_vars"] = json!(["MACHINES_CLASSES_AWS"]);
        let aws_var = json!({ "aws-c8a": spot }).to_string();
        let parse = |config: &Value, aws_var: &str| {
            MachinesConfig::parse_with_vars(&config.to_string(), hourly_cap(), |name| {
                assert_eq!(
                    name, "MACHINES_CLASSES_AWS",
                    "only named class vars are read"
                );
                Some(aws_var.to_owned())
            })
        };
        let refused_field = |result: Result<MachinesConfig, ConfigError>| match result {
            Err(ConfigError::Invalid { field, message }) => format!("{field}: {message}"),
            other => panic!("expected a refused field, got {other:?}"),
        };

        let merged = parse(&config, &aws_var).unwrap();
        let class = merged
            .class_for(&homebased, &ClassName::parse("aws-c8a").unwrap())
            .unwrap();
        assert_eq!(class.gate_units.get(), 48);
        assert_eq!(class.provider.name(), crate::provider::ProviderName::Aws);
        // the class var's classes are checked like any other
        assert!(parse(&config, r#"{"aws-c8a": {"provider": "aws"}}"#).is_err());

        assert_eq!(
            refused_field(MachinesConfig::parse(&config.to_string(), hourly_cap())),
            "class_vars.MACHINES_CLASSES_AWS: is not set"
        );
        // a class may be configured once only, wherever it is
        let mut twice = config.clone();
        twice["classes"]["aws-c8a"] = json!({ "size": "c-16" });
        assert_eq!(
            refused_field(parse(&twice, &aws_var)),
            "class_vars.MACHINES_CLASSES_AWS: aws-c8a is configured twice"
        );
        let mut repeated = config.clone();
        repeated["class_vars"] = json!(["MACHINES_CLASSES_AWS", "MACHINES_CLASSES_AWS"]);
        assert_eq!(
            refused_field(parse(&repeated, &aws_var)),
            "class_vars.MACHINES_CLASSES_AWS: is named twice"
        );
        // a secret is never read as classes, so its value cannot reach an error message
        let mut secret = config.clone();
        secret["class_vars"] = json!(["CLIENT_TOKENS"]);
        assert_eq!(
            refused_field(parse(&secret, &aws_var)),
            "class_vars.CLIENT_TOKENS: must be a variable name starting with MACHINES_CLASSES_"
        );
        assert!(parse(&config, r#"["aws-c8a"]"#).is_err());
        // and once only within one var's text, where a map would keep the second silently
        let doubled = format!(r#"{{"aws-c8a": {spot}, "aws-c8a": {spot}}}"#);
        assert!(
            refused_field(parse(&config, &doubled))
                .starts_with("class_vars.MACHINES_CLASSES_AWS: aws-c8a is configured twice"),
        );
        let doubled_config = config.to_string().replacen(
            r#""classes":{"#,
            r#""classes":{"do-s1":{},"do-s1":{},"#,
            1,
        );
        assert!(
            MachinesConfig::parse(&doubled_config, hourly_cap())
                .unwrap_err()
                .to_string()
                .contains("do-s1 is configured twice")
        );
    }

    #[test]
    fn a_burstable_aws_class_offers_t_types_and_prices_in_their_surplus_credits() {
        let homebased = AppName::parse("homebased").unwrap();
        let spot = ClassName::parse("aws-c8a").unwrap();
        let parse = |requirements: Value, price: &str| {
            let mut config = sample();
            let class = &mut config["classes"]["aws-c8a"];
            class["requirements"] = requirements;
            class["root_volume_gib"] = json!(50);
            class["spot_max_price_usd"] = json!("0.05");
            class["price_per_hour_usd"] = json!(price);
            MachinesConfig::parse(&config.to_string(), hourly_cap())
        };
        let two_vcpus = json!({
            "architectures": ["x86_64", "arm64"],
            "vcpus": { "min": 2, "max": 2 },
            "memory_gib": { "min": 4, "max": 8 },
            "local_storage": "excluded",
            "allow_burstable": true
        });

        // the max price of $0.05, a 50 GiB root and the public IPv4 address ($0.010953 an
        // hour), and both vCPUs of a t3 or t3a at $0.05 of surplus credits
        assert_eq!(
            parse(two_vcpus.clone(), "0.160952"),
            Err(ConfigError::Invalid {
                field: "classes.aws-c8a.price_per_hour_usd".to_owned(),
                message: "must be at least $0.17: spot_max_price_usd, the root volume, the \
                          public IPv4 address and a burstable type's surplus credits"
                    .to_owned()
            })
        );
        let config = parse(two_vcpus.clone(), "0.160953").unwrap();
        let ProviderClass::Aws(instance) = &config.class_for(&homebased, &spot).unwrap().provider
        else {
            panic!("aws-c8a is an AWS class");
        };
        let types: BTreeSet<&str> = instance
            .pools
            .as_slice()
            .iter()
            .map(|pool| pool.instance_type.as_str())
            .collect();
        for burstable in ["t3.medium", "t3a.large", "t4g.medium"] {
            assert!(types.contains(burstable), "{burstable} in {types:?}");
        }
        // the class's other bounds still hold: t3.small has 2 GiB, t3.xlarge 4 vCPUs
        assert!(!types.contains("t3.small") && !types.contains("t3.xlarge"));
        assert!(types.contains("c7g.large"), "{types:?}");
        // T2, T8i and T9g have no surplus credit rate here, so they never match
        assert!(
            !types.iter().any(|name| ["t2.", "t8i.", "t9g."]
                .iter()
                .any(|family| name.starts_with(family))),
            "{types:?}"
        );

        // the surplus counted is the matched types' own: 8 vCPUs and 32 GiB of Graviton only
        // is t4g.2xlarge at $0.04 each, $0.32, while x86 adds t3.2xlarge at $0.05 each, $0.40
        let surplus = |architectures: Value| {
            let requirements = json!({
                "architectures": architectures,
                "vcpus": { "min": 8, "max": 8 },
                "memory_gib": { "min": 32, "max": 32 },
                "allow_burstable": true
            });
            let config = parse(requirements, "1.00").unwrap();
            let ProviderClass::Aws(instance) =
                &config.class_for(&homebased, &spot).unwrap().provider
            else {
                panic!("aws-c8a is an AWS class");
            };
            instance.surplus_credits_per_hour
        };
        assert_eq!(surplus(json!(["arm64"])), MicroUsd::new(320_000));
        assert_eq!(surplus(json!(["x86_64", "arm64"])), MicroUsd::new(400_000));
        // and a class that leaves burstable types out counts none
        let mut fixed = two_vcpus;
        fixed["allow_burstable"] = json!(false);
        let config = parse(fixed, "0.07").unwrap();
        let ProviderClass::Aws(instance) = &config.class_for(&homebased, &spot).unwrap().provider
        else {
            panic!("aws-c8a is an AWS class");
        };
        assert_eq!(instance.surplus_credits_per_hour, MicroUsd::ZERO);
    }

    #[test]
    fn an_aws_class_may_provision_root_volume_iops_and_throughput_within_gp3_limits() {
        let homebased = AppName::parse("homebased").unwrap();
        let spot = ClassName::parse("aws-c8a").unwrap();
        let parse = |size: u16, iops: Value, throughput: Value| {
            let mut config = sample();
            let class = &mut config["classes"]["aws-c8a"];
            class["root_volume_gib"] = json!(size);
            class["root_volume_iops"] = iops;
            class["root_volume_throughput_mibps"] = throughput;
            // the max price of $0.45 plus up to $0.296667 an hour for a 1,200 GiB root at
            // 16,000 IOPS and 1,000 MiB/s and the public IPv4 address
            class["price_per_hour_usd"] = json!("0.75");
            MachinesConfig::parse(&config.to_string(), hourly_cap())
        };
        let root_volume = |config: &MachinesConfig| {
            let ProviderClass::Aws(instance) =
                &config.class_for(&homebased, &spot).unwrap().provider
            else {
                panic!("aws-c8a is an AWS class");
            };
            instance.root_volume
        };

        let scratch = parse(1_200, json!(16_000), json!(1_000)).unwrap();
        let mut underpriced = sample();
        let class = &mut underpriced["classes"]["aws-c8a"];
        class["root_volume_gib"] = json!(1_200);
        class["root_volume_iops"] = json!(16_000);
        class["root_volume_throughput_mibps"] = json!(1_000);
        class["price_per_hour_usd"] = json!("0.74");
        assert_eq!(
            MachinesConfig::parse(&underpriced.to_string(), hourly_cap()),
            Err(ConfigError::Invalid {
                field: "classes.aws-c8a.price_per_hour_usd".to_owned(),
                message: "must be at least $0.75: spot_max_price_usd plus the root volume and \
                          public IPv4 address"
                    .to_owned()
            })
        );
        let volume = root_volume(&scratch);
        assert_eq!(volume.size_gib().get(), 1_200);
        let performance = volume.performance().unwrap();
        assert_eq!(performance.iops(), 16_000);
        assert_eq!(performance.throughput_mibps(), 1_000);
        // a class that names neither stays at gp3's baseline
        let baseline = MachinesConfig::parse(&sample().to_string(), hourly_cap()).unwrap();
        assert_eq!(root_volume(&baseline).performance(), None);

        let refused_field =
            |size: u16, iops: Value, throughput: Value| match parse(size, iops, throughput) {
                Err(ConfigError::Invalid { field, .. }) => field,
                other => panic!("expected a refused field, got {other:?}"),
            };
        let iops = "classes.aws-c8a.root_volume_iops";
        let throughput = "classes.aws-c8a.root_volume_throughput_mibps";
        // 16,000 IOPS needs at least 32 GiB at 500 IOPS per GiB
        assert_eq!(refused_field(31, json!(16_000), json!(1_000)), iops);
        // 1,000 MiB/s needs at least 4,000 IOPS at 0.25 MiB/s per IOPS
        assert_eq!(refused_field(1_200, json!(3_999), json!(1_000)), throughput);
        assert_eq!(refused_field(1_200, json!(2_999), json!(125)), iops);
        assert_eq!(refused_field(1_200, json!(80_001), json!(2_000)), iops);
        assert_eq!(refused_field(1_200, json!(16_000), json!(124)), throughput);
        assert_eq!(
            refused_field(1_200, json!(16_000), json!(2_001)),
            throughput
        );
        // half a pair would lean on EC2's default for the other half
        assert_eq!(refused_field(1_200, json!(16_000), Value::Null), throughput);
        assert_eq!(refused_field(1_200, Value::Null, json!(1_000)), iops);
    }

    #[test]
    fn an_aws_class_is_refused_at_load_unless_it_meets_1_to_300_pools() {
        let refused = |requirements: Value| {
            let mut config = sample();
            config["classes"]["aws-c8a"]["requirements"] = requirements;
            match MachinesConfig::parse(&config.to_string(), hourly_cap()) {
                Err(ConfigError::Invalid { field, message }) => format!("{field}: {message}"),
                other => panic!("expected a refused class, got {other:?}"),
            }
        };
        let field = "classes.aws-c8a.requirements";

        // no current type has 4,096 vCPUs, so the class could never launch
        let none = refused(json!({ "architectures": ["x86_64"], "vcpus": { "min": 4096 } }));
        assert!(
            none.starts_with(&format!(
                "{field}: no current-generation Spot type in the us-east-1 catalog of "
            )) && none.ends_with("meets these requirements in us-east-1a, us-east-1b"),
            "{none}"
        );
        // 1 vCPU and up is most of the catalog, more than one launch may offer
        let all = refused(json!({ "architectures": ["x86_64", "arm64"], "vcpus": { "min": 1 } }));
        assert!(all.contains("a launch offers at most 300"), "{all}");
        // a 1 TB local SSD rules out every 16 vCPU, 32 GiB type
        let ssd = refused(json!({
            "architectures": ["x86_64", "arm64"],
            "vcpus": { "min": 16, "max": 16 },
            "memory_gib": { "min": 32, "max": 32 },
            "local_storage": { "min_total_gb": 1000 }
        }));
        assert!(ssd.contains("no current-generation Spot type"), "{ssd}");
        assert_eq!(
            refused(json!({ "architectures": [], "vcpus": { "min": 16 } })),
            format!("{field}: architectures must name x86_64, arm64 or both")
        );
        assert_eq!(
            refused(json!({ "architectures": ["x86_64"], "vcpus": { "min": 16, "max": 8 } })),
            format!("{field}: max must be at least min")
        );
        assert_eq!(
            refused(json!({ "architectures": ["x86_64"], "vcpus": { "min": 0, "max": 8 } })),
            format!("{field}: vcpus.min must be at least 1")
        );
        assert!(
            refused(json!({
                "architectures": ["x86_64"],
                "vcpus": { "min": 16 },
                "exclude_types": ["C5*"]
            }))
            .contains("\"C5*\" must be 1 to 30 lowercase letters")
        );

        // an architecture the region has no AMI for is refused, not silently dropped
        let mut x86_only = sample();
        x86_only["aws_launch"]["us-east-1"]["images"]
            .as_object_mut()
            .unwrap()
            .remove("arm64");
        assert_eq!(
            MachinesConfig::parse(&x86_only.to_string(), hourly_cap()),
            Err(ConfigError::Invalid {
                field: field.to_owned(),
                message: "architectures: arm64 has no image in aws_launch".to_owned()
            })
        );
        x86_only["classes"]["aws-c8a"]["requirements"]["architectures"] = json!(["x86_64"]);
        let x86 = MachinesConfig::parse(&x86_only.to_string(), hourly_cap()).unwrap();
        let homebased = AppName::parse("homebased").unwrap();
        let ProviderClass::Aws(class) = &x86
            .class_for(&homebased, &ClassName::parse("aws-c8a").unwrap())
            .unwrap()
            .provider
        else {
            panic!("aws-c8a is an AWS class");
        };
        assert!(
            class
                .pools
                .as_slice()
                .iter()
                .all(|pool| pool.image.image_id.as_str() == "ami-0123456789abcdef0")
        );

        // an excluded family is left out of the pools
        let mut no_c7a = sample();
        no_c7a["classes"]["aws-c8a"]["requirements"]["exclude_types"] = json!(["c7a.*", "*g.*"]);
        let config = MachinesConfig::parse(&no_c7a.to_string(), hourly_cap()).unwrap();
        let ProviderClass::Aws(class) = &config
            .class_for(&homebased, &ClassName::parse("aws-c8a").unwrap())
            .unwrap()
            .provider
        else {
            panic!("aws-c8a is an AWS class");
        };
        let names: Vec<_> = class
            .pools
            .as_slice()
            .iter()
            .map(|pool| pool.instance_type.as_str())
            .collect();
        assert!(names.contains(&"c8a.4xlarge"), "{names:?}");
        assert!(!names.contains(&"c7a.4xlarge"), "{names:?}");
        assert!(!names.contains(&"c7g.4xlarge"), "{names:?}");

        // a region's exclusions apply to every class of the region, on top of its own
        let mut no_c7i = no_c7a.clone();
        no_c7i["aws_launch"]["us-east-1"]["exclude_types"] = json!(["c7i*"]);
        let config = MachinesConfig::parse(&no_c7i.to_string(), hourly_cap()).unwrap();
        let ProviderClass::Aws(class) = &config
            .class_for(&homebased, &ClassName::parse("aws-c8a").unwrap())
            .unwrap()
            .provider
        else {
            panic!("aws-c8a is an AWS class");
        };
        let names: Vec<_> = class
            .pools
            .as_slice()
            .iter()
            .map(|pool| pool.instance_type.as_str())
            .collect();
        assert!(names.contains(&"c8a.4xlarge"), "{names:?}");
        assert!(!names.contains(&"c7i.4xlarge"), "{names:?}");
        assert!(!names.contains(&"c7a.4xlarge"), "{names:?}");
        no_c7i["aws_launch"]["us-east-1"]["exclude_types"] = json!(["X*"]);
        assert_eq!(
            MachinesConfig::parse(&no_c7i.to_string(), hourly_cap()),
            Err(ConfigError::Invalid {
                field: "aws_launch.us-east-1.exclude_types".to_owned(),
                message: "\"X*\" must be 1 to 30 lowercase letters, digits, `.`, `-` and `*`, such as c5* or *.metal*".to_owned()
            })
        );
    }

    #[test]
    fn a_config_with_any_bad_value_is_refused() {
        let broken = |path: &[&str], value: Value| {
            let mut config = sample();
            let mut target = &mut config;
            for key in &path[..path.len() - 1] {
                target = &mut target[*key];
            }
            target[path[path.len() - 1]] = value;
            MachinesConfig::parse(&config.to_string(), hourly_cap())
        };

        assert!(matches!(
            broken(&["api_base"], json!("http://plain.test")),
            Err(ConfigError::Invalid { .. })
        ));
        assert!(broken(&["max_run_hours"], json!(0)).is_err());
        assert!(broken(&["max_run_hours"], json!(169)).is_err());
        assert!(broken(&["run_spend_cap_usd"], json!("lots")).is_err());
        assert!(broken(&["classes", "do-c16", "price_per_hour_usd"], json!("0")).is_err());
        assert!(broken(&["classes", "do-c16", "price_per_hour_usd"], json!("700")).is_err());
        assert!(broken(&["classes", "do-c16", "size"], json!("C 16")).is_err());
        assert!(broken(&["classes", "do-c16", "surprise"], json!(1)).is_err());
        assert!(broken(&["apps", "homebased", "classes"], json!(["do-gpu"])).is_err());
        assert!(broken(&["classes", "do-c16", "provider"], json!("aws")).is_err());
        // a provider's fields do not fit another's class
        assert!(broken(&["classes", "do-c16", "provider"], json!("phoenixnap")).is_err());
        assert!(broken(&["classes", "pnap-s2", "region"], json!("nyc3")).is_err());
        assert!(broken(&["classes", "pnap-s2", "locations"], json!([])).is_err());
        assert!(broken(&["classes", "pnap-s2", "locations"], json!(["SEA", "SEA"])).is_err());
        assert!(broken(&["classes", "pnap-s2", "locations"], json!(["sea"])).is_err());
        assert!(broken(&["classes", "pnap-s2", "server_type"], json!("S2 C2")).is_err());
        // phoenixNAP refuses a Linux server with no SSH key
        assert!(broken(&["classes", "pnap-s2", "ssh_key_ids"], json!([])).is_err());
        // billing finer than phoenixNAP's hour would undercount
        assert!(broken(&["classes", "lat-m4", "sites"], json!(["DAL", "DAL"])).is_err());
        assert!(broken(&["classes", "lat-m4", "sites"], json!([])).is_err());
        assert!(broken(&["classes", "lat-m4", "plan"], json!("m4 metal")).is_err());
        assert!(broken(&["classes", "lat-m4", "locations"], json!(["DAL"])).is_err());
        // a Spot cap above the counted price would let EC2 bill more than the spend shows
        assert!(broken(&["classes", "aws-c8a", "spot_max_price_usd"], json!("0.49")).is_err());
        assert!(broken(&["classes", "aws-c8a", "spot_max_price_usd"], json!("0")).is_err());
        // a zone copied from another region is refused at load, not at every launch
        assert_eq!(
            broken(
                &["aws_launch", "us-east-1", "zones"],
                json!([{ "zone": "us-west-2a", "subnet_id": "subnet-0123456789abcdef0" }])
            ),
            Err(ConfigError::Invalid {
                field: "aws_launch.us-east-1.zones".to_owned(),
                message: "us-west-2a is not a lettered zone of us-east-1".to_owned()
            })
        );
        // and so would a price that leaves out the 150 GiB root ($0.017858 an hour in a
        // 28-day month) and the public IPv4 address ($0.005)
        assert_eq!(
            broken(
                &["classes", "aws-c8a", "price_per_hour_usd"],
                json!("0.472857")
            ),
            Err(ConfigError::Invalid {
                field: "classes.aws-c8a.price_per_hour_usd".to_owned(),
                message: "must be at least $0.48: spot_max_price_usd plus the root volume and \
                          public IPv4 address"
                    .to_owned()
            })
        );
        assert!(
            broken(
                &["classes", "aws-c8a", "price_per_hour_usd"],
                json!("0.472858")
            )
            .is_ok()
        );
        // a class names what it needs, never a type list
        assert!(
            broken(
                &["classes", "aws-c8a", "instance_types"],
                json!(["c8a.4xlarge"])
            )
            .is_err()
        );
        let launch = ["aws_launch", "us-east-1"];
        assert!(broken(&[launch[0], launch[1], "zones"], json!([])).is_err());
        assert!(
            broken(
                &[launch[0], launch[1], "zones"],
                json!([
                    { "zone": "us-east-1a", "subnet_id": "subnet-0123456789abcdef0" },
                    { "zone": "us-east-1a", "subnet_id": "subnet-0123456789abcdef1" }
                ])
            )
            .is_err()
        );
        assert!(broken(&["classes", "aws-c8a", "root_volume_gib"], json!(4)).is_err());
        assert!(
            broken(
                &[launch[0], launch[1], "images", "x86_64", "image_id"],
                json!("ubuntu")
            )
            .is_err()
        );
        assert!(broken(&[launch[0], launch[1], "images"], json!({})).is_err());
        assert!(
            broken(
                &[launch[0], launch[1], "images", "riscv64"],
                json!({ "image_id": "ami-0123456789abcdef0" })
            )
            .is_err()
        );
        assert!(broken(&["classes", "aws-c8a", "region"], json!("US East")).is_err());
        // a class's region needs its launch fields
        assert!(broken(&["classes", "aws-c8a", "region"], json!("us-west-2")).is_err());
        assert!(
            broken(
                &["aws_launch", "US East"],
                sample()["aws_launch"]["us-east-1"].clone()
            )
            .is_err()
        );
        assert!(
            broken(
                &[launch[0], launch[1], "images", "arm64", "root_device_name"],
                json!("sda1")
            )
            .is_err()
        );
        assert!(
            broken(
                &[launch[0], launch[1], "launch_template_id"],
                json!("sg-01234567")
            )
            .is_err()
        );
        // a version is a number: `$Latest` would follow every template edit
        assert!(broken(&[launch[0], launch[1], "launch_template_version"], json!(0)).is_err());
        assert!(
            broken(
                &[launch[0], launch[1], "launch_template_version"],
                json!("$Latest")
            )
            .is_err()
        );
        // the launch fields belong to the region, not to one class
        assert!(
            broken(
                &["classes", "aws-c8a", "image_id"],
                json!("ami-0123456789abcdef0")
            )
            .is_err()
        );
        // the security group lives in the launch template, which a fleet cannot override
        assert!(
            broken(
                &["classes", "aws-c8a", "security_group_id"],
                json!("sg-01234567")
            )
            .is_err()
        );
        assert!(broken(&["heartbeat_ttl_secs"], json!(30)).is_err());
        // the boot grace may not be shorter than the window it precedes
        assert!(broken(&["heartbeat_ttl_secs"], json!(600)).is_err());
        assert!(broken(&["boot_grace_secs"], json!(120)).is_err());
        let tuned = {
            let mut config = sample();
            config["heartbeat_ttl_secs"] = json!(120);
            config["boot_grace_secs"] = json!(300);
            MachinesConfig::parse(&config.to_string(), hourly_cap()).unwrap()
        };
        let class = |name: &str| {
            tuned
                .class_for(
                    &AppName::parse("homebased").unwrap(),
                    &ClassName::parse(name).unwrap(),
                )
                .unwrap()
                .clone()
        };
        assert_eq!(tuned.heartbeat_ttl, Duration::from_secs(120));
        assert_eq!(class("do-c16").heartbeat.ttl(), Duration::from_secs(120));
        // the top-level boot grace is DigitalOcean's default only
        assert_eq!(
            class("do-c16").heartbeat.boot_grace(),
            Duration::from_secs(300)
        );
        assert_eq!(
            class("pnap-s2").heartbeat.boot_grace(),
            Duration::from_secs(1_200)
        );

        // a run created with a two hour boot grace still starts leases of a class a later
        // config cut to one hour
        let long = Heartbeat::new(Duration::from_secs(180), Duration::from_secs(7_200)).unwrap();
        let policy = long.lease_policy(Duration::from_secs(3_600)).unwrap();
        assert_eq!(policy.boot_grace(), Duration::from_secs(3_600));
    }

    #[test]
    fn a_class_above_a_spend_cap_must_be_marked_and_a_marked_class_must_be_above_one() {
        let cap = |cents| CapacityLimit::new(cents, u16::MAX).unwrap();
        let refused = |config: &Value, cents, field: &str, message: &str| {
            assert_eq!(
                MachinesConfig::parse(&config.to_string(), cap(cents)),
                Err(ConfigError::Invalid {
                    field: field.to_owned(),
                    message: message.to_owned(),
                })
            );
        };

        // lat-m4 costs $1.25 an hour, so 124 cents refuses it and the rest of the sample fits
        refused(
            &sample(),
            124,
            "classes.lat-m4.price_per_hour_usd",
            "$1.25 an hour is above HOURLY_SPEND_CAP_CENTS 124; raise the cap or set \
             needs_raised_cap",
        );
        let mut run_cap = sample();
        run_cap["run_spend_cap_usd"] = json!("1.00");
        refused(
            &run_cap,
            1000,
            "classes.lat-m4.price_per_hour_usd",
            "$1.25 an hour is above run_spend_cap_usd $1.00; raise the cap or set \
             needs_raised_cap",
        );
        refused(
            &run_cap,
            124,
            "classes.lat-m4.price_per_hour_usd",
            "$1.25 an hour is above HOURLY_SPEND_CAP_CENTS 124 and run_spend_cap_usd $1.00; \
             raise the cap or set needs_raised_cap",
        );

        let mut marked = sample();
        marked["classes"]["lat-m4"]["needs_raised_cap"] = json!(true);
        let config = MachinesConfig::parse(&marked.to_string(), cap(124)).unwrap();
        let lat = ClassName::parse("lat-m4").unwrap();
        let homebased = AppName::parse("homebased").unwrap();
        assert_eq!(
            config.class_for(&homebased, &lat).unwrap().gate_units.get(),
            125
        );
        // the gate admits a permit that reaches the cap exactly, so 125 cents fits
        refused(
            &marked,
            125,
            "classes.lat-m4.needs_raised_cap",
            "$1.25 an hour fits HOURLY_SPEND_CAP_CENTS 125 and run_spend_cap_usd $25.00; \
             remove the mark",
        );
    }

    #[test]
    fn gcp_launch_and_classes_parse_spot_on_demand_and_flex_start() {
        let mut config = sample();
        config["gcp_launch"] = json!({
            "project": "cl-gcp-project",
            "service_account_email": "cloudlease-worker@cl-gcp-project.iam.gserviceaccount.com",
            "network": "global/networks/cloudlease-machines",
            "vm_service_account": "cloudlease-vm@cl-gcp-project.iam.gserviceaccount.com",
            "image": "projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64",
            "boot_disk_type": "pd-balanced"
        });
        config["classes"]["gcp-spot"] = json!({
            "provider": "gcp",
            "machine_type": "g2-standard-4",
            "zones": ["us-central1-a", "us-east1-b"],
            "provisioning": "spot",
            "boot_disk_gib": 100,
            "local_ssd_count": 1,
            "gvnic": true,
            "price_per_hour_usd": "0.35",
            "max_hours": 6
        });
        config["classes"]["gcp-od"] = json!({
            "provider": "gcp",
            "machine_type": "n1-standard-8",
            "zones": ["us-central1-a"],
            "provisioning": "on_demand",
            "accelerator": { "type": "nvidia-tesla-t4", "count": 1 },
            "boot_disk_gib": 50,
            "boot_disk_type": "hyperdisk-balanced",
            "boot_disk_iops": 4000,
            "boot_disk_throughput_mibps": 250,
            "price_per_hour_usd": "0.80",
            "max_hours": 4
        });
        config["classes"]["gcp-flex"] = json!({
            "provider": "gcp",
            "machine_type": "a3-highgpu-1g",
            "zones": ["us-central1-a", "us-west1-b"],
            "provisioning": "flex_start",
            "flex_queue_secs": 600,
            "boot_disk_gib": 200,
            "price_per_hour_usd": "2.50",
            "max_hours": 4
        });
        config["apps"]["homebased"]["classes"] =
            json!(["do-c16", "gcp-spot", "gcp-od", "gcp-flex"]);

        let parsed = MachinesConfig::parse(&config.to_string(), hourly_cap()).unwrap();
        let launch = parsed.gcp_launch().unwrap();
        assert_eq!(launch.project.as_str(), "cl-gcp-project");
        assert_eq!(launch.network.as_str(), "cloudlease-machines");
        assert!(launch.external_ip);

        let homebased = AppName::parse("homebased").unwrap();
        let spot = parsed
            .class_for(&homebased, &ClassName::parse("gcp-spot").unwrap())
            .unwrap();
        assert_eq!(spot.billing, Billing::GCP);
        assert_eq!(spot.heartbeat.boot_grace(), Duration::from_secs(480));
        let ProviderClass::Gcp(gcp) = &spot.provider else {
            panic!("gcp-spot is a GCP class");
        };
        assert_eq!(gcp.machine_type.as_str(), "g2-standard-4");
        assert_eq!(gcp.local_ssd_count, 1);
        assert!(gcp.network.gvnic);
        assert_eq!(
            gcp.provisioning,
            cloudlease_provider::gcp::GcpProvisioningModel::Spot
        );

        let od = parsed
            .class_for(&homebased, &ClassName::parse("gcp-od").unwrap())
            .unwrap();
        let ProviderClass::Gcp(od_gcp) = &od.provider else {
            panic!("gcp-od is a GCP class");
        };
        assert_eq!(
            od_gcp
                .accelerator
                .as_ref()
                .unwrap()
                .accelerator_type
                .as_str(),
            "nvidia-tesla-t4"
        );
        assert_eq!(
            od_gcp.boot_disk.disk_type(),
            cloudlease_provider::gcp::GcpDiskType::HyperdiskBalanced(
                cloudlease_provider::gcp::GcpHyperdiskPerformance {
                    provisioned_iops: Some(4000),
                    provisioned_throughput_mibps: Some(250),
                }
            )
        );

        // queued flex_start adds its queue window to default GCP boot grace
        let flex = parsed
            .class_for(&homebased, &ClassName::parse("gcp-flex").unwrap())
            .unwrap();
        assert_eq!(flex.heartbeat.boot_grace(), Duration::from_secs(480 + 600));
    }

    #[test]
    fn invalid_gcp_launch_and_classes_are_refused() {
        let base = || {
            let mut config = sample();
            config["gcp_launch"] = json!({
                "project": "cl-gcp-project",
                "network": "cloudlease-machines",
                "image": "projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64"
            });
            config["classes"]["gcp-spot"] = json!({
                "provider": "gcp",
                "machine_type": "n2-standard-4",
                "zones": ["us-central1-a"],
                "provisioning": "spot",
                "boot_disk_gib": 50,
                "price_per_hour_usd": "0.10",
                "max_hours": 2
            });
            config
        };

        // GCP class without gcp_launch
        let mut missing_launch = base();
        missing_launch.as_object_mut().unwrap().remove("gcp_launch");
        assert!(MachinesConfig::parse(&missing_launch.to_string(), hourly_cap()).is_err());

        // projects/... path in network is refused
        let mut bad_net = base();
        bad_net["gcp_launch"]["network"] = json!("projects/other-proj/global/networks/default");
        assert!(MachinesConfig::parse(&bad_net.to_string(), hourly_cap()).is_err());

        // cross-project vm_service_account and default Compute Engine SA are refused
        for bad_sa in [
            "vm@other-project-1.iam.gserviceaccount.com",
            "123456-compute@developer.gserviceaccount.com",
        ] {
            let mut cfg = base();
            cfg["gcp_launch"]["vm_service_account"] = json!(bad_sa);
            assert!(
                MachinesConfig::parse(&cfg.to_string(), hourly_cap()).is_err(),
                "{bad_sa}"
            );
        }

        // flex_queue_secs on spot or on_demand is refused
        let mut spot_queue = base();
        spot_queue["classes"]["gcp-spot"]["flex_queue_secs"] = json!(600);
        assert!(MachinesConfig::parse(&spot_queue.to_string(), hourly_cap()).is_err());

        // flex_queue_secs out of bounds (e.g. 30s) or leaving < 10m before max_hours is refused
        let mut flex_short_queue = base();
        flex_short_queue["classes"]["gcp-spot"]["provisioning"] = json!("flex_start");
        flex_short_queue["classes"]["gcp-spot"]["flex_queue_secs"] = json!(30);
        assert!(MachinesConfig::parse(&flex_short_queue.to_string(), hourly_cap()).is_err());

        let mut flex_too_short_run = base();
        flex_too_short_run["classes"]["gcp-spot"]["provisioning"] = json!("flex_start");
        flex_too_short_run["classes"]["gcp-spot"]["flex_queue_secs"] = json!(3600);
        flex_too_short_run["classes"]["gcp-spot"]["max_hours"] = json!(1);
        assert!(MachinesConfig::parse(&flex_too_short_run.to_string(), hourly_cap()).is_err());

        // boundary case: max_hours=1 with flex_queue_secs=3000 leaves 599s at non-zero ms
        let mut flex_rounding_boundary = base();
        flex_rounding_boundary["classes"]["gcp-spot"]["provisioning"] = json!("flex_start");
        flex_rounding_boundary["classes"]["gcp-spot"]["flex_queue_secs"] = json!(3000);
        flex_rounding_boundary["classes"]["gcp-spot"]["max_hours"] = json!(1);
        assert!(MachinesConfig::parse(&flex_rounding_boundary.to_string(), hourly_cap()).is_err());

        // default boot grace for queued Flex-start covers queue + heartbeat_ttl even when TTL > 480s
        let mut flex_large_ttl = base();
        flex_large_ttl["heartbeat_ttl_secs"] = json!(600);
        flex_large_ttl["boot_grace_secs"] = json!(600);
        flex_large_ttl["classes"] = json!({
            "gcp-flex": {
                "provider": "gcp",
                "machine_type": "n2-standard-4",
                "zones": ["us-central1-a"],
                "provisioning": "flex_start",
                "flex_queue_secs": 600,
                "boot_disk_gib": 50,
                "price_per_hour_usd": "0.10",
                "max_hours": 2
            }
        });
        flex_large_ttl["apps"]["homebased"]["classes"] = json!(["gcp-flex"]);
        let parsed = MachinesConfig::parse(&flex_large_ttl.to_string(), hourly_cap()).unwrap();
        let class = parsed
            .classes()
            .get(&ClassName::parse("gcp-flex").unwrap())
            .unwrap();
        assert_eq!(class.heartbeat.boot_grace(), Duration::from_secs(1200));

        // explicit boot_grace_secs shorter than queue + heartbeat_ttl is refused
        let mut flex_short_grace = base();
        flex_short_grace["classes"]["gcp-spot"]["provisioning"] = json!("flex_start");
        flex_short_grace["classes"]["gcp-spot"]["flex_queue_secs"] = json!(600);
        flex_short_grace["classes"]["gcp-spot"]["boot_grace_secs"] = json!(650);
        assert!(MachinesConfig::parse(&flex_short_grace.to_string(), hourly_cap()).is_err());

        // hyperdisk IOPS on pd-balanced is refused
        let mut pd_iops = base();
        pd_iops["classes"]["gcp-spot"]["boot_disk_iops"] = json!(4000);
        assert!(MachinesConfig::parse(&pd_iops.to_string(), hourly_cap()).is_err());

        // missing image on both launch and class is refused
        let mut no_image = base();
        no_image["gcp_launch"]
            .as_object_mut()
            .unwrap()
            .remove("image");
        assert!(MachinesConfig::parse(&no_image.to_string(), hourly_cap()).is_err());

        // too many local SSDs refused
        let mut too_many_ssds = base();
        too_many_ssds["classes"]["gcp-spot"]["local_ssd_count"] = json!(25);
        assert!(MachinesConfig::parse(&too_many_ssds.to_string(), hourly_cap()).is_err());
    }
}
