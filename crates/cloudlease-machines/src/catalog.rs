//! What an AWS class needs, and the instance types that meet it
//!
//! An AWS class names requirements rather than instance types: architectures, a vCPU and
//! memory range, local storage, a baseline network bandwidth and exclusions. The Worker
//! expands them at config load into every Spot pool (instance type and zone) that meets them,
//! from a catalog of the region's instance types committed with the code, and one launch
//! offers EC2 all of those pools. A class that meets no pool, or more than a launch may
//! offer, is refused at load with the reason.
//!
//! The catalog is `catalog/aws-<region>.tsv`, written by `infra/aws-machines/catalog.sh` from
//! `DescribeInstanceTypes` and `DescribeInstanceTypeOfferings`. It lists current-generation
//! types sold as Spot that run x86_64 or arm64, with the zones each is offered in. A type
//! AWS adds later is offered once the catalog is regenerated and deployed.

use std::{
    collections::BTreeSet,
    num::{NonZeroU32, NonZeroUsize},
    sync::OnceLock,
};

use cloudlease_provider::aws::{
    Architecture, AvailabilityZone, AwsRegion, InstanceType, LaunchImage, MAX_LAUNCH_POOLS,
    SpotPool,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{money::MicroUsd, provider::AwsZone};

const US_EAST_1: &str = include_str!("../catalog/aws-us-east-1.tsv");

/// An inclusive range of whole units with an optional top, such as vCPUs
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct Range {
    min: u32,
    max: Option<u32>,
}

impl Range {
    /// Checks that `max`, when set, is at least `min`
    pub fn new(min: u32, max: Option<u32>) -> Result<Self, RequirementsError> {
        if max.is_some_and(|max| max < min) {
            return Err(RequirementsError::EmptyRange);
        }

        Ok(Self { min, max })
    }

    /// Returns the bottom of the range
    #[must_use]
    pub const fn min(self) -> u32 {
        self.min
    }

    /// Returns the top of the range, or `None` when it has none
    #[must_use]
    pub const fn max(self) -> Option<u32> {
        self.max
    }

    fn contains(self, value: u64) -> bool {
        value >= u64::from(self.min) && self.max.is_none_or(|max| value <= u64::from(max))
    }
}

impl<'de> Deserialize<'de> for Range {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            min: u32,
            max: Option<u32>,
        }

        let raw = Raw::deserialize(deserializer)?;
        Self::new(raw.min, raw.max).map_err(serde::de::Error::custom)
    }
}

/// The instance store a class needs; disks must be SSD wherever a class allows them, since
/// the boot helper stripes them into build scratch
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum LocalStorage {
    /// Only types without instance store
    Excluded,
    /// Types with SSD instance store or none
    Any,
    /// Only types with at least this many GB of SSD instance store
    Required {
        /// The smallest total size, in GB as EC2 reports it
        min_total_gb: NonZeroU32,
    },
}

/// An instance type pattern, such as `c5*` or `*.metal*`, where `*` matches any run of
/// characters, as EC2's `ExcludedInstanceTypes` reads it
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TypePattern(String);

impl TypePattern {
    /// Checks a pattern: 1 to 30 lowercase letters, digits, `.`, `-` and `*`
    pub fn parse(pattern: &str) -> Result<Self, RequirementsError> {
        let valid = (1..=30).contains(&pattern.len())
            && pattern.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b".-*".contains(&byte)
            });
        if !valid {
            return Err(RequirementsError::InvalidPattern(pattern.to_owned()));
        }

        Ok(Self(pattern.to_owned()))
    }

    /// Returns the pattern as written
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Reports whether the whole of `name` matches
    #[must_use]
    pub fn matches(&self, name: &str) -> bool {
        glob(self.0.as_bytes(), name.as_bytes())
    }
}

// `*` matches any run, every other byte itself; backtracks to the last `*` on a mismatch
fn glob(pattern: &[u8], name: &[u8]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, n));
            p += 1;
        } else if p < pattern.len() && pattern[p] == name[n] {
            p += 1;
            n += 1;
        } else if let Some((star_p, star_n)) = star {
            p = star_p + 1;
            n = star_n + 1;
            star = Some((star_p, star_n + 1));
        } else {
            return false;
        }
    }

    pattern[p..].iter().all(|byte| *byte == b'*')
}

