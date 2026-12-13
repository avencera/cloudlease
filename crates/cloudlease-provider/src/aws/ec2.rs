//! The typed EC2 seam: one method per EC2 action, and the values they exchange
//!
//! [`Ec2`] keeps signing and XML out of lifecycle code, and lets tests drive the adapter
//! with a stateful fake instead of canned HTTP responses.

use std::{
    collections::HashSet,
    num::{NonZeroU16, NonZeroU32},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use chrono::{DateTime, SecondsFormat, Utc};
use cloudlease_core::time::UnixMillis;

use super::{
    LaunchPools,
    client::{AwsRequestSafety, Ec2Client},
    xml::{
        parse_create_fleet, parse_image, parse_instance_page, parse_instance_type,
        parse_security_group_page, parse_spot_instance_requests, parse_spot_price_page,
        parse_subnet,
    },
};
use crate::{
    error::{ProviderError, ProviderErrorCode, ProviderResult},
    firewall::SourceCidr,
    http::{HttpTransport, LocalFuture, Runtime},
    validated::validated,
};

const MAX_INVENTORY_PAGES: usize = 100;
/// The most price points EC2 returns on one `DescribeSpotPriceHistory` page
const SPOT_PRICE_PAGE_SIZE: &str = "1000";
/// The only product a launch runs: Linux on the default VPC
const SPOT_PRODUCT: &str = "Linux/UNIX";
/// The longest one Spot price history read may take, across all its pages
///
/// A price read is optional and its caller retries later, so it gets one attempt a page
/// and never the full retry policy, which keeps a stalled endpoint from holding up the
/// caller for minutes
pub const SPOT_PRICE_READ_BUDGET: Duration = Duration::from_secs(20);
/// The largest user data EC2 accepts, before base64 encoding
pub const MAX_USER_DATA_BYTES: usize = 16 * 1024;

/// One EC2 tag
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct AwsTag {
    /// The case-sensitive key
    pub key: String,
    /// The value
    pub value: String,
}

impl AwsTag {
    /// Creates a tag
    #[must_use]
    pub fn new(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
        }
    }
}

/// The state EC2 reports for an instance
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AwsInstanceState {
    /// Starting for the first time
    Pending,
    /// Running
    Running,
    /// Stopping; the root volume is kept
    Stopping,
    /// Stopped; the root volume is kept
    Stopped,
    /// Shutting down before termination
    ShuttingDown,
    /// Terminated
    Terminated,
    /// A state this adapter does not know
    Unknown,
}

impl AwsInstanceState {
    /// Reports whether the instance no longer exists for cleanup purposes
    ///
    /// Only `terminated` counts: a `shutting-down` instance still holds its Spot request and
    /// root volume.
    #[must_use]
    pub const fn is_absent(self) -> bool {
        matches!(self, Self::Terminated)
    }

    /// Reports whether EC2 is retiring the instance, so it has no live details
    #[must_use]
    pub const fn is_retiring(self) -> bool {
        matches!(self, Self::ShuttingDown | Self::Terminated)
    }
}

/// One security group ingress rule, one per source CIDR
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AwsSecurityGroupIngress {
    /// The IP protocol, normally `tcp`
    pub protocol: String,
    /// The first allowed port
    pub from_port: Option<u16>,
    /// The last allowed port
    pub to_port: Option<u16>,
    /// The source IPv4 or IPv6 CIDR
    pub cidr: String,
    /// The rule description, which names the generation that owns the rule
    pub description: Option<String>,
}

impl AwsSecurityGroupIngress {
    /// Reports whether the rule allows exactly TCP on `port`
    #[must_use]
    pub fn is_tcp_port(&self, port: u16) -> bool {
        self.protocol == "tcp" && self.from_port == Some(port) && self.to_port == Some(port)
    }

    /// Reports whether the rule covers the same protocol, port and source as `rule`
    ///
    /// EC2 identifies a rule by these alone; the description is only metadata.
    #[must_use]
    pub fn has_source(&self, rule: &TcpIngress) -> bool {
        self.is_tcp_port(rule.port) && self.cidr == rule.source.as_str()
    }

    /// Reports whether the rule is exactly `rule`, description included
    #[must_use]
    pub fn matches(&self, rule: &TcpIngress) -> bool {
        self.has_source(rule) && self.description.as_deref() == Some(rule.description.as_str())
    }
}

/// One security group
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AwsSecurityGroup {
    /// The ID, such as `sg-0123`
    pub id: String,
    /// The name
    pub name: String,
    /// The VPC, for a VPC group
    pub vpc_id: Option<String>,
    /// The inbound rules
    pub ingress: Vec<AwsSecurityGroupIngress>,
    /// The tags
    pub tags: Vec<AwsTag>,
}

/// One TCP ingress rule to add or remove
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TcpIngress {
    /// The port, used as both ends of the range
    pub port: u16,
    /// The one source CIDR
    pub source: SourceCidr,
    /// The description that names the owning generation
    pub description: String,
}

impl TcpIngress {
    /// Returns the rule as EC2 reports it
    #[must_use]
    pub fn to_ingress(&self) -> AwsSecurityGroupIngress {
        AwsSecurityGroupIngress {
            protocol: "tcp".to_owned(),
            from_port: Some(self.port),
            to_port: Some(self.port),
            cidr: self.source.as_str().to_owned(),
            description: Some(self.description.clone()),
        }
    }
}

/// One EBS volume attached to an instance
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AwsInstanceVolume {
    /// The volume ID
    pub volume_id: String,
    /// The device name
    pub device: String,
    /// The attachment state
    pub state: String,
}

/// The details EC2 reports for an instance that is not retiring
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AwsInstanceDetails {
    /// The instance type
    pub instance_type: String,
    /// The AMI
    pub image_id: String,
    /// The Availability Zone
    pub availability_zone: String,
    /// The subnet
    pub subnet_id: String,
    /// The public IPv4 address, once assigned
    pub public_ipv4: Option<String>,
    /// The attached EBS volumes
    pub volumes: Vec<AwsInstanceVolume>,
    /// The attached security groups
    pub security_group_ids: Vec<String>,
    /// Whether the instance runs on Spot capacity
    pub spot: bool,
    /// Whether the instance metadata service requires IMDSv2 tokens
    pub imds_v2_required: bool,
}

/// One instance
///
/// A retiring instance (shutting down or terminated) may lack its network and placement
/// fields, so its details are absent by construction rather than by convention.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AwsInstance {
    id: String,
    lifecycle: Lifecycle,
    tags: Vec<AwsTag>,
    spot_instance_request_id: Option<String>,
    // the type and zone EC2 still reports for a retiring instance
    retired_pool: Option<(String, String)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Lifecycle {
    Present {
        state: AwsInstanceState,
        details: AwsInstanceDetails,
    },
    Retiring {
        state: AwsInstanceState,
    },
}

impl AwsInstance {
    /// Creates an instance that is not retiring
    pub fn present(
        id: String,
        state: AwsInstanceState,
        details: AwsInstanceDetails,
        tags: Vec<AwsTag>,
    ) -> ProviderResult<Self> {
        if state.is_retiring() {
            return Err(ProviderError::invalid_response(
                "AWS retiring instance cannot have live instance details",
            ));
        }

        Ok(Self {
            id,
            lifecycle: Lifecycle::Present { state, details },
            tags,
            spot_instance_request_id: None,
            retired_pool: None,
        })
    }

    /// Creates a shutting-down or terminated instance
    pub fn retiring(
        id: String,
        state: AwsInstanceState,
        tags: Vec<AwsTag>,
    ) -> ProviderResult<Self> {
        if !state.is_retiring() {
            return Err(ProviderError::invalid_response(
                "AWS live instance must include live instance details",
            ));
        }

        Ok(Self {
            id,
            lifecycle: Lifecycle::Retiring { state },
            tags,
            spot_instance_request_id: None,
            retired_pool: None,
        })
    }

    /// Records the Spot request that launched the instance
    #[must_use]
    pub fn with_spot_instance_request_id(mut self, id: String) -> Self {
        self.spot_instance_request_id = Some(id);
        self
    }

    /// Records the instance type and Availability Zone EC2 reported for a retiring instance
    #[must_use]
    pub fn with_retired_pool(mut self, instance_type: String, availability_zone: String) -> Self {
        if matches!(self.lifecycle, Lifecycle::Retiring { .. }) {
            self.retired_pool = Some((instance_type, availability_zone));
        }
        self
    }

    /// Returns the instance type and Availability Zone, which EC2 keeps reporting for about
    /// an hour after the instance terminated
    #[must_use]
    pub fn pool(&self) -> Option<(&str, &str)> {
        match &self.lifecycle {
            Lifecycle::Present { details, .. } => Some((
                details.instance_type.as_str(),
                details.availability_zone.as_str(),
            )),
            Lifecycle::Retiring { .. } => self
                .retired_pool
                .as_ref()
                .map(|(instance_type, zone)| (instance_type.as_str(), zone.as_str())),
        }
    }

