//! The typed create request for one Compute Engine instance and the names it uses
//!
//! Every field is parsed into a type that can only hold a value Compute Engine accepts, or
//! that the adapter allows, so an invalid request fails before any API call:
//!
//! - [`GcpProvisioningModel`] picks Spot, On-Demand or Flex-start, and only Flex-start has
//!   a queue window
//! - [`GcpDiskType`] carries Hyperdisk performance only on Hyperdisk
//! - [`GcpZones`] is an ordered, non-empty list without repeats

use std::{num::NonZeroU8, time::Duration};

use crate::{
    error::{ProviderError, ProviderResult},
    validated::validated,
};

use super::auth::GcpServiceAccountEmail;

/// The largest `startup-script` metadata value Compute Engine accepts
pub const MAX_STARTUP_SCRIPT_BYTES: usize = 256 * 1024;

/// The most zones one create tries
pub const MAX_ZONES: usize = 16;

/// The shortest `maxRunDuration` Compute Engine accepts for Spot and On-Demand VMs
pub const MIN_RUN_DURATION: Duration = Duration::from_secs(30);

/// The longest `maxRunDuration` Compute Engine accepts for Spot and On-Demand VMs
pub const MAX_RUN_DURATION: Duration = Duration::from_secs(120 * 24 * 3_600);

/// The shortest `maxRunDuration` Compute Engine accepts for a Flex-start VM
pub const MIN_FLEX_RUN_DURATION: Duration = Duration::from_secs(10 * 60);

/// The longest `maxRunDuration` Compute Engine accepts for a Flex-start VM
pub const MAX_FLEX_RUN_DURATION: Duration = Duration::from_secs(7 * 24 * 3_600);

/// The shortest queue window of a queued Flex-start request
pub const MIN_FLEX_QUEUE: Duration = Duration::from_secs(90);

/// The longest queue window of a queued Flex-start request
pub const MAX_FLEX_QUEUE: Duration = Duration::from_secs(2 * 3_600);

/// The boot disk size bounds Compute Engine accepts, in GiB
pub const BOOT_DISK_GIB: std::ops::RangeInclusive<u32> = 10..=65_536;

/// Reports whether a value is an RFC 1035 label: a lowercase letter, then up to 62
/// lowercase letters, digits or dashes, not ending with a dash
pub(crate) fn is_dns_label(value: &str) -> bool {
    (1..=63).contains(&value.len())
        && value.starts_with(|character: char| character.is_ascii_lowercase())
        && !value.ends_with('-')
        && value.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
}

validated!(
    /// A zone, such as `us-central1-a`: a lowercase label with at least two single dashes
    ///
    /// It never holds `__`, so a [`ResourceId`](cloudlease_core::ids::ResourceId) can join a
    /// zone and an instance name with it.
    GcpZone,
    "a GCP zone must look like us-central1-a",
    |value| is_dns_label(value) && value.matches('-').count() >= 2 && !value.contains("--")
);

impl GcpZone {
    /// Returns the zone's region, such as `us-central1` for `us-central1-a`
    #[must_use]
    pub fn region(&self) -> &str {
        self.as_str()
            .rsplit_once('-')
            .map_or(self.as_str(), |(region, _)| region)
    }
}

validated!(
    /// An instance name: an RFC 1035 label of at most 63 characters
    GcpInstanceName,
    "a GCP instance name must be a lowercase letter followed by up to 62 lowercase letters, digits or dashes, not ending with a dash",
    is_dns_label
);

validated!(
    /// A network or subnetwork name in the pinned project, such as `default`
    GcpNetworkName,
    "a GCP network name must be a lowercase letter followed by up to 62 lowercase letters, digits or dashes, not ending with a dash",
    is_dns_label
);

validated!(
    /// A machine type, such as `n2-standard-8`, `g2-standard-4` or `a3-highgpu-8g`
    GcpMachineType,
    "a GCP machine type must be a lowercase letter followed by up to 62 lowercase letters, digits or dashes",
    is_dns_label
);

validated!(
    /// An accelerator type, such as `nvidia-tesla-t4` or `nvidia-l4`
    GcpAcceleratorType,
    "a GCP accelerator type must be a lowercase letter followed by up to 62 lowercase letters, digits or dashes",
    is_dns_label
);