/// What a job needs from an AWS machine
///
/// Previous generations and HDD instance store never match. Burstable (T) types of a family
/// with a known surplus credit rate (T3, T3a and T4g), bare metal and accelerators (GPUs,
/// FPGAs, Inferentia, Trainium) match only when a class allows them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Requirements {
    architectures: BTreeSet<Architecture>,
    vcpus: Range,
    memory_gib: Range,
    local_storage: LocalStorage,
    min_network_gbps: Option<NonZeroU32>,
    burstable: bool,
    bare_metal: bool,
    accelerators: bool,
    excluded: Vec<TypePattern>,
}

/// Requirements that can never be met, whatever the catalog holds
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum RequirementsError {
    /// No architecture is allowed
    #[error("architectures must name x86_64, arm64 or both")]
    NoArchitecture,
    /// A range's top is below its bottom
    #[error("max must be at least min")]
    EmptyRange,
    /// The vCPU range starts at zero
    #[error("vcpus.min must be at least 1")]
    NoVcpus,
    /// A type pattern holds something EC2 would not accept
    #[error(
        "{0:?} must be 1 to 30 lowercase letters, digits, `.`, `-` and `*`, such as c5* or *.metal*"
    )]
    InvalidPattern(String),
}

/// The fields of [`Requirements`], before they are checked
#[derive(Clone, Debug)]
pub struct RequirementsParts {
    /// The architectures a job runs on
    pub architectures: Vec<Architecture>,
    /// The vCPUs
    pub vcpus: Range,
    /// The memory, in GiB
    pub memory_gib: Range,
    /// The instance store
    pub local_storage: LocalStorage,
    /// The least baseline network bandwidth, in Gbps
    pub min_network_gbps: Option<NonZeroU32>,
    /// Whether burstable (T) types of a family with a known surplus credit rate match
    pub burstable: bool,
    /// Whether bare metal types match
    pub bare_metal: bool,
    /// Whether types with accelerators match
    pub accelerators: bool,
    /// Types that never match
    pub excluded: Vec<TypePattern>,
}

impl Requirements {
    /// Checks requirements that need no catalog: at least one architecture and vCPU
    pub fn new(parts: RequirementsParts) -> Result<Self, RequirementsError> {
        let architectures: BTreeSet<_> = parts.architectures.into_iter().collect();
        if architectures.is_empty() {
            return Err(RequirementsError::NoArchitecture);
        }
        if parts.vcpus.min == 0 {
            return Err(RequirementsError::NoVcpus);
        }

        Ok(Self {
            architectures,
            vcpus: parts.vcpus,
            memory_gib: parts.memory_gib,
            local_storage: parts.local_storage,
            min_network_gbps: parts.min_network_gbps,
            burstable: parts.burstable,
            bare_metal: parts.bare_metal,
            accelerators: parts.accelerators,
            excluded: parts.excluded,
        })
    }

    /// Returns the architectures a job runs on
    #[must_use]
    pub const fn architectures(&self) -> &BTreeSet<Architecture> {
        &self.architectures
    }

    /// Returns the vCPUs
    #[must_use]
    pub const fn vcpus(&self) -> Range {
        self.vcpus
    }

    /// Returns the memory, in GiB
    #[must_use]
    pub const fn memory_gib(&self) -> Range {
        self.memory_gib
    }

    /// Returns the instance store
    #[must_use]
    pub const fn local_storage(&self) -> LocalStorage {
        self.local_storage
    }

    /// Returns the least baseline network bandwidth, in Gbps
    #[must_use]
    pub const fn min_network_gbps(&self) -> Option<NonZeroU32> {
        self.min_network_gbps
    }

    /// Reports whether burstable (T) types of a family with a known surplus credit rate match
    #[must_use]
    pub const fn burstable(&self) -> bool {
        self.burstable
    }

    /// Reports whether bare metal types match
    #[must_use]
    pub const fn bare_metal(&self) -> bool {
        self.bare_metal
    }