    /// Returns the instance ID
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the state
    #[must_use]
    pub const fn state(&self) -> AwsInstanceState {
        match self.lifecycle {
            Lifecycle::Present { state, .. } | Lifecycle::Retiring { state } => state,
        }
    }

    /// Returns the details of an instance that is not retiring
    #[must_use]
    pub const fn details(&self) -> Option<&AwsInstanceDetails> {
        match &self.lifecycle {
            Lifecycle::Present { details, .. } => Some(details),
            Lifecycle::Retiring { .. } => None,
        }
    }

    /// Returns the tags
    #[must_use]
    pub fn tags(&self) -> &[AwsTag] {
        &self.tags
    }

    /// Returns the value of the `Name` tag
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.tags
            .iter()
            .find(|tag| tag.key == NAME_TAG_KEY)
            .map(|tag| tag.value.as_str())
    }

    /// Returns the Spot request that launched the instance, when EC2 reported one
    #[must_use]
    pub fn spot_instance_request_id(&self) -> Option<&str> {
        self.spot_instance_request_id.as_deref()
    }
}

/// The tag key EC2 shows as a resource's name
pub const NAME_TAG_KEY: &str = "Name";

/// A subnet
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AwsSubnet {
    /// The ID
    pub id: String,
    /// The Availability Zone
    pub availability_zone: String,
    /// The VPC
    pub vpc_id: String,
    /// Whether instances launched in it get a public IPv4 address
    pub map_public_ip_on_launch: bool,
}

/// An AMI
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AwsImage {
    /// The ID
    pub id: String,
    /// Whether it can be launched
    pub available: bool,
    /// The root device name
    pub root_device_name: String,
    /// Whether the root device is EBS
    pub ebs_backed: bool,
    /// The CPU architecture
    pub architecture: String,
    /// The virtualization type
    pub virtualization_type: String,
    /// Whether enhanced networking is enabled
    pub ena_supported: bool,
}

/// An instance type the account can use in the region
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AwsInstanceType {
    /// The name
    pub name: String,
    /// Whether the account can use it
    pub available: bool,
}

/// The state of a Spot Instance request
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AwsSpotInstanceRequestState {
    /// Waiting for capacity
    Open,
    /// Fulfilled by a running instance
    Active,
    /// Finished
    Closed,
    /// Cancelled
    Cancelled,
    /// Could not be fulfilled
    Failed,
    /// Paused because its instance is stopped
    Disabled,
    /// A state this adapter does not know
    Unknown,
}

impl AwsSpotInstanceRequestState {
    /// Reports whether the request could still launch or restart an instance
    ///
    /// An unknown state counts, so cleanup cancels rather than leaves it.
    #[must_use]
    pub const fn may_launch(self) -> bool {
        matches!(
            self,
            Self::Open | Self::Active | Self::Disabled | Self::Unknown
        )
    }
}

/// How long a Spot Instance request lives
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AwsSpotInstanceRequestType {
    /// Fulfilled at most once
    OneTime,
    /// Stays open across interruptions and stops
    Persistent,
    /// A type this adapter does not know
    Unknown,
}

/// What EC2 does to a Spot instance when it reclaims capacity
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AwsSpotInterruptionBehavior {
    /// Stop it, keeping its root volume
    Stop,
    /// Hibernate it
    Hibernate,
    /// Terminate it
    Terminate,
    /// A behavior this adapter does not know
    Unknown,
}

/// One Spot Instance request
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AwsSpotInstanceRequest {
    /// The ID, such as `sir-0123`
    pub id: String,
    /// The instance fulfilling it
    pub instance_id: Option<String>,
    /// The state
    pub state: AwsSpotInstanceRequestState,
    /// The lifetime policy
    pub request_type: AwsSpotInstanceRequestType,
    /// The interruption behavior
    pub interruption_behavior: AwsSpotInterruptionBehavior,
    /// The tags
    pub tags: Vec<AwsTag>,
}

validated!(
    /// An instance type such as `c7a.2xlarge`
    InstanceType,
    "an AWS instance type is a lowercase family and size joined by one dot",
    |value| {
        let valid_part = |part: &str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        };
        value.len() <= 63
            && value
                .split_once('.')
                .is_some_and(|(family, size)| valid_part(family) && valid_part(size))
    }
);

validated!(
    /// An AMI ID such as `ami-0123456789abcdef0`
    AmiId,
    "an AMI ID is `ami-` and 8 or 17 lowercase hex digits",
    |value| is_resource_id(value, "ami-")
);

validated!(
    /// A subnet ID such as `subnet-0123456789abcdef0`
    SubnetId,
    "a subnet ID is `subnet-` and 8 or 17 lowercase hex digits",
    |value| is_resource_id(value, "subnet-")
);

validated!(
    /// A security group ID such as `sg-0123456789abcdef0`
    SecurityGroupId,
    "a security group ID is `sg-` and 8 or 17 lowercase hex digits",
    |value| is_resource_id(value, "sg-")
);

validated!(
    /// An Availability Zone such as `us-east-1a`
    AvailabilityZone,
    "an Availability Zone is 1 to 64 lowercase letters, digits or dashes",
    |value| {
        !value.is_empty()
            && value.len() <= 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    }
);

validated!(
    /// The `Name` tag of an instance
    InstanceName,
    "an instance name is 1 to 256 characters without control characters",
    |value| {
        !value.is_empty() && value.chars().count() <= 256 && !value.chars().any(char::is_control)
    }
);

validated!(
    /// The user data an instance runs at boot, such as a cloud-init document
    UserData,
    "user data must be non-empty and at most 16 KiB",
    |value| !value.trim().is_empty() && value.len() <= MAX_USER_DATA_BYTES
);

validated!(
    /// The most an instance may cost per hour on the Spot market, in US dollars, such as
    /// `0.4`
    ///
    /// EC2 refuses a fleet whose max price is below $0.001.
    SpotMaxPrice,
    "a Spot max price is a dollar amount from 0.001 with at most 6 decimals, such as 0.4",
    |value| {
        let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
        let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
        // a price under a whole dollar needs a nonzero digit within its first 3 decimals
        let at_least_a_tenth_cent = whole.bytes().any(|byte| byte != b'0')
            || fraction.bytes().take(3).any(|byte| byte != b'0');
        !whole.is_empty()
            && whole.len() <= 6
            && digits(whole)
            && fraction.len() <= 6
            && digits(fraction)
            && !value.ends_with('.')
            && at_least_a_tenth_cent
    }
);

fn is_resource_id(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|suffix| {
        matches!(suffix.len(), 8 | 17)
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    })
}

validated!(
    /// A launch template ID such as `lt-0123456789abcdef0`
    LaunchTemplateId,
    "a launch template ID is `lt-` and 8 or 17 lowercase hex digits",
    |value| is_resource_id(value, "lt-")
);

/// One pinned version of a launch template
///
/// The version is a number, never `$Latest` or `$Default`, so a template edit cannot change
/// what a running deployment launches until its configuration names the new version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LaunchTemplate {
    /// The template
    pub id: LaunchTemplateId,
    /// The version
    pub version: NonZeroU32,
}

/// The IOPS a gp3 volume gets when it provisions none, and the fewest it may provision
pub const GP3_BASELINE_IOPS: u32 = 3_000;
/// The most IOPS a gp3 volume may provision
pub const GP3_MAX_IOPS: u32 = 80_000;
/// The most IOPS a gp3 volume may provision per GiB of its size
pub const GP3_MAX_IOPS_PER_GIB: u32 = 500;
/// The throughput a gp3 volume gets when it provisions none, and the least it may provision,
/// in MiB/s
pub const GP3_BASELINE_THROUGHPUT_MIBPS: u32 = 125;
/// The most throughput a gp3 volume may provision, in MiB/s
pub const GP3_MAX_THROUGHPUT_MIBPS: u32 = 2_000;
/// The provisioned IOPS each MiB/s of gp3 throughput needs, since EC2 allows at most
/// 0.25 MiB/s per IOPS
pub const GP3_IOPS_PER_MIBPS: u32 = 4;

/// Why EC2 would refuse a gp3 volume's size and performance
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Gp3Error {
    /// The IOPS are outside gp3's range
    #[error(
        "gp3 IOPS must be from {GP3_BASELINE_IOPS} through {GP3_MAX_IOPS}, not {0}",
        GP3_BASELINE_IOPS = GP3_BASELINE_IOPS,
        GP3_MAX_IOPS = GP3_MAX_IOPS
    )]
    IopsOutOfRange(u32),
    /// The throughput is outside gp3's range
    #[error(
        "gp3 throughput must be from {GP3_BASELINE_THROUGHPUT_MIBPS} through \
         {GP3_MAX_THROUGHPUT_MIBPS} MiB/s, not {0}",
        GP3_BASELINE_THROUGHPUT_MIBPS = GP3_BASELINE_THROUGHPUT_MIBPS,
        GP3_MAX_THROUGHPUT_MIBPS = GP3_MAX_THROUGHPUT_MIBPS
    )]
    ThroughputOutOfRange(u32),
    /// The throughput is above 0.25 MiB/s per provisioned IOPS
    #[error(
        "gp3 throughput of {throughput_mibps} MiB/s needs at least {needed_iops} IOPS, \
         0.25 MiB/s per IOPS"
    )]
    ThroughputAboveIops {
        /// The throughput asked for
        throughput_mibps: u32,
        /// The IOPS it needs
        needed_iops: u32,
    },
    /// The IOPS are above 500 per GiB of the volume's size
    #[error("a {size_gib} GiB gp3 volume may provision at most {max_iops} IOPS, 500 per GiB")]
    IopsAboveSize {
        /// The volume's size
        size_gib: u16,
        /// The most IOPS that size allows
        max_iops: u32,
    },
}