validated!(
    /// A zone operation name, such as `operation-1765000000000-5f9a0b1c2d3e4-1a2b3c4d-5e6f7a8b`
    GcpOperationName,
    "a GCP operation name must be 1 to 128 letters, digits, dashes or underscores",
    |value| {
        (1..=128).contains(&value.len())
            && value.chars().all(|character| {
                character.is_ascii_alphanumeric() || character == '-' || character == '_'
            })
    }
);

validated!(
    /// The UUID that makes repeating one `instances.insert` return its first operation
    GcpRequestId,
    "a GCP request ID must be a lowercase hyphenated UUID",
    |value| {
        let groups: Vec<&str> = value.split('-').collect();
        groups.iter().map(|group| group.len()).eq([8, 4, 4, 4, 12])
            && groups.iter().all(|group| {
                group
                    .chars()
                    .all(|character| matches!(character, '0'..='9' | 'a'..='f'))
            })
            && value
                .chars()
                .any(|character| character != '0' && character != '-')
    }
);

validated!(
    /// A boot image, `projects/{project}/global/images/{image}` or
    /// `projects/{project}/global/images/family/{family}`, such as
    /// `projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64`
    ///
    /// Public images live in other projects, so this is the one reference that may name a
    /// project other than the pinned one; reading an image creates nothing there.
    GcpImageRef,
    "a GCP image must be projects/{project}/global/images/{image} or projects/{project}/global/images/family/{family}",
    |value| {
        let parts: Vec<&str> = value.split('/').collect();
        let project = |name: &str| (6..=30).contains(&name.len()) && is_dns_label(name);
        match parts.as_slice() {
            ["projects", owner, "global", "images", image] => project(owner) && is_dns_label(image),
            ["projects", owner, "global", "images", "family", family] => {
                project(owner) && is_dns_label(family)
            }
            _ => false,
        }
    }
);

validated!(
    /// The shell script a VM runs as root at boot, from its `startup-script` metadata:
    /// non-empty and at most 256 KiB
    GcpStartupScript,
    "a GCP startup script must be non-empty and at most 256 KiB",
    |value| !value.trim().is_empty() && value.len() <= MAX_STARTUP_SCRIPT_BYTES
);

/// The ordered zones one create tries, falling back to the next on a stockout
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcpZones(Vec<GcpZone>);

impl GcpZones {
    /// Checks there are 1 to [`MAX_ZONES`] zones and none repeats
    pub fn new(zones: Vec<GcpZone>) -> ProviderResult<Self> {
        if zones.is_empty() || zones.len() > MAX_ZONES {
            return Err(ProviderError::validation(format!(
                "a GCP create must try from 1 through {MAX_ZONES} zones"
            )));
        }
        let repeated = zones
            .iter()
            .enumerate()
            .any(|(index, zone)| zones[..index].contains(zone));
        if repeated {
            return Err(ProviderError::validation(
                "a GCP create must not try a zone twice",
            ));
        }

        Ok(Self(zones))
    }

    /// Returns the zones in the order they are tried
    #[must_use]
    pub fn as_slice(&self) -> &[GcpZone] {
        &self.0
    }
}

/// How long a queued Flex-start request may wait for capacity
///
/// Zero asks for capacity now, in any of the spec's zones in turn. A queued request waits
/// from [`MIN_FLEX_QUEUE`] through [`MAX_FLEX_QUEUE`] in its first zone that accepts it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GcpFlexQueue(u32);

impl GcpFlexQueue {
    /// Asks for capacity now
    pub const IMMEDIATE: Self = Self(0);

    /// Checks the window is zero or from 90 seconds through 2 hours
    pub fn new(window: Duration) -> ProviderResult<Self> {
        if !window.is_zero() && !(MIN_FLEX_QUEUE..=MAX_FLEX_QUEUE).contains(&window) {
            return Err(ProviderError::validation(
                "a Flex-start queue window must be 0 or from 90 seconds through 2 hours",
            ));
        }
        if window.subsec_nanos() != 0 {
            return Err(ProviderError::validation(
                "a Flex-start queue window must be whole seconds",
            ));
        }
        let seconds = u32::try_from(window.as_secs())
            .map_err(|_| ProviderError::validation("a Flex-start queue window is out of range"))?;

        Ok(Self(seconds))
    }

    /// Returns the window in seconds
    #[must_use]
    pub const fn as_secs(self) -> u32 {
        self.0
    }

    /// Reports whether the request waits in a queue
    #[must_use]
    pub const fn is_queued(self) -> bool {
        self.0 > 0
    }
}