    /// Reports whether types with accelerators match
    #[must_use]
    pub const fn accelerators(&self) -> bool {
        self.accelerators
    }

    /// Returns the types that never match: the class's own patterns, then its region's
    #[must_use]
    pub fn excluded(&self) -> &[TypePattern] {
        &self.excluded
    }

    fn matches(&self, offered: &CatalogType) -> bool {
        let storage = match (self.local_storage, offered.storage) {
            (LocalStorage::Excluded | LocalStorage::Any, Storage::None) => true,
            (LocalStorage::Any, Storage::Ssd { .. }) => true,
            (LocalStorage::Required { min_total_gb }, Storage::Ssd { total_gb }) => {
                total_gb >= min_total_gb.get()
            }
            _ => false,
        };
        let network = self.min_network_gbps.is_none_or(|min| {
            offered.network_milli_gbps >= u64::from(min.get()).saturating_mul(1_000)
        });
        let name = offered.name.as_str();
        let burstable = match offered.burstable {
            Burstable::Fixed => true,
            Burstable::Credits { .. } => self.burstable,
            // a rate the Worker does not know cannot be counted in the class's price
            Burstable::Unpriced => false,
        };

        self.architectures.contains(&offered.architecture)
            && self.vcpus.contains(u64::from(offered.vcpus))
            && self.memory_fits(offered.memory_mib)
            && storage
            && network
            && burstable
            && (self.bare_metal || !offered.bare_metal)
            && (self.accelerators || !offered.accelerator)
            && !self.excluded.iter().any(|pattern| pattern.matches(name))
    }

    // compared in MiB, so a type with 0.5 GiB over a whole number is not rounded down
    fn memory_fits(&self, memory_mib: u64) -> bool {
        let min = u64::from(self.memory_gib.min) * 1024;
        let max = self.memory_gib.max.map(|max| u64::from(max) * 1024);

        memory_mib >= min && max.is_none_or(|max| memory_mib <= max)
    }
}

/// Instance store as the catalog lists it
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Storage {
    None,
    Ssd { total_gb: u32 },
    // HDD, or HDD and SSD together
    Other,
}

/// Whether a type bills surplus CPU credits beyond its Spot price
///
/// A burstable (T) type in unlimited mode, the default for T3, T3a and T4g, bills each vCPU
/// that runs above its baseline after its earned credits run out, on top of the instance.
/// Only the families whose Linux rate is listed here can match a class.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Burstable {
    /// Not burstable: the instance price is all it bills
    Fixed,
    /// A burstable family and the most it bills per vCPU-hour in surplus credits
    Credits { per_vcpu_hour: MicroUsd },
    /// A burstable family with no rate here, such as T2, T8i or T9g
    Unpriced,
}

impl Burstable {
    // AWS's Linux surplus credit rates: $0.05 per vCPU-hour for T3 and T3a, $0.04 for T4g
    fn of_family(name: &str) -> Self {
        let family = name.split_once('.').map_or(name, |(family, _)| family);
        match family {
            "t3" | "t3a" => Self::Credits {
                per_vcpu_hour: MicroUsd::new(50_000),
            },
            "t4g" => Self::Credits {
                per_vcpu_hour: MicroUsd::new(40_000),
            },
            _ => Self::Unpriced,
        }
    }
}

/// The Spot pools a class's requirements meet, and what they may bill beyond the Spot price
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Expansion {
    /// Every pool, types with the fewest vCPUs and least memory first, each in the zones' order
    pub pools: Vec<SpotPool>,
    /// The most any pool's type bills per hour in surplus credits, every vCPU running above
    /// its baseline; zero when no burstable type matched
    pub surplus_credits_per_hour: MicroUsd,
}

/// One instance type of a region, and the zones that offer it
#[derive(Clone, Debug, Eq, PartialEq)]
struct CatalogType {
    name: InstanceType,
    architecture: Architecture,
    vcpus: u32,
    memory_mib: u64,
    storage: Storage,
    network_milli_gbps: u64,
    burstable: Burstable,
    bare_metal: bool,
    accelerator: bool,
    // zone suffixes such as `a`, appended to the region's name
    zones: Vec<String>,
}