/// Provisioned gp3 IOPS and throughput, always set together
///
/// Both are sent whenever either is, so a request never leans on EC2's defaults for half of
/// its performance, and the throughput is checked against the IOPS actually provisioned.
/// IOPS above 3,000 with throughput left at 125 MiB/s, or the reverse, is still a valid
/// pair: name the baseline value for the half that does not change.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(try_from = "RawGp3Performance")]
pub struct Gp3Performance {
    iops: u32,
    throughput_mibps: u32,
}

#[derive(serde::Deserialize)]
struct RawGp3Performance {
    iops: u32,
    throughput_mibps: u32,
}

impl TryFrom<RawGp3Performance> for Gp3Performance {
    type Error = Gp3Error;

    fn try_from(raw: RawGp3Performance) -> Result<Self, Self::Error> {
        Self::new(raw.iops, raw.throughput_mibps)
    }
}

impl Gp3Performance {
    /// Checks that each value is in gp3's range and the throughput is at most 0.25 MiB/s per
    /// IOPS
    ///
    /// # Errors
    ///
    /// Returns the first limit the pair breaks.
    pub const fn new(iops: u32, throughput_mibps: u32) -> Result<Self, Gp3Error> {
        if iops < GP3_BASELINE_IOPS || iops > GP3_MAX_IOPS {
            return Err(Gp3Error::IopsOutOfRange(iops));
        }
        if throughput_mibps < GP3_BASELINE_THROUGHPUT_MIBPS
            || throughput_mibps > GP3_MAX_THROUGHPUT_MIBPS
        {
            return Err(Gp3Error::ThroughputOutOfRange(throughput_mibps));
        }
        // in range, so this cannot overflow
        let needed_iops = throughput_mibps * GP3_IOPS_PER_MIBPS;
        if iops < needed_iops {
            return Err(Gp3Error::ThroughputAboveIops {
                throughput_mibps,
                needed_iops,
            });
        }

        Ok(Self {
            iops,
            throughput_mibps,
        })
    }

    /// Returns the provisioned IOPS
    #[must_use]
    pub const fn iops(self) -> u32 {
        self.iops
    }

    /// Returns the provisioned throughput in MiB/s
    #[must_use]
    pub const fn throughput_mibps(self) -> u32 {
        self.throughput_mibps
    }
}

/// An encrypted gp3 root volume deleted with its instance: its size, and its provisioned
/// performance when it asks for more than gp3's baseline of 3,000 IOPS and 125 MiB/s
///
/// gp3 allows up to 65,536 GiB, so every nonzero `u16` size is in range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Gp3RootVolume {
    size_gib: NonZeroU16,
    performance: Option<Gp3Performance>,
}

impl Gp3RootVolume {
    /// A volume at gp3's baseline performance, which sends no IOPS or throughput
    #[must_use]
    pub const fn baseline(size_gib: NonZeroU16) -> Self {
        Self {
            size_gib,
            performance: None,
        }
    }

    /// A volume with provisioned performance, which must be at most 500 IOPS per GiB of
    /// its size
    ///
    /// # Errors
    ///
    /// Returns [`Gp3Error::IopsAboveSize`] when the volume is too small for its IOPS.
    pub fn provisioned(
        size_gib: NonZeroU16,
        performance: Gp3Performance,
    ) -> Result<Self, Gp3Error> {
        let max_iops = u32::from(size_gib.get()) * GP3_MAX_IOPS_PER_GIB;
        if performance.iops > max_iops {
            return Err(Gp3Error::IopsAboveSize {
                size_gib: size_gib.get(),
                max_iops,
            });
        }

        Ok(Self {
            size_gib,
            performance: Some(performance),
        })
    }

    /// Returns the size
    #[must_use]
    pub const fn size_gib(self) -> NonZeroU16 {
        self.size_gib
    }

    /// Returns the provisioned performance, or `None` at gp3's baseline
    #[must_use]
    pub const fn performance(self) -> Option<Gp3Performance> {
        self.performance
    }

    /// Returns the configured performance or the gp3 baseline when omitted
    #[must_use]
    pub const fn effective_performance(self) -> Gp3Performance {
        match self.performance {
            Some(performance) => performance,
            None => Gp3Performance {
                iops: GP3_BASELINE_IOPS,
                throughput_mibps: GP3_BASELINE_THROUGHPUT_MIBPS,
            },
        }
    }
}

/// A CPU architecture an instance type runs and an AMI is built for
#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Deserialize, serde::Serialize,
)]
pub enum Architecture {
    /// 64-bit x86, such as AMD EPYC and Intel Xeon
    #[serde(rename = "x86_64")]
    X86_64,
    /// 64-bit Arm, such as AWS Graviton
    #[serde(rename = "arm64")]
    Arm64,
}

impl Architecture {
    /// Every architecture, in a fixed order
    pub const ALL: [Self; 2] = [Self::X86_64, Self::Arm64];

    /// Returns EC2's name for it, as `DescribeInstanceTypes` and `DescribeImages` report it
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Arm64 => "arm64",
        }
    }

    /// Parses EC2's name for it
    #[must_use]
    pub fn from_ec2(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|architecture| architecture.as_str() == name)
    }
}

impl std::fmt::Display for Architecture {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The AMI an override launches, built for one architecture
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LaunchImage {
    /// The architecture the AMI is built for, which every pool launching it must run
    pub architecture: Architecture,
    /// The AMI
    pub image_id: AmiId,
    /// The AMI's root device name, which the root volume mapping names
    pub root_device_name: String,
}

/// One Spot capacity pool: an instance type in one Availability Zone, with the subnet an
/// instance is launched into there and the AMI of the type's architecture
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpotPool {
    /// The instance type
    pub instance_type: InstanceType,
    /// The Availability Zone, which must be the subnet's
    pub availability_zone: AvailabilityZone,
    /// The subnet
    pub subnet_id: SubnetId,
    /// The AMI, built for the instance type's architecture
    pub image: LaunchImage,
}

impl SpotPool {
    /// Reports whether the pool is `instance_type` in `availability_zone`
    #[must_use]
    pub fn is(&self, instance_type: &str, availability_zone: &str) -> bool {
        self.instance_type.as_str() == instance_type
            && self.availability_zone.as_str() == availability_zone
    }
}

/// An instant `CreateFleet` request for one Spot instance
///
/// The adapter always asks for one instance of capacity type spot, the
/// `price-capacity-optimized` allocation strategy, termination on interruption, IMDSv2 and
/// an encrypted gp3 root volume deleted with the instance, so none of those are options.
/// The security group and the public IPv4 address come from the launch template and the
/// subnets, since a fleet cannot override them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateFleetRequest {
    /// The launch template every pool shares
    pub launch_template: LaunchTemplate,
    /// The pools EC2 may choose from, one launch template override each, with the AMI of
    /// each pool's architecture; checked, so a request never exceeds the launch bound
    pub pools: LaunchPools,
    /// The root volume
    pub root_volume: Gp3RootVolume,
    /// The most the instance may cost per hour in every pool; `None` caps it at the
    /// On-Demand price
    pub max_price: Option<SpotMaxPrice>,
    /// The boot user data
    pub user_data: UserData,
    /// The tags for the fleet, the instance and its root volume
    pub tags: Vec<AwsTag>,
    /// The token that makes a repeated launch return the first result
    pub client_token: String,
}

/// The pool fields EC2 echoes from the override a fleet instance or error used
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FleetOverrides {
    /// The instance type
    pub instance_type: Option<String>,
    /// The Availability Zone
    pub availability_zone: Option<String>,
    /// The subnet
    pub subnet_id: Option<String>,
}

/// Instances an instant fleet launched from one override
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetInstances {
    /// The instance IDs
    pub instance_ids: Vec<String>,
    /// The instance type
    pub instance_type: Option<String>,
    /// The Availability Zone the instance launched in, which an instant fleet reports
    /// outside the override too
    pub availability_zone: Option<String>,
    /// The subnet the instance launched in, which an instant fleet reports outside the
    /// override too
    pub subnet_id: Option<String>,
    /// The override EC2 used
    pub overrides: FleetOverrides,
}