/// How Compute Engine provisions the VM
///
/// Every model sets `automaticRestart` off and `onHostMaintenance` to `TERMINATE`, and sets
/// `instanceTerminationAction` to `DELETE` for Spot preemption and any `maxRunDuration`
/// ceiling. A VM stopped by host maintenance stays `TERMINATED` until cloudlease deletes it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GcpProvisioningModel {
    /// A Spot VM, which Compute Engine may reclaim at any time
    Spot,
    /// A standard On-Demand VM
    OnDemand,
    /// A Flex-start VM from the Dynamic Workload Scheduler, which runs for at most seven
    /// days and needs a lease ceiling
    FlexStart(GcpFlexQueue),
}

impl GcpProvisioningModel {
    /// Returns the `scheduling.provisioningModel` value
    #[must_use]
    pub const fn api_name(self) -> &'static str {
        match self {
            Self::Spot => "SPOT",
            Self::OnDemand => "STANDARD",
            Self::FlexStart(_) => "FLEX_START",
        }
    }

    /// Returns the queue window of a queued Flex-start request
    #[must_use]
    pub const fn queue(self) -> Option<GcpFlexQueue> {
        match self {
            Self::FlexStart(queue) if queue.is_queued() => Some(queue),
            _ => None,
        }
    }

    /// Returns the `maxRunDuration` bounds Compute Engine accepts for the model
    #[must_use]
    pub const fn run_duration_bounds(self) -> (Duration, Duration) {
        match self {
            Self::Spot | Self::OnDemand => (MIN_RUN_DURATION, MAX_RUN_DURATION),
            Self::FlexStart(_) => (MIN_FLEX_RUN_DURATION, MAX_FLEX_RUN_DURATION),
        }
    }
}

/// Hyperdisk Balanced performance; Compute Engine picks a default for any part left out
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GcpHyperdiskPerformance {
    /// Provisioned IOPS
    pub provisioned_iops: Option<u32>,
    /// Provisioned throughput, in MiB/s
    pub provisioned_throughput_mibps: Option<u32>,
}

/// A boot disk type
///
/// Only Hyperdisk takes provisioned performance, so no other type can carry it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GcpDiskType {
    /// `pd-balanced`
    PdBalanced,
    /// `pd-ssd`
    PdSsd,
    /// `pd-standard`
    PdStandard,
    /// `hyperdisk-balanced`, which newer machine series such as C4, A3 Ultra and G4 need
    HyperdiskBalanced(GcpHyperdiskPerformance),
}

impl GcpDiskType {
    /// Returns the disk type name
    #[must_use]
    pub const fn api_name(self) -> &'static str {
        match self {
            Self::PdBalanced => "pd-balanced",
            Self::PdSsd => "pd-ssd",
            Self::PdStandard => "pd-standard",
            Self::HyperdiskBalanced(_) => "hyperdisk-balanced",
        }
    }
}

/// The boot disk, deleted with its VM
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GcpBootDisk {
    size_gib: u32,
    disk_type: GcpDiskType,
}

impl GcpBootDisk {
    /// Checks the size is within [`BOOT_DISK_GIB`]
    pub fn new(size_gib: u32, disk_type: GcpDiskType) -> ProviderResult<Self> {
        if !BOOT_DISK_GIB.contains(&size_gib) {
            return Err(ProviderError::validation(
                "a GCP boot disk must be from 10 through 65536 GiB",
            ));
        }

        Ok(Self {
            size_gib,
            disk_type,
        })
    }

    /// Returns the size in GiB
    #[must_use]
    pub const fn size_gib(&self) -> u32 {
        self.size_gib
    }

    /// Returns the disk type
    #[must_use]
    pub const fn disk_type(&self) -> GcpDiskType {
        self.disk_type
    }
}

/// GPUs attached to an N1 VM
///
/// Accelerator-optimized types such as A2, A3, G2 and G4 come with their GPUs, so a spec
/// for one lists none.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcpAccelerator {
    /// The GPU type
    pub accelerator_type: GcpAcceleratorType,
    /// How many
    pub count: NonZeroU8,
}