/// A region's instance types
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Catalog {
    region: String,
    // the date line of the header, such as `2026-12-02`
    generated: String,
    types: Vec<CatalogType>,
}

/// Why a catalog or a class's expansion failed
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum CatalogError {
    /// The Worker has no catalog for the region
    #[error("no instance-type catalog for {0}; generate one with infra/aws-machines/catalog.sh")]
    NoCatalog(String),
    /// A catalog line does not parse
    #[error("the {region} catalog line {line} does not parse: {reason}")]
    Malformed {
        /// The region
        region: String,
        /// The 1-based line
        line: usize,
        /// What is wrong
        reason: String,
    },
    /// An allowed architecture has no AMI in the region's launch fields
    #[error("architectures: {0} has no image in aws_launch")]
    NoImage(Architecture),
    /// Nothing in the catalog meets the requirements in the zones
    #[error(
        "no current-generation Spot type in the {region} catalog of {generated} meets these \
         requirements in {zones}"
    )]
    NoPools {
        /// The region
        region: String,
        /// The catalog's date
        generated: String,
        /// The zones searched
        zones: String,
    },
    /// More pools meet the requirements than a launch may offer
    #[error(
        "{pools} Spot pools ({types} instance types) meet these requirements in {zones}; a \
         launch offers at most {MAX_LAUNCH_POOLS}, so narrow vcpus or memory_gib, or add \
         exclude_types"
    )]
    TooManyPools {
        /// The pools found
        pools: usize,
        /// The types among them
        types: usize,
        /// The zones searched
        zones: String,
    },
}

impl Catalog {
    /// Returns the committed catalog of `region`, parsed once per isolate
    pub fn for_region(region: &AwsRegion) -> Result<&'static Self, CatalogError> {
        static US_EAST_1_PARSED: OnceLock<Result<Catalog, CatalogError>> = OnceLock::new();

        match region.as_str() {
            "us-east-1" => US_EAST_1_PARSED
                .get_or_init(|| Self::parse("us-east-1", US_EAST_1))
                .as_ref()
                .map_err(Clone::clone),
            other => Err(CatalogError::NoCatalog(other.to_owned())),
        }
    }

    /// Parses a catalog in the form `catalog.sh` writes
    pub fn parse(region: &str, text: &str) -> Result<Self, CatalogError> {
        let malformed = |line: usize, reason: &str| CatalogError::Malformed {
            region: region.to_owned(),
            line,
            reason: reason.to_owned(),
        };
        let generated = text
            .lines()
            .find_map(|line| {
                let rest = line.strip_prefix("# from ")?;
                let (_, date) = rest.split_once(" on ")?;
                date.split(';').next().map(str::to_owned)
            })
            .ok_or_else(|| malformed(1, "no `# from ... on <date>` header"))?;

        let mut types = Vec::new();
        for (index, line) in text.lines().enumerate() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let number = index + 1;
            types.push(parse_line(line).map_err(|reason| malformed(number, reason))?);
        }
        if types.is_empty() {
            return Err(malformed(1, "no instance types"));
        }

        Ok(Self {
            region: region.to_owned(),
            generated,
            types,
        })
    }

    /// Returns the date the catalog was generated, such as `2026-12-02`
    #[must_use]
    pub fn generated(&self) -> &str {
        &self.generated
    }

    /// Returns every pool that meets `requirements` in `zones`, each launching the image of
    /// its type's architecture: types with the fewest vCPUs and least memory first, each in
    /// the zones' order; and the most a matched burstable type bills in surplus credits
    ///
    /// # Errors
    ///
    /// Refuses requirements that allow an architecture without an image, or that meet no
    /// pool or more than [`MAX_LAUNCH_POOLS`].
    pub fn pools(
        &self,
        requirements: &Requirements,
        zones: &[AwsZone],
        images: &[LaunchImage],
    ) -> Result<Expansion, CatalogError> {
        let image = |architecture| {
            images
                .iter()
                .find(|image| image.architecture == architecture)
        };
        if let Some(missing) = requirements
            .architectures
            .iter()
            .find(|architecture| image(**architecture).is_none())
        {
            return Err(CatalogError::NoImage(*missing));
        }

        let mut matching: Vec<&CatalogType> = self
            .types
            .iter()
            .filter(|offered| requirements.matches(offered))
            .collect();
        matching.sort_by(|a, b| {
            (a.vcpus, a.memory_mib, a.name.as_str()).cmp(&(b.vcpus, b.memory_mib, b.name.as_str()))
        });
        let mut pools = Vec::new();
        let mut types = 0;
        let mut surplus_credits_per_hour = MicroUsd::ZERO;
        for offered in matching {
            let Some(image) = image(offered.architecture) else {
                continue;
            };
            let before = pools.len();
            for zone in zones {
                if offered.offered_in(&self.region, &zone.zone) {
                    pools.push(SpotPool {
                        instance_type: offered.name.clone(),
                        availability_zone: zone.zone.clone(),
                        subnet_id: zone.subnet_id.clone(),
                        image: image.clone(),
                    });
                }
            }
            if pools.len() > before {
                types += 1;
                if let Burstable::Credits { per_vcpu_hour } = offered.burstable {
                    let surplus = MicroUsd::new(per_vcpu_hour.micros() * u64::from(offered.vcpus));
                    surplus_credits_per_hour = surplus_credits_per_hour.max(surplus);
                }
            }
        }

        let zones = zones
            .iter()
            .map(|zone| zone.zone.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        match NonZeroUsize::new(pools.len()) {
            None => Err(CatalogError::NoPools {
                region: self.region.clone(),
                generated: self.generated.clone(),
                zones,
            }),
            Some(count) if count.get() > MAX_LAUNCH_POOLS => Err(CatalogError::TooManyPools {
                pools: count.get(),
                types,
                zones,
            }),
            Some(_) => Ok(Expansion {
                pools,
                surplus_credits_per_hour,
            }),
        }
    }
}