/// One pool an instant fleet could not launch in, and why
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetError {
    /// The EC2 error code, such as `InsufficientInstanceCapacity`
    pub code: String,
    /// EC2's message
    pub message: Option<String>,
    /// The override that failed
    pub overrides: FleetOverrides,
}

/// What an instant fleet launched and what it could not
///
/// EC2 answers a fleet that launched nothing with HTTP 200, so a capacity failure is an
/// empty instance set with errors rather than an API error.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CreateFleetResponse {
    /// The fleet, which EC2 deletes on its own once it has no running instances
    pub fleet_id: Option<String>,
    /// The instances, grouped by the override that launched them
    pub instances: Vec<FleetInstances>,
    /// The pools that failed
    pub errors: Vec<FleetError>,
}

/// Which instances `DescribeInstances` returns
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstanceFilter {
    /// Instances that carry a tag key with any value
    TagKey(String),
    /// Instances that carry a tag key with one value
    Tag(AwsTag),
}

/// The Spot price history of one pool over a time range
///
/// EC2 returns the price in effect at `start` as well as every change up to `end`, so a range
/// of one instant still answers that instant's price.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpotPriceQuery {
    /// The instance type
    pub instance_type: InstanceType,
    /// The Availability Zone
    pub availability_zone: AvailabilityZone,
    /// The start of the range
    pub start: UnixMillis,
    /// The end of the range, no earlier than `start`
    pub end: UnixMillis,
}

/// One Spot price change EC2 reported: the hourly Linux price of a pool from `timestamp` on
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpotPricePoint {
    /// When the price took effect
    pub timestamp: UnixMillis,
    /// The hourly price in US dollars as EC2 wrote it, such as `1.269600`
    pub spot_price: String,
    /// The instance type
    pub instance_type: String,
    /// The Availability Zone
    pub availability_zone: String,
}

/// The EC2 actions the adapter uses, one method per action
///
/// A launch is never replayed after an ambiguous failure; the caller reads state instead.
pub trait Ec2 {
    /// Describes one subnet
    fn describe_subnet(&self, subnet_id: String) -> LocalFuture<'_, ProviderResult<AwsSubnet>>;

    /// Describes one AMI
    fn describe_image(&self, image_id: String) -> LocalFuture<'_, ProviderResult<AwsImage>>;

    /// Describes one instance type
    fn describe_instance_type(
        &self,
        instance_type: String,
    ) -> LocalFuture<'_, ProviderResult<AwsInstanceType>>;

    /// Describes one security group
    fn describe_security_group(
        &self,
        security_group_id: String,
    ) -> LocalFuture<'_, ProviderResult<AwsSecurityGroup>>;

    /// Adds one described TCP rule, succeeding when it already exists
    fn authorize_tcp_ingress(
        &self,
        security_group_id: String,
        rule: TcpIngress,
    ) -> LocalFuture<'_, ProviderResult<()>>;

    /// Removes one TCP rule, succeeding when it is already gone
    fn revoke_tcp_ingress(
        &self,
        security_group_id: String,
        rule: TcpIngress,
    ) -> LocalFuture<'_, ProviderResult<()>>;

    /// Lists every instance matching a tag filter, across all pages
    fn list_instances(
        &self,
        filter: InstanceFilter,
    ) -> LocalFuture<'_, ProviderResult<Vec<AwsInstance>>>;

    /// Describes one instance
    fn describe_instance(
        &self,
        instance_id: String,
    ) -> LocalFuture<'_, ProviderResult<AwsInstance>>;

    /// Stops one EBS-backed instance
    fn stop_instance(&self, instance_id: String) -> LocalFuture<'_, ProviderResult<()>>;

    /// Starts one stopped instance
    fn start_instance(&self, instance_id: String) -> LocalFuture<'_, ProviderResult<()>>;

    /// Cancels one Spot request
    fn cancel_spot_instance_request(
        &self,
        spot_instance_request_id: String,
    ) -> LocalFuture<'_, ProviderResult<()>>;

    /// Replaces one stopped instance's user data
    fn modify_instance_user_data(
        &self,
        instance_id: String,
        user_data: String,
    ) -> LocalFuture<'_, ProviderResult<()>>;

    /// Describes one Spot request by ID
    fn describe_spot_instance_requests(
        &self,
        spot_instance_request_id: String,
    ) -> LocalFuture<'_, ProviderResult<Vec<AwsSpotInstanceRequest>>>;

    /// Describes the Spot requests an instance fulfils
    fn describe_spot_instance_requests_for_instance(
        &self,
        instance_id: String,
    ) -> LocalFuture<'_, ProviderResult<Vec<AwsSpotInstanceRequest>>>;

    /// Launches at most one Spot instance with an instant fleet
    fn create_fleet(
        &self,
        request: CreateFleetRequest,
    ) -> LocalFuture<'_, ProviderResult<CreateFleetResponse>>;

    /// Terminates one instance
    fn terminate_instance(&self, instance_id: String) -> LocalFuture<'_, ProviderResult<()>>;

    /// Reads one pool's Linux Spot price history over a range, across all pages, oldest
    /// first
    fn describe_spot_price_history(
        &self,
        query: SpotPriceQuery,
    ) -> LocalFuture<'_, ProviderResult<Vec<SpotPricePoint>>>;
}

/// Reports whether a failed write may still have happened
///
/// The request may have reached EC2 before the transport, a throttle or a server error
/// ended it, so the caller must read state before deciding it failed.
#[must_use]
pub fn is_ambiguous_failure(error: &ProviderError) -> bool {
    matches!(
        error.code,
        ProviderErrorCode::Network
            | ProviderErrorCode::Timeout
            | ProviderErrorCode::ServerError
            | ProviderErrorCode::RateLimited
    )
}

/// Reports whether EC2 refused an ingress rule because one with the same source exists
pub(crate) fn is_duplicate_ingress(error: &ProviderError) -> bool {
    error.message().contains("InvalidPermission.Duplicate")
}