/// The VM's network interface, in the pinned project
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcpNetworkConfig {
    /// The VPC network, such as `default`
    pub network: GcpNetworkName,
    /// The subnetwork in each zone's region; a custom-mode network needs one with this
    /// name in every region the spec's zones are in
    pub subnetwork: Option<GcpNetworkName>,
    /// Whether the VM gets an ephemeral public IPv4 address
    pub assign_public_ip: bool,
    /// Whether the interface is gVNIC rather than VirtIO, which A3, G4, C4 and other newer
    /// series need
    pub gvnic: bool,
}

/// One Compute Engine VM to create
///
/// The adapter adds the parts that are not options: the instance name and labels, a boot
/// disk and local SSDs deleted with the VM, `enable-oslogin` off, `block-project-ssh-keys`
/// on, and scheduling that deletes the VM on preemption or run-duration expiry rather than
/// restarting it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcpInstanceSpec {
    /// The zones to try, in order
    pub zones: GcpZones,
    /// The machine type
    pub machine_type: GcpMachineType,
    /// Spot, On-Demand or Flex-start
    pub provisioning: GcpProvisioningModel,
    /// The boot image
    pub source_image: GcpImageRef,
    /// The boot disk
    pub boot_disk: GcpBootDisk,
    /// Local NVMe SSDs to attach; types that come with their own, such as `-lssd` types,
    /// take none
    pub local_ssd_count: u8,
    /// GPUs to attach, for N1 types only
    pub accelerators: Vec<GcpAccelerator>,
    /// The network interface
    pub network: GcpNetworkConfig,
    /// The service account the VM runs as, with no OAuth scopes; it must belong to the
    /// pinned project. `None` gives the VM no service account at all, never the project's
    /// default Compute Engine account
    pub vm_service_account: Option<GcpServiceAccountEmail>,
    /// The boot script
    pub startup_script: GcpStartupScript,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{GcpFlexQueue, GcpImageRef, GcpInstanceName, GcpRequestId, GcpZone, GcpZones};

    #[test]
    fn zones_parse_and_name_their_region() {
        let zone = GcpZone::parse("northamerica-northeast1-a").unwrap();
        assert_eq!(zone.region(), "northamerica-northeast1");
        for invalid in [
            "us-central1",
            "US-central1-a",
            "us--central1-a",
            "us_central1-a",
            "",
        ] {
            assert!(GcpZone::parse(invalid).is_err(), "{invalid}");
        }
        assert!(
            GcpZones::new(vec![
                GcpZone::parse("us-central1-a").unwrap(),
                GcpZone::parse("us-central1-a").unwrap(),
            ])
            .is_err()
        );
        assert!(GcpZones::new(Vec::new()).is_err());
    }

    #[test]
    fn names_and_images_refuse_paths() {
        assert!(GcpInstanceName::parse("cl-0123456789abcdef").is_ok());
        for invalid in ["Cl-1", "1cl", "cl-", "cl/x", "cl.x", &"a".repeat(64)] {
            assert!(GcpInstanceName::parse(invalid).is_err(), "{invalid}");
        }
        assert!(
            GcpImageRef::parse(
                "projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64"
            )
            .is_ok()
        );
        assert!(GcpImageRef::parse("projects/cos-cloud/global/images/cos-117-lts").is_ok());
        for invalid in [
            "ubuntu-2404",
            "projects/../global/images/x",
            "https://evil.example/projects/x/global/images/y",
            "projects/ubuntu-os-cloud/global/images/family/",
        ] {
            assert!(GcpImageRef::parse(invalid).is_err(), "{invalid}");
        }
        assert!(GcpRequestId::parse("00000000-0000-0000-0000-000000000000").is_err());
        assert!(GcpRequestId::parse("0123abcd-0123-8abc-8def-0123456789ab").is_ok());
    }

    #[test]
    fn flex_queue_windows_are_zero_or_ninety_seconds_to_two_hours() {
        assert_eq!(
            GcpFlexQueue::new(Duration::ZERO).unwrap(),
            GcpFlexQueue::IMMEDIATE
        );
        assert_eq!(
            GcpFlexQueue::new(Duration::from_secs(90))
                .unwrap()
                .as_secs(),
            90
        );
        assert_eq!(
            GcpFlexQueue::new(Duration::from_secs(7_200))
                .unwrap()
                .as_secs(),
            7_200
        );
        for invalid in [1, 89, 7_201, 86_400] {
            assert!(
                GcpFlexQueue::new(Duration::from_secs(invalid)).is_err(),
                "{invalid}"
            );
        }
        assert!(GcpFlexQueue::new(Duration::from_millis(90_500)).is_err());
    }
}