impl CatalogType {
    fn offered_in(&self, region: &str, zone: &AvailabilityZone) -> bool {
        zone.as_str()
            .strip_prefix(region)
            .is_some_and(|suffix| self.zones.iter().any(|offered| offered == suffix))
    }
}

// T2, T3, T4g, T8i and the like: a `t` then a generation digit, which leaves out Trainium (trn)
fn is_t_family(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next() == Some('t') && chars.next().is_some_and(|c| c.is_ascii_digit())
}

fn parse_line(line: &str) -> Result<CatalogType, &'static str> {
    let fields: Vec<&str> = line.split('\t').collect();
    let [
        name,
        architecture,
        vcpus,
        memory_mib,
        storage,
        network,
        flags,
        zones,
    ] = fields[..]
    else {
        return Err("a line has 8 tab-separated fields");
    };
    let flags: Vec<&str> = flags.split(',').collect();
    let storage = match storage.split_once(':') {
        None if storage == "none" => Storage::None,
        Some(("ssd", total_gb)) => Storage::Ssd {
            total_gb: total_gb.parse().map_err(|_| "bad storage size")?,
        },
        Some((_, total_gb)) => {
            total_gb.parse::<u32>().map_err(|_| "bad storage size")?;
            Storage::Other
        }
        None => return Err("storage is `none` or `<disks>:<GB>`"),
    };

    // a T row without the flag would match as fixed and bill credits no class price counts
    let burstable = match (flags.contains(&"burstable"), is_t_family(name)) {
        (true, true) => Burstable::of_family(name),
        (false, false) => Burstable::Fixed,
        _ => return Err("T types, and only T types, are flagged burstable"),
    };

    Ok(CatalogType {
        name: InstanceType::parse(name).map_err(|_| "bad instance type")?,
        architecture: Architecture::from_ec2(architecture).ok_or("bad architecture")?,
        vcpus: vcpus.parse().map_err(|_| "bad vCPU count")?,
        memory_mib: memory_mib.parse().map_err(|_| "bad memory")?,
        storage,
        network_milli_gbps: milli(network).ok_or("bad network bandwidth")?,
        burstable,
        bare_metal: flags.contains(&"metal"),
        accelerator: flags.contains(&"accelerator"),
        zones: zones.split(',').map(str::to_owned).collect(),
    })
}