impl<T: HttpTransport, R: Runtime> Ec2 for Ec2Client<T, R> {
    fn describe_subnet(&self, subnet_id: String) -> LocalFuture<'_, ProviderResult<AwsSubnet>> {
        Box::pin(async move {
            let response = self
                .call(
                    "DescribeSubnets",
                    vec![query("SubnetId.1", &subnet_id)],
                    AwsRequestSafety::ReadOnly,
                )
                .await?;
            parse_subnet(&response.body, &subnet_id)
        })
    }

    fn describe_image(&self, image_id: String) -> LocalFuture<'_, ProviderResult<AwsImage>> {
        Box::pin(async move {
            let response = self
                .call(
                    "DescribeImages",
                    vec![query("ImageId.1", &image_id)],
                    AwsRequestSafety::ReadOnly,
                )
                .await?;
            parse_image(&response.body, &image_id)
        })
    }

    fn describe_instance_type(
        &self,
        instance_type: String,
    ) -> LocalFuture<'_, ProviderResult<AwsInstanceType>> {
        Box::pin(async move {
            let response = self
                .call(
                    "DescribeInstanceTypes",
                    vec![query("InstanceType.1", &instance_type)],
                    AwsRequestSafety::ReadOnly,
                )
                .await?;
            parse_instance_type(&response.body, &instance_type)
        })
    }

    fn describe_security_group(
        &self,
        security_group_id: String,
    ) -> LocalFuture<'_, ProviderResult<AwsSecurityGroup>> {
        Box::pin(async move { self.read_security_group(&security_group_id).await })
    }

    fn authorize_tcp_ingress(
        &self,
        security_group_id: String,
        rule: TcpIngress,
    ) -> LocalFuture<'_, ProviderResult<()>> {
        Box::pin(async move {
            let parameters = ingress_parameters(&security_group_id, &rule);
            let error = match self
                .call(
                    "AuthorizeSecurityGroupIngress",
                    parameters,
                    AwsRequestSafety::Ambiguous,
                )
                .await
            {
                Ok(_) => return Ok(()),
                Err(error) if is_ambiguous_failure(&error) || is_duplicate_ingress(&error) => error,
                Err(error) => return Err(error),
            };

            // a lost response or a duplicate is success only if exactly this rule is there
            let group = self.read_security_group(&security_group_id).await?;
            if group.ingress.iter().any(|ingress| ingress.matches(&rule)) {
                Ok(())
            } else {
                Err(error)
            }
        })
    }

    fn revoke_tcp_ingress(
        &self,
        security_group_id: String,
        rule: TcpIngress,
    ) -> LocalFuture<'_, ProviderResult<()>> {
        Box::pin(async move {
            let parameters = ingress_parameters(&security_group_id, &rule);
            let error = match self
                .call(
                    "RevokeSecurityGroupIngress",
                    parameters,
                    AwsRequestSafety::Ambiguous,
                )
                .await
            {
                Ok(_) => return Ok(()),
                Err(error) if is_ambiguous_failure(&error) => error,
                Err(error) => return Err(error),
            };

            let group = self.read_security_group(&security_group_id).await?;
            if group.ingress.iter().all(|ingress| !ingress.matches(&rule)) {
                Ok(())
            } else {
                Err(error)
            }
        })
    }

    fn list_instances(
        &self,
        filter: InstanceFilter,
    ) -> LocalFuture<'_, ProviderResult<Vec<AwsInstance>>> {
        Box::pin(async move {
            let mut instances = Vec::new();
            let mut next_token = None;
            let mut seen_tokens = HashSet::new();
            for _ in 0..MAX_INVENTORY_PAGES {
                let response = self
                    .call(
                        "DescribeInstances",
                        paginated_filter(&filter, next_token.as_deref()),
                        AwsRequestSafety::ReadOnly,
                    )
                    .await?;
                let page = parse_instance_page(&response.body)?;
                instances.extend(page.items);
                let Some(token) = page.next_token else {
                    return Ok(instances);
                };
                if !seen_tokens.insert(token.clone()) {
                    return Err(ProviderError::invalid_response(
                        "AWS instance inventory pagination repeated a token",
                    ));
                }
                next_token = Some(token);
            }

            Err(ProviderError::invalid_response(
                "AWS instance inventory exceeded its page limit",
            ))
        })
    }

    fn describe_instance(
        &self,
        instance_id: String,
    ) -> LocalFuture<'_, ProviderResult<AwsInstance>> {
        Box::pin(async move {
            let response = self
                .call(
                    "DescribeInstances",
                    vec![query("InstanceId.1", &instance_id)],
                    AwsRequestSafety::ReadOnly,
                )
                .await?;
            parse_instance_page(&response.body)?
                .items
                .into_iter()
                .find(|instance| instance.id() == instance_id)
                .ok_or_else(|| not_found("AWS EC2 instance is absent"))
        })
    }

    fn stop_instance(&self, instance_id: String) -> LocalFuture<'_, ProviderResult<()>> {
        Box::pin(self.instance_action("StopInstances", instance_id))
    }

    fn start_instance(&self, instance_id: String) -> LocalFuture<'_, ProviderResult<()>> {
        Box::pin(self.instance_action("StartInstances", instance_id))
    }

    fn cancel_spot_instance_request(
        &self,
        spot_instance_request_id: String,
    ) -> LocalFuture<'_, ProviderResult<()>> {
        Box::pin(async move {
            self.call(
                "CancelSpotInstanceRequests",
                vec![query("SpotInstanceRequestId.1", &spot_instance_request_id)],
                AwsRequestSafety::Idempotent,
            )
            .await?;
            Ok(())
        })
    }

    fn modify_instance_user_data(
        &self,
        instance_id: String,
        user_data: String,
    ) -> LocalFuture<'_, ProviderResult<()>> {
        Box::pin(async move {
            self.call(
                "ModifyInstanceAttribute",
                vec![
                    query("InstanceId", &instance_id),
                    query("UserData.Value", &BASE64.encode(user_data.as_bytes())),
                ],
                AwsRequestSafety::Idempotent,
            )
            .await?;
            Ok(())
        })
    }

    fn describe_spot_instance_requests(
        &self,
        spot_instance_request_id: String,
    ) -> LocalFuture<'_, ProviderResult<Vec<AwsSpotInstanceRequest>>> {
        Box::pin(async move {
            let response = self
                .call(
                    "DescribeSpotInstanceRequests",
                    vec![query("SpotInstanceRequestId.1", &spot_instance_request_id)],
                    AwsRequestSafety::ReadOnly,
                )
                .await?;
            parse_spot_instance_requests(&response.body, Some(&spot_instance_request_id))
        })
    }

    fn describe_spot_instance_requests_for_instance(
        &self,
        instance_id: String,
    ) -> LocalFuture<'_, ProviderResult<Vec<AwsSpotInstanceRequest>>> {
        Box::pin(async move {
            let response = self
                .call(
                    "DescribeSpotInstanceRequests",
                    vec![
                        query("Filter.1.Name", "instance-id"),
                        query("Filter.1.Value.1", &instance_id),
                    ],
                    AwsRequestSafety::ReadOnly,
                )
                .await?;
            parse_spot_instance_requests(&response.body, None)
        })
    }

    fn create_fleet(
        &self,
        request: CreateFleetRequest,
    ) -> LocalFuture<'_, ProviderResult<CreateFleetResponse>> {
        Box::pin(async move {
            let response = self
                .call(
                    "CreateFleet",
                    create_fleet_parameters(&request),
                    AwsRequestSafety::Ambiguous,
                )
                .await?;
            parse_create_fleet(&response.body)
        })
    }

    fn terminate_instance(&self, instance_id: String) -> LocalFuture<'_, ProviderResult<()>> {
        Box::pin(self.instance_action("TerminateInstances", instance_id))
    }

    fn describe_spot_price_history(
        &self,
        query: SpotPriceQuery,
    ) -> LocalFuture<'_, ProviderResult<Vec<SpotPricePoint>>> {
        Box::pin(async move {
            if query.end < query.start {
                return Err(ProviderError::validation(
                    "a Spot price range must not end before it starts",
                ));
            }
            let mut points = Vec::new();
            let mut next_token = None;
            let mut seen_tokens = HashSet::new();
            let budget = u64::try_from(SPOT_PRICE_READ_BUDGET.as_millis()).unwrap_or(u64::MAX);
            let deadline = self.now_millis().saturating_add(budget);
            for _ in 0..MAX_INVENTORY_PAGES {
                let response = self
                    .read_once_before(
                        "DescribeSpotPriceHistory",
                        spot_price_parameters(&query, next_token.as_deref()),
                        deadline,
                    )
                    .await?;
                let page = parse_spot_price_page(&response.body)?;
                points.extend(page.items.into_iter().filter(|point: &SpotPricePoint| {
                    // a filter EC2 ignored must not price the wrong pool
                    point.instance_type == query.instance_type.as_str()
                        && point.availability_zone == query.availability_zone.as_str()
                }));
                let Some(token) = page.next_token else {
                    // EC2 lists the newest change first
                    points.sort_by_key(|point| point.timestamp);
                    return Ok(points);
                };
                if !seen_tokens.insert(token.clone()) {
                    return Err(ProviderError::invalid_response(
                        "AWS Spot price history pagination repeated a token",
                    ));
                }
                next_token = Some(token);
            }

            Err(ProviderError::invalid_response(
                "AWS Spot price history exceeded its page limit",
            ))
        })
    }
}

impl<T: HttpTransport, R: Runtime> Ec2Client<T, R> {
    async fn read_security_group(
        &self,
        security_group_id: &str,
    ) -> ProviderResult<AwsSecurityGroup> {
        let response = self
            .call(
                "DescribeSecurityGroups",
                vec![query("GroupId.1", security_group_id)],
                AwsRequestSafety::ReadOnly,
            )
            .await?;

        parse_security_group_page(&response.body)?
            .items
            .into_iter()
            .find(|group| group.id == security_group_id)
            .ok_or_else(|| not_found("AWS security group is absent"))
    }

    // stop, start and terminate move an instance toward one state, so a repeat is harmless
    async fn instance_action(&self, action: &str, instance_id: String) -> ProviderResult<()> {
        self.call(
            action,
            vec![query("InstanceId.1", &instance_id)],
            AwsRequestSafety::Idempotent,
        )
        .await?;

        Ok(())
    }
}

fn query(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

fn not_found(message: &str) -> ProviderError {
    ProviderError::new(ProviderErrorCode::NotFound, true, message)
}

fn ingress_parameters(security_group_id: &str, rule: &TcpIngress) -> Vec<(String, String)> {
    let port = rule.port.to_string();
    let (range_key, description_key) = if rule.source.is_ipv6() {
        (
            "IpPermissions.1.Ipv6Ranges.1.CidrIpv6",
            "IpPermissions.1.Ipv6Ranges.1.Description",
        )
    } else {
        (
            "IpPermissions.1.IpRanges.1.CidrIp",
            "IpPermissions.1.IpRanges.1.Description",
        )
    };

    vec![
        query("GroupId", security_group_id),
        query("IpPermissions.1.IpProtocol", "tcp"),
        query("IpPermissions.1.FromPort", &port),
        query("IpPermissions.1.ToPort", &port),
        query(range_key, rule.source.as_str()),
        query(description_key, &rule.description),
    ]
}

fn paginated_filter(filter: &InstanceFilter, next_token: Option<&str>) -> Vec<(String, String)> {
    let mut parameters = match filter {
        InstanceFilter::TagKey(key) => vec![
            query("Filter.1.Name", "tag-key"),
            query("Filter.1.Value.1", key),
        ],
        InstanceFilter::Tag(tag) => vec![
            query("Filter.1.Name", &format!("tag:{}", tag.key)),
            query("Filter.1.Value.1", &tag.value),
        ],
    };
    if let Some(next_token) = next_token {
        parameters.push(query("NextToken", next_token));
    }

    parameters
}

fn spot_price_parameters(
    range: &SpotPriceQuery,
    next_token: Option<&str>,
) -> Vec<(String, String)> {
    let mut parameters = vec![
        query("InstanceType.1", range.instance_type.as_str()),
        query("AvailabilityZone", range.availability_zone.as_str()),
        query("ProductDescription.1", SPOT_PRODUCT),
        query("StartTime", &rfc3339(range.start)),
        query("EndTime", &rfc3339(range.end)),
        query("MaxResults", SPOT_PRICE_PAGE_SIZE),
    ];
    if let Some(next_token) = next_token {
        parameters.push(query("NextToken", next_token));
    }

    parameters
}

/// Writes a time as EC2's Query API takes it, such as `2026-12-11T05:00:00.000Z`
fn rfc3339(at: UnixMillis) -> String {
    i64::try_from(at.as_millis())
        .ok()
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Reads a time EC2 wrote, such as `2026-12-11T05:00:00.000Z`
pub(crate) fn parse_ec2_time(value: &str) -> Option<UnixMillis> {
    let parsed = DateTime::parse_from_rfc3339(value.trim()).ok()?;
    UnixMillis::new(u64::try_from(parsed.timestamp_millis()).ok()?)
}

fn create_fleet_parameters(request: &CreateFleetRequest) -> Vec<(String, String)> {
    let template = "LaunchTemplateConfigs.1.LaunchTemplateSpecification";
    let mut parameters = vec![
        query("Type", "instant"),
        query("ClientToken", &request.client_token),
        query("TargetCapacitySpecification.TotalTargetCapacity", "1"),
        query(
            "TargetCapacitySpecification.DefaultTargetCapacityType",
            "spot",
        ),
        // AWS's recommended strategy: the cheapest of the pools least likely to be
        // interrupted
        query("SpotOptions.AllocationStrategy", "price-capacity-optimized"),
        // a one-time request that terminates, so an interrupted machine is gone with its
        // root volume and nothing relaunches it after its lease ends
        query("SpotOptions.InstanceInterruptionBehavior", "terminate"),
        query(
            &format!("{template}.LaunchTemplateId"),
            request.launch_template.id.as_str(),
        ),
        query(
            &format!("{template}.Version"),
            &request.launch_template.version.to_string(),
        ),
        query(
            &format!("{template}.LaunchTemplateSpecificationUserData"),
            &BASE64.encode(request.user_data.as_str().as_bytes()),
        ),
    ];
    for (index, pool) in request.pools.as_slice().iter().enumerate() {
        let prefix = format!("LaunchTemplateConfigs.1.Overrides.{}", index + 1);
        let device = format!("{prefix}.BlockDeviceMapping.1");
        parameters.extend([
            query(
                &format!("{prefix}.InstanceType"),
                pool.instance_type.as_str(),
            ),
            query(&format!("{prefix}.SubnetId"), pool.subnet_id.as_str()),
            query(
                &format!("{prefix}.AvailabilityZone"),
                pool.availability_zone.as_str(),
            ),
            // an instant fleet may give each override its own AMI, so x86 and Arm pools share
            // one launch
            query(&format!("{prefix}.ImageId"), pool.image.image_id.as_str()),
            query(&format!("{prefix}.MetadataOptions.HttpTokens"), "required"),
            query(
                &format!("{device}.DeviceName"),
                &pool.image.root_device_name,
            ),
            query(&format!("{device}.Ebs.VolumeType"), "gp3"),
            query(&format!("{device}.Ebs.Encrypted"), "true"),
            query(&format!("{device}.Ebs.DeleteOnTermination"), "true"),
            query(
                &format!("{device}.Ebs.VolumeSize"),
                &request.root_volume.size_gib().to_string(),
            ),
        ]);
        // left out at the baseline, so EC2 applies its gp3 defaults
        if let Some(performance) = request.root_volume.performance() {
            parameters.extend([
                query(
                    &format!("{device}.Ebs.Iops"),
                    &performance.iops().to_string(),
                ),
                query(
                    &format!("{device}.Ebs.Throughput"),
                    &performance.throughput_mibps().to_string(),
                ),
            ]);
        }
        if let Some(max_price) = &request.max_price {
            parameters.push(query(&format!("{prefix}.MaxPrice"), max_price.as_str()));
        }
    }
    // the fleet's Spot request cannot be tagged here; cleanup accepts it untagged
    for (index, resource_type) in ["fleet", "instance", "volume"].into_iter().enumerate() {
        append_tags(
            &mut parameters,
            &format!("TagSpecification.{}", index + 1),
            resource_type,
            &request.tags,
        );
    }

    parameters
}

fn append_tags(
    parameters: &mut Vec<(String, String)>,
    prefix: &str,
    resource_type: &str,
    tags: &[AwsTag],
) {
    parameters.push(query(&format!("{prefix}.ResourceType"), resource_type));
    for (index, tag) in tags.iter().enumerate() {
        parameters.push(query(&format!("{prefix}.Tag.{}.Key", index + 1), &tag.key));
        parameters.push(query(
            &format!("{prefix}.Tag.{}.Value", index + 1),
            &tag.value,
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU16, NonZeroU32};

    use super::{
        AmiId, Architecture, AvailabilityZone, AwsSpotInstanceRequestType, AwsTag,
        CreateFleetRequest, CreateFleetResponse, Ec2, Gp3Error, Gp3Performance, Gp3RootVolume,
        InstanceFilter, InstanceType, LaunchImage, LaunchPools, LaunchTemplate, LaunchTemplateId,
        SPOT_PRICE_READ_BUDGET, SpotMaxPrice, SpotPool, SpotPriceQuery, SubnetId, TcpIngress,
        UserData,
    };
    use cloudlease_core::time::UnixMillis;

    use crate::{
        aws::client::tests::{FakeTransport, block_on, client, ok, status},
        error::ProviderErrorCode,
        firewall::SourceCidr,
    };

    #[test]
    fn instance_inventory_reads_every_page_with_the_returned_next_token() {
        let transport = FakeTransport::with([
            ok(br"<DescribeInstancesResponse><reservationSet/><nextToken>page-2</nextToken></DescribeInstancesResponse>"),
            ok(br"<DescribeInstancesResponse><reservationSet/></DescribeInstancesResponse>"),
        ]);
        let client = client(transport.clone());

        let instances =
            block_on(client.list_instances(InstanceFilter::TagKey("rb-managed".to_owned())))
                .unwrap();

        assert!(instances.is_empty());
        let bodies = transport.bodies();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].contains("Filter.1.Name=tag-key&Filter.1.Value.1=rb-managed"));
        assert!(bodies[1].contains("NextToken=page-2"));
    }

    #[test]
    fn a_repeated_page_token_is_an_invalid_response() {
        let page = br"<DescribeInstancesResponse><reservationSet/><nextToken>again</nextToken></DescribeInstancesResponse>";
        let transport = FakeTransport::with([ok(page), ok(page)]);
        let client = client(transport);

        let error =
            block_on(client.list_instances(InstanceFilter::Tag(AwsTag::new("rb-owner", "prj_1"))))
                .unwrap_err();

        assert_eq!(error.code, ProviderErrorCode::InvalidResponse);
    }

    fn spot_query() -> SpotPriceQuery {
        SpotPriceQuery {
            instance_type: InstanceType::parse("c7a.8xlarge").unwrap(),
            availability_zone: AvailabilityZone::parse("us-east-1f").unwrap(),
            // 2026-12-11T01:00:00Z to 2026-12-11T06:00:00.250Z
            start: UnixMillis::new(1_796_950_800_000).unwrap(),
            end: UnixMillis::new(1_796_968_800_250).unwrap(),
        }
    }

    fn spot_item(price: &str, timestamp: &str) -> String {
        format!(
            "<item><instanceType>c7a.8xlarge</instanceType>\
             <productDescription>Linux/UNIX</productDescription><spotPrice>{price}</spotPrice>\
             <timestamp>{timestamp}</timestamp><availabilityZone>us-east-1f</availabilityZone>\
             </item>"
        )
    }

    #[test]
    fn spot_price_history_reads_every_page_and_returns_the_oldest_change_first() {
        let first = format!(
            "<DescribeSpotPriceHistoryResponse><requestId>r-1</requestId><spotPriceHistorySet>\
             {}{}</spotPriceHistorySet><nextToken>page-2</nextToken>\
             </DescribeSpotPriceHistoryResponse>",
            spot_item("1.269600", "2026-12-11T05:00:00.000Z"),
            spot_item("1.104300", "2026-12-11T03:00:00.000Z"),
        );
        // the last page ends with an empty token, as EC2 sends it
        let last = format!(
            "<DescribeSpotPriceHistoryResponse><requestId>r-2</requestId><spotPriceHistorySet>\
             {}</spotPriceHistorySet><nextToken></nextToken></DescribeSpotPriceHistoryResponse>",
            spot_item("1.000100", "2026-12-10T22:10:00.000Z"),
        );
        let transport = FakeTransport::with([ok(first.as_bytes()), ok(last.as_bytes())]);
        let client = client(transport.clone());

        let points = block_on(client.describe_spot_price_history(spot_query())).unwrap();

        let prices: Vec<_> = points
            .iter()
            .map(|point| point.spot_price.as_str())
            .collect();
        assert_eq!(prices, ["1.000100", "1.104300", "1.269600"]);
        let bodies = transport.bodies();
        assert_eq!(bodies.len(), 2);
        for expected in [
            "Action=DescribeSpotPriceHistory",
            "AvailabilityZone=us-east-1f",
            "EndTime=2026-12-11T06%3A00%3A00.250Z",
            "InstanceType.1=c7a.8xlarge",
            "MaxResults=1000",
            "ProductDescription.1=Linux%2FUNIX",
            "StartTime=2026-12-11T01%3A00%3A00.000Z",
            "Version=2016-11-15",
        ] {
            assert!(bodies[0].contains(expected), "{expected} in {}", bodies[0]);
        }
        assert!(!bodies[0].contains("NextToken"));
        assert!(bodies[1].contains("NextToken=page-2"));
    }

    #[test]
    fn spot_price_history_refuses_a_repeated_token_a_backward_range_and_other_pools() {
        let page = br"<DescribeSpotPriceHistoryResponse><spotPriceHistorySet/><nextToken>again</nextToken></DescribeSpotPriceHistoryResponse>";
        let transport = FakeTransport::with([ok(page), ok(page)]);
        let error =
            block_on(client(transport).describe_spot_price_history(spot_query())).unwrap_err();
        assert_eq!(error.code, ProviderErrorCode::InvalidResponse);

        let backward = SpotPriceQuery {
            end: UnixMillis::new(1).unwrap(),
            ..spot_query()
        };
        let transport = FakeTransport::with([]);
        let error =
            block_on(client(transport.clone()).describe_spot_price_history(backward)).unwrap_err();
        assert_eq!(error.code, ProviderErrorCode::Validation);
        assert!(transport.bodies().is_empty());

        // a point of another pool is never read as this one's price
        let other = format!(
            "<DescribeSpotPriceHistoryResponse><spotPriceHistorySet>{}{}\
             </spotPriceHistorySet></DescribeSpotPriceHistoryResponse>",
            spot_item("1.269600", "2026-12-11T05:00:00.000Z"),
            spot_item("9.999999", "2026-12-11T04:00:00.000Z").replace("us-east-1f", "us-east-1a"),
        );
        let transport = FakeTransport::with([ok(other.as_bytes())]);
        let points = block_on(client(transport).describe_spot_price_history(spot_query())).unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].spot_price, "1.269600");

        // EC2 refusing the permission keeps its class, so a caller can stop asking
        let denied = br"<Response><Errors><Error><Code>UnauthorizedOperation</Code><Message>You are not authorized to perform this operation.</Message></Error></Errors><RequestID>r-3</RequestID></Response>";
        let transport = FakeTransport::with([status(403, denied)]);
        let error =
            block_on(client(transport).describe_spot_price_history(spot_query())).unwrap_err();
        assert_eq!(error.code, ProviderErrorCode::PermissionDenied);
    }

    #[test]
    fn a_failing_spot_price_read_is_sent_once_within_its_budget() {
        // the caller retries a price read later, so a failure costs one bounded attempt
        let unavailable = br"<Response><Errors><Error><Code>Unavailable</Code><Message>slow down</Message></Error></Errors></Response>";
        let transport = FakeTransport::with([status(503, unavailable), status(503, unavailable)]);

        let error = block_on(client(transport.clone()).describe_spot_price_history(spot_query()))
            .unwrap_err();

        assert!(error.retryable);
        let requests = transport.requests.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].timeout, SPOT_PRICE_READ_BUDGET);
    }

    fn fleet_request() -> CreateFleetRequest {
        let image = |architecture, image_id: &str| LaunchImage {
            architecture,
            image_id: AmiId::parse(image_id).unwrap(),
            root_device_name: "/dev/sda1".to_owned(),
        };
        let pool = |instance_type: &str, zone: &str, subnet: &str, image| SpotPool {
            instance_type: InstanceType::parse(instance_type).unwrap(),
            availability_zone: AvailabilityZone::parse(zone).unwrap(),
            subnet_id: SubnetId::parse(subnet).unwrap(),
            image,
        };
        let x86 = image(Architecture::X86_64, "ami-01234567");
        let arm = image(Architecture::Arm64, "ami-89abcdef");
        CreateFleetRequest {
            launch_template: LaunchTemplate {
                id: LaunchTemplateId::parse("lt-0123456789abcdef0").unwrap(),
                version: NonZeroU32::new(3).unwrap(),
            },
            pools: LaunchPools::new(vec![
                pool("c8a.4xlarge", "us-east-1a", "subnet-0000000a", x86),
                pool("c7g.4xlarge", "us-east-1b", "subnet-0000000b", arm),
            ])
            .unwrap(),
            root_volume: Gp3RootVolume::baseline(NonZeroU16::new(150).unwrap()),
            max_price: Some(SpotMaxPrice::parse("0.45").unwrap()),
            user_data: UserData::parse("#!/bin/sh").unwrap(),
            tags: vec![AwsTag::new("clm-managed", "true")],
            client_token: "clm-instance-token".to_owned(),
        }
    }

    #[test]
    fn creates_an_instant_fleet_with_one_override_per_pool() {
        let transport = FakeTransport::with([ok(br"
            <CreateFleetResponse>
                <fleetId>fleet-01234567</fleetId>
                <errorSet>
                    <item>
                        <errorCode>InsufficientInstanceCapacity</errorCode>
                        <errorMessage>no capacity</errorMessage>
                        <launchTemplateAndOverrides>
                            <overrides>
                                <instanceType>c8a.4xlarge</instanceType>
                                <availabilityZone>us-east-1a</availabilityZone>
                                <subnetId>subnet-0000000a</subnetId>
                            </overrides>
                        </launchTemplateAndOverrides>
                        <lifecycle>spot</lifecycle>
                    </item>
                </errorSet>
                <fleetInstanceSet>
                    <item>
                        <instanceIds><item>i-01234567</item></instanceIds>
                        <instanceType>c7g.4xlarge</instanceType>
                        <launchTemplateAndOverrides>
                            <overrides>
                                <instanceType>c7g.4xlarge</instanceType>
                                <availabilityZone>us-east-1b</availabilityZone>
                                <subnetId>subnet-0000000b</subnetId>
                            </overrides>
                        </launchTemplateAndOverrides>
                        <lifecycle>spot</lifecycle>
                    </item>
                </fleetInstanceSet>
            </CreateFleetResponse>
        ")]);
        let client = client(transport.clone());

        let response = block_on(client.create_fleet(fleet_request())).unwrap();

        assert_eq!(response.fleet_id.as_deref(), Some("fleet-01234567"));
        assert_eq!(response.instances[0].instance_ids, ["i-01234567"]);
        assert_eq!(
            response.instances[0].overrides.availability_zone.as_deref(),
            Some("us-east-1b")
        );
        assert_eq!(response.errors[0].code, "InsufficientInstanceCapacity");
        assert_eq!(
            response.errors[0].overrides.subnet_id.as_deref(),
            Some("subnet-0000000a")
        );

        let body = &transport.bodies()[0];
        let template = "LaunchTemplateConfigs.1.LaunchTemplateSpecification";
        let second = "LaunchTemplateConfigs.1.Overrides.2";
        for expected in [
            "Action=CreateFleet".to_owned(),
            "Type=instant".to_owned(),
            "ClientToken=clm-instance-token".to_owned(),
            "TargetCapacitySpecification.TotalTargetCapacity=1".to_owned(),
            "TargetCapacitySpecification.DefaultTargetCapacityType=spot".to_owned(),
            "SpotOptions.AllocationStrategy=price-capacity-optimized".to_owned(),
            "SpotOptions.InstanceInterruptionBehavior=terminate".to_owned(),
            format!("{template}.LaunchTemplateId=lt-0123456789abcdef0"),
            format!("{template}.Version=3"),
            format!("{template}.LaunchTemplateSpecificationUserData=IyEvYmluL3No"),
            "LaunchTemplateConfigs.1.Overrides.1.InstanceType=c8a.4xlarge".to_owned(),
            format!("{second}.InstanceType=c7g.4xlarge"),
            format!("{second}.SubnetId=subnet-0000000b"),
            format!("{second}.AvailabilityZone=us-east-1b"),
            // each override launches the AMI of its type's architecture
            "LaunchTemplateConfigs.1.Overrides.1.ImageId=ami-01234567".to_owned(),
            format!("{second}.ImageId=ami-89abcdef"),
            format!("{second}.MaxPrice=0.45"),
            format!("{second}.MetadataOptions.HttpTokens=required"),
            format!("{second}.BlockDeviceMapping.1.DeviceName=%2Fdev%2Fsda1"),
            format!("{second}.BlockDeviceMapping.1.Ebs.Encrypted=true"),
            format!("{second}.BlockDeviceMapping.1.Ebs.VolumeType=gp3"),
            format!("{second}.BlockDeviceMapping.1.Ebs.VolumeSize=150"),
            format!("{second}.BlockDeviceMapping.1.Ebs.DeleteOnTermination=true"),
            "TagSpecification.1.ResourceType=fleet".to_owned(),
            "TagSpecification.2.ResourceType=instance".to_owned(),
            "TagSpecification.3.ResourceType=volume".to_owned(),
            "TagSpecification.3.Tag.1.Key=clm-managed&TagSpecification.3.Tag.1.Value=true"
                .to_owned(),
        ] {
            assert!(body.contains(&expected), "{expected} missing from {body}");
        }
        // a baseline volume leaves its performance to EC2's gp3 defaults
        assert!(!body.contains("Ebs.Iops"), "{body}");
        assert!(!body.contains("Ebs.Throughput"), "{body}");
        // a fleet cannot override the security group or the network interface
        assert!(!body.contains("SecurityGroup"), "{body}");
        assert!(!body.contains("NetworkInterface"), "{body}");
        assert!(!body.contains("spot-instances-request"), "{body}");
    }

    #[test]
    fn a_fleet_without_a_price_cap_sends_no_max_price() {
        let transport = FakeTransport::with([ok(b"<CreateFleetResponse/>")]);
        let client = client(transport.clone());

        let response = block_on(client.create_fleet(CreateFleetRequest {
            max_price: None,
            ..fleet_request()
        }))
        .unwrap();

        assert_eq!(response, CreateFleetResponse::default());
        assert!(!transport.bodies()[0].contains("MaxPrice"));
    }

    #[test]
    fn a_provisioned_root_volume_sends_its_iops_and_throughput_on_every_override() {
        let transport = FakeTransport::with([ok(b"<CreateFleetResponse/>")]);
        let client = client(transport.clone());
        let performance = Gp3Performance::new(16_000, 1_000).unwrap();
        let size = NonZeroU16::new(1_200).unwrap();

        block_on(client.create_fleet(CreateFleetRequest {
            root_volume: Gp3RootVolume::provisioned(size, performance).unwrap(),
            ..fleet_request()
        }))
        .unwrap();

        let body = &transport.bodies()[0];
        for index in [1, 2] {
            let device = format!("LaunchTemplateConfigs.1.Overrides.{index}.BlockDeviceMapping.1");
            for expected in [
                format!("{device}.Ebs.VolumeSize=1200"),
                format!("{device}.Ebs.Iops=16000"),
                format!("{device}.Ebs.Throughput=1000"),
            ] {
                assert!(body.contains(&expected), "{expected} missing from {body}");
            }
        }
    }

    #[test]
    fn gp3_performance_is_refused_outside_what_ec2_accepts() {
        let size = |gib: u16| NonZeroU16::new(gib).unwrap();
        let volume = |gib: u16, iops: u32, throughput: u32| {
            Gp3Performance::new(iops, throughput)
                .and_then(|performance| Gp3RootVolume::provisioned(size(gib), performance))
        };

        // each limit at its edge
        assert!(volume(160, 80_000, 2_000).is_ok());
        assert!(volume(8, 4_000, 1_000).is_ok());
        assert!(volume(6, 3_000, 125).is_ok());
        assert_eq!(
            volume(1_200, 2_999, 125),
            Err(Gp3Error::IopsOutOfRange(2_999))
        );
        assert_eq!(
            volume(1_200, 80_001, 125),
            Err(Gp3Error::IopsOutOfRange(80_001))
        );
        assert_eq!(
            volume(1_200, 16_000, 124),
            Err(Gp3Error::ThroughputOutOfRange(124))
        );
        assert_eq!(
            volume(1_200, 16_000, 2_001),
            Err(Gp3Error::ThroughputOutOfRange(2_001))
        );
        // 1,000 MiB/s needs 4,000 IOPS
        assert_eq!(
            volume(1_200, 3_999, 1_000),
            Err(Gp3Error::ThroughputAboveIops {
                throughput_mibps: 1_000,
                needed_iops: 4_000
            })
        );
        // 16,000 IOPS needs 32 GiB
        assert_eq!(
            volume(31, 16_000, 1_000),
            Err(Gp3Error::IopsAboveSize {
                size_gib: 31,
                max_iops: 15_500
            })
        );
    }

    #[test]
    fn a_spot_max_price_is_a_dollar_amount_ec2_accepts() {
        for valid in ["0.45", "1", "0.001", "0.001000", "12.5", "10"] {
            assert!(SpotMaxPrice::parse(valid).is_ok(), "{valid}");
        }
        let below_ec2_minimum = ["0.000999", "0.0009", "0.000001"];
        for invalid in ["0", "0.0", "", ".5", "1.", "-1", "1e3", "0.0000001", "$1"]
            .into_iter()
            .chain(below_ec2_minimum)
        {
            assert!(SpotMaxPrice::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn sends_idempotent_spot_lifecycle_actions() {
        let transport = FakeTransport::with([
            ok(b"<StopInstancesResponse/>"),
            ok(b"<StartInstancesResponse/>"),
            ok(b"<CancelSpotInstanceRequestsResponse/>"),
            ok(b"<ModifyInstanceAttributeResponse/>"),
            ok(br"
                <DescribeSpotInstanceRequestsResponse>
                    <spotInstanceRequestSet>
                        <item>
                            <spotInstanceRequestId>sir-01234567</spotInstanceRequestId>
                            <instanceId>i-01234567</instanceId>
                            <state>disabled</state>
                            <type>persistent</type>
                            <instanceInterruptionBehavior>stop</instanceInterruptionBehavior>
                        </item>
                    </spotInstanceRequestSet>
                </DescribeSpotInstanceRequestsResponse>
            "),
        ]);
        let client = client(transport.clone());

        block_on(client.stop_instance("i-01234567".to_owned())).unwrap();
        block_on(client.start_instance("i-01234567".to_owned())).unwrap();
        block_on(client.cancel_spot_instance_request("sir-01234567".to_owned())).unwrap();
        block_on(
            client.modify_instance_user_data("i-01234567".to_owned(), "#cloud-config".to_owned()),
        )
        .unwrap();
        let requests =
            block_on(client.describe_spot_instance_requests("sir-01234567".to_owned())).unwrap();
        assert_eq!(
            requests[0].request_type,
            AwsSpotInstanceRequestType::Persistent
        );

        let bodies = transport.bodies();
        assert!(bodies[0].contains("Action=StopInstances"));
        assert!(bodies[0].contains("InstanceId.1=i-01234567"));
        assert!(bodies[1].contains("Action=StartInstances"));
        assert!(bodies[2].contains("Action=CancelSpotInstanceRequests"));
        assert!(bodies[2].contains("SpotInstanceRequestId.1=sir-01234567"));
        assert!(bodies[3].contains("Action=ModifyInstanceAttribute"));
        assert!(bodies[3].contains("UserData.Value=I2Nsb3VkLWNvbmZpZw%3D%3D"));
        assert!(bodies[4].contains("Action=DescribeSpotInstanceRequests"));
    }

    #[test]
    fn a_duplicate_ingress_is_success_only_when_the_described_rule_exists() {
        let duplicate = br"<Response><Errors><Error><Code>InvalidPermission.Duplicate</Code></Error></Errors></Response>";
        let group = |description: &str| {
            format!(
                "<DescribeSecurityGroupsResponse><securityGroupInfo><item>\
                 <groupId>sg-01234567</groupId><groupName>shared</groupName>\
                 <ipPermissions><item><ipProtocol>tcp</ipProtocol><fromPort>22</fromPort>\
                 <toPort>22</toPort><ipRanges><item><cidrIp>2001:db8::/64</cidrIp>\
                 <description>{description}</description></item></ipRanges></item></ipPermissions>\
                 </item></securityGroupInfo></DescribeSecurityGroupsResponse>"
            )
        };
        let transport = FakeTransport::with([
            status(400, duplicate),
            ok(group("rb-ssh:prj_1:1").as_bytes()),
            status(400, duplicate),
            ok(group("rb-ssh:prj_1:2").as_bytes()),
        ]);
        let client = client(transport.clone());
        let rule = TcpIngress {
            port: 22,
            source: SourceCidr::parse("2001:db8::/64").unwrap(),
            description: "rb-ssh:prj_1:1".to_owned(),
        };

        block_on(client.authorize_tcp_ingress("sg-01234567".to_owned(), rule.clone())).unwrap();
        let error =
            block_on(client.authorize_tcp_ingress("sg-01234567".to_owned(), rule)).unwrap_err();

        assert_eq!(error.code, ProviderErrorCode::Conflict);
        assert!(transport.bodies()[0].contains(
            "IpPermissions.1.Ipv6Ranges.1.CidrIpv6=2001%3Adb8%3A%3A%2F64&IpPermissions.1.Ipv6Ranges.1.Description=rb-ssh%3Aprj_1%3A1"
        ));
    }
}