// a decimal such as `12.5` or `0.512` in thousandths
fn milli(value: &str) -> Option<u64> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let fraction: u64 = format!("{fraction:0<3}").parse().ok()?;

    whole
        .parse::<u64>()
        .ok()?
        .checked_mul(1_000)?
        .checked_add(fraction)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use cloudlease_provider::aws::{
        AmiId, Architecture, AvailabilityZone, AwsRegion, LaunchImage, SubnetId,
    };

    use super::{
        Catalog, CatalogError, LocalStorage, Range, Requirements, RequirementsParts, TypePattern,
    };
    use crate::money::MicroUsd;
    use crate::provider::AwsZone;

    const FIXTURE: &str = "\
# EC2 instance types in us-east-1: current generation, sold as Spot, x86_64 or arm64
# from DescribeInstanceTypes and DescribeInstanceTypeOfferings on 2026-12-01; regenerate with
c6id.24xlarge\tx86_64\t96\t196608\tssd:5700\t37.5\t-\ta,b,d,f
c7gd.16xlarge\tarm64\t64\t131072\tssd:3800\t30.0\t-\ta,b,c,d,f
c8a.24xlarge\tx86_64\t96\t196608\tnone\t37.5\t-\ta,b,c,d,f
d3en.12xlarge\tx86_64\t48\t196608\thdd:335520\t75\t-\ta,b,c,d
i7ie.6xlarge\tx86_64\t24\t196608\tssd:15000\t25.0\t-\ta,b,c,d,f
i4i.metal\tx86_64\t128\t1048576\tssd:30000\t75\tmetal\ta,b,c,d,f
p5.4xlarge\tx86_64\t16\t262144\tssd:3800\t100.0\taccelerator\ta,b,c,d,e,f
t2.2xlarge\tx86_64\t8\t32768\tnone\t1.0\tburstable\ta,b,c,d,e,f
t3.2xlarge\tx86_64\t8\t32768\tnone\t0.512\tburstable\ta,b,c,d,f
t3.medium\tx86_64\t2\t4096\tnone\t0.256\tburstable\ta,b,c,d,f
t3.xlarge\tx86_64\t4\t16384\tnone\t0.512\tburstable\tc
t4g.xlarge\tarm64\t4\t16384\tnone\t0.512\tburstable\tb,f
z1d.12xlarge\tx86_64\t48\t393216\tssd:1800\t25.0\t-\ta,b,c
";

    fn catalog() -> Catalog {
        Catalog::parse("us-east-1", FIXTURE).unwrap()
    }

    fn zones() -> Vec<AwsZone> {
        ["us-east-1f", "us-east-1b", "us-east-1d"]
            .iter()
            .enumerate()
            .map(|(index, zone)| AwsZone {
                zone: AvailabilityZone::parse(*zone).unwrap(),
                subnet_id: SubnetId::parse(format!("subnet-0000000{index}")).unwrap(),
            })
            .collect()
    }

    fn images() -> Vec<LaunchImage> {
        [
            (Architecture::X86_64, "ami-01234567"),
            (Architecture::Arm64, "ami-89abcdef"),
        ]
        .into_iter()
        .map(|(architecture, id)| LaunchImage {
            architecture,
            image_id: AmiId::parse(id).unwrap(),
            root_device_name: "/dev/sda1".to_owned(),
        })
        .collect()
    }

    // any architecture, 1 vCPU and up, any storage
    fn parts() -> RequirementsParts {
        RequirementsParts {
            architectures: vec![Architecture::X86_64, Architecture::Arm64],
            vcpus: Range::new(1, None).unwrap(),
            memory_gib: Range::new(0, None).unwrap(),
            local_storage: LocalStorage::Any,
            min_network_gbps: None,
            burstable: false,
            bare_metal: false,
            accelerators: false,
            excluded: Vec::new(),
        }
    }

    fn pools(parts: RequirementsParts) -> Result<Vec<String>, CatalogError> {
        let requirements = Requirements::new(parts).unwrap();
        Ok(catalog()
            .pools(&requirements, &zones(), &images())?
            .pools
            .iter()
            .map(|pool| {
                format!(
                    "{}@{}@{}",
                    pool.instance_type.as_str(),
                    pool.availability_zone.as_str(),
                    pool.image.image_id.as_str()
                )
            })
            .collect())
    }

    #[test]
    fn requirements_expand_to_every_offered_pool_smallest_type_first() {
        // the 2026-12-01 benchmark's need: at least 250 GB of local SSD and 25 Gbps
        let nvme = pools(RequirementsParts {
            local_storage: LocalStorage::Required {
                min_total_gb: NonZeroU32::new(250).unwrap(),
            },
            min_network_gbps: NonZeroU32::new(25),
            ..parts()
        })
        .unwrap();

        // burstable, metal, accelerator and HDD types never match; zones keep the launch's
        // order, and a zone that does not offer a type gets no pool
        assert_eq!(
            nvme,
            [
                "i7ie.6xlarge@us-east-1f@ami-01234567",
                "i7ie.6xlarge@us-east-1b@ami-01234567",
                "i7ie.6xlarge@us-east-1d@ami-01234567",
                "z1d.12xlarge@us-east-1b@ami-01234567",
                "c7gd.16xlarge@us-east-1f@ami-89abcdef",
                "c7gd.16xlarge@us-east-1b@ami-89abcdef",
                "c7gd.16xlarge@us-east-1d@ami-89abcdef",
                "c6id.24xlarge@us-east-1f@ami-01234567",
                "c6id.24xlarge@us-east-1b@ami-01234567",
                "c6id.24xlarge@us-east-1d@ami-01234567",
            ]
        );
    }

    #[test]
    fn each_requirement_narrows_the_pools() {
        let types = |parts: RequirementsParts| {
            let mut names: Vec<String> = pools(parts)
                .unwrap()
                .iter()
                .map(|pool| pool.split('@').next().unwrap().to_owned())
                .collect();
            names.dedup();
            names
        };

        assert_eq!(
            types(RequirementsParts {
                local_storage: LocalStorage::Excluded,
                ..parts()
            }),
            ["c8a.24xlarge"]
        );
        assert_eq!(
            types(RequirementsParts {
                architectures: vec![Architecture::Arm64],
                ..parts()
            }),
            ["c7gd.16xlarge"]
        );
        assert_eq!(
            types(RequirementsParts {
                vcpus: Range::new(64, Some(96)).unwrap(),
                memory_gib: Range::new(192, None).unwrap(),
                ..parts()
            }),
            ["c6id.24xlarge", "c8a.24xlarge"]
        );
        assert_eq!(
            types(RequirementsParts {
                min_network_gbps: NonZeroU32::new(25),
                excluded: vec![TypePattern::parse("c*").unwrap()],
                ..parts()
            }),
            ["i7ie.6xlarge", "z1d.12xlarge"]
        );
        assert_eq!(
            types(RequirementsParts {
                bare_metal: true,
                accelerators: true,
                vcpus: Range::new(16, Some(16)).unwrap(),
                ..parts()
            }),
            ["p5.4xlarge"]
        );
        assert_eq!(
            types(RequirementsParts {
                bare_metal: true,
                vcpus: Range::new(128, None).unwrap(),
                ..parts()
            }),
            ["i4i.metal"]
        );
        // burstable types match only when allowed, and only a family with a known surplus
        // credit rate: t3.2xlarge but never t2.2xlarge
        let eight_vcpus = |burstable: bool| RequirementsParts {
            vcpus: Range::new(8, Some(8)).unwrap(),
            burstable,
            ..parts()
        };
        assert_eq!(types(eight_vcpus(true)), ["t3.2xlarge"]);
        assert!(matches!(
            pools(eight_vcpus(false)),
            Err(CatalogError::NoPools { .. })
        ));
        // and the expansion counts its 8 vCPUs at $0.05 of surplus credits each
        let expansion = |burstable: bool| {
            let requirements = Requirements::new(RequirementsParts {
                vcpus: Range::new(8, Some(96)).unwrap(),
                ..eight_vcpus(burstable)
            })
            .unwrap();
            catalog()
                .pools(&requirements, &zones(), &images())
                .unwrap()
                .surplus_credits_per_hour
        };
        assert_eq!(expansion(true), MicroUsd::new(400_000));
        assert_eq!(expansion(false), MicroUsd::ZERO);

        // the allowance is the dearest type with a pool: t4g.xlarge's 4 vCPUs at $0.04, not
        // t3.xlarge's at $0.05, which no launch zone offers
        let small = Requirements::new(RequirementsParts {
            vcpus: Range::new(1, Some(4)).unwrap(),
            burstable: true,
            ..parts()
        })
        .unwrap();
        let small = catalog().pools(&small, &zones(), &images()).unwrap();
        let pools: Vec<String> = small
            .pools
            .iter()
            .map(|pool| {
                format!(
                    "{}@{}",
                    pool.instance_type.as_str(),
                    pool.availability_zone.as_str()
                )
            })
            .collect();
        assert_eq!(
            pools,
            [
                "t3.medium@us-east-1f",
                "t3.medium@us-east-1b",
                "t3.medium@us-east-1d",
                "t4g.xlarge@us-east-1f",
                "t4g.xlarge@us-east-1b",
            ]
        );
        assert_eq!(small.surplus_credits_per_hour, MicroUsd::new(160_000));
    }

    #[test]
    fn requirements_that_meet_nothing_or_lack_an_image_are_refused() {
        let error = pools(RequirementsParts {
            min_network_gbps: NonZeroU32::new(30),
            excluded: vec![TypePattern::parse("c*").unwrap()],
            ..parts()
        })
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "no current-generation Spot type in the us-east-1 catalog of 2026-12-01 meets \
             these requirements in us-east-1f, us-east-1b, us-east-1d"
        );

        let requirements = Requirements::new(parts()).unwrap();
        let x86_only = &images()[..1];
        assert_eq!(
            catalog().pools(&requirements, &zones(), x86_only),
            Err(CatalogError::NoImage(Architecture::Arm64))
        );
        assert!(
            Requirements::new(RequirementsParts {
                architectures: Vec::new(),
                ..parts()
            })
            .is_err()
        );
        assert!(Range::new(8, Some(4)).is_err());
    }

    #[test]
    fn patterns_match_like_ec2_wildcards() {
        let matches =
            |pattern: &str, name: &str| TypePattern::parse(pattern).unwrap().matches(name);

        assert!(matches("c5*", "c5d.4xlarge"));
        assert!(matches("*.metal*", "c7i.metal-48xl"));
        assert!(matches("i4i.*", "i4i.metal"));
        assert!(matches("*", "m7a.large"));
        assert!(!matches("c5*", "c6id.4xlarge"));
        assert!(!matches("*.metal*", "c7i.48xlarge"));
        assert!(!matches("m7a.large", "m7a.xlarge"));
        for invalid in ["", "C5*", "c5 *", "c5?", &"c".repeat(31)] {
            assert!(TypePattern::parse(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn the_committed_catalogs_parse() {
        let us_east_1 = Catalog::for_region(&AwsRegion::parse("us-east-1").unwrap()).unwrap();
        assert!(us_east_1.types.len() > 500, "{}", us_east_1.types.len());
        assert!(
            us_east_1
                .types
                .iter()
                .any(|offered| offered.name.as_str() == "i7ie.6xlarge")
        );
        assert!(matches!(
            Catalog::for_region(&AwsRegion::parse("eu-west-1").unwrap()),
            Err(CatalogError::NoCatalog(_))
        ));
        assert!(
            Catalog::parse("us-east-1", "# from x on 2026-12-01\nc7a.large\tx86_64\t2").is_err()
        );
        // a T row must carry the burstable flag, and only a T row may
        let row =
            |line: &str| Catalog::parse("us-east-1", &format!("# from x on 2026-12-01\n{line}"));
        assert!(row("t3.medium\tx86_64\t2\t4096\tnone\t0.256\tburstable\ta").is_ok());
        assert!(row("trn1.2xlarge\tx86_64\t8\t32768\tssd:474\t12.5\taccelerator\ta").is_ok());
        assert!(row("t3.medium\tx86_64\t2\t4096\tnone\t0.256\t-\ta").is_err());
        assert!(row("c7a.large\tx86_64\t2\t4096\tnone\t0.781\tburstable\ta").is_err());
    }
}
