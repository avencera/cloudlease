//! Conservative trial sizes from complete per-lease windows

use std::fmt::Write as _;

use cloudlease_machines::{
    ids::ClassName,
    inspect::{AwsSpecs, ClassSpecs, ClassesReport},
    money::MicroUsd,
    provider::ProviderName,
};
use serde::Serialize;

use super::{Lease, cpus, ram};

#[derive(Serialize)]
pub(super) struct Advice {
    windows: usize,
    samples: u64,
    logical_cpus: Option<u16>,
    max_average_millicpus: u32,
    max_p90_millicpus: u32,
    peak_millicpus: u32,
    peak_memory_mib: Option<u32>,
    #[serde(flatten)]
    decision: Decision,
}

#[derive(Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Decision {
    CollectMore {
        reason: &'static str,
    },
    Retain {
        reason: &'static str,
    },
    TrySmaller {
        candidate_cpus: u32,
        minimum_ram_mib: u64,
        margin_percent: u8,
        candidate_class: Option<ClassName>,
        reason: &'static str,
    },
}

impl Advice {
    pub(super) fn new(
        lease: &Lease,
        complete: bool,
        truncated: bool,
        catalog: Option<&ClassesReport>,
    ) -> Self {
        let mut readings = lease.checks.iter().map(|check| check.window.reading());
        let first = readings
            .next()
            .expect("each group starts with a saved check");
        let mut logical_cpus = Some(first.logical_cpus.get());
        let mut peak_memory_mib = first.peak_memory_mib;
        let mut peak_millicpus = first.peak_millicpus;
        let mut max_average_millicpus = first.average_millicpus;
        let mut max_p90_millicpus = first.p90_millicpus;
        let mut samples = u64::from(first.samples.get());
        for r in readings {
            logical_cpus = logical_cpus.filter(|&count| count == r.logical_cpus.get());
            peak_memory_mib = peak_memory_mib
                .zip(r.peak_memory_mib)
                .map(|(a, b)| a.max(b));
            peak_millicpus = peak_millicpus.max(r.peak_millicpus);
            max_average_millicpus = max_average_millicpus.max(r.average_millicpus);
            max_p90_millicpus = max_p90_millicpus.max(r.p90_millicpus);
            samples += u64::from(r.samples.get());
        }
        let decision = if !complete {
            Decision::collect("Incomplete run listing. Retry the report.")
        } else if truncated {
            Decision::collect("Run history reached 200 checks. Repeat on a new lease in a new run.")
        } else if let Some(capacity) = logical_cpus {
            decide(lease, capacity, peak_millicpus, peak_memory_mib, catalog)
        } else {
            Decision::collect("CPU capacity changed. Repeat on a stable host.")
        };
        Self {
            windows: lease.checks.len(),
            samples,
            logical_cpus,
            max_average_millicpus,
            max_p90_millicpus,
            peak_millicpus,
            peak_memory_mib,
            decision,
        }
    }

    pub(super) fn write_text(&self, out: &mut String) {
        let capacity = self
            .logical_cpus
            .map_or_else(|| "variable".into(), |n| n.to_string());
        let _ = writeln!(
            out,
            "  {} windows, {} samples, {capacity} CPUs | highest window avg {:.3}, highest p90 {:.3}, peak {:.3} busy CPUs | peak RAM {}",
            self.windows,
            self.samples,
            cpus(self.max_average_millicpus),
            cpus(self.max_p90_millicpus),
            cpus(self.peak_millicpus),
            ram(self.peak_memory_mib)
        );
        match &self.decision {
            Decision::CollectMore { reason } => {
                let _ = writeln!(out, "  Collect more data. {reason}");
            }
            Decision::Retain { reason } => {
                let _ = writeln!(out, "  Retain. {reason}");
            }
            Decision::TrySmaller {
                candidate_cpus,
                minimum_ram_mib,
                margin_percent,
                candidate_class,
                reason,
            } => {
                let class = candidate_class.as_ref().map_or_else(String::new, |name| {
                    format!(" Test class {}.", name.as_str())
                });
                let _ = writeln!(
                    out,
                    "  Try {candidate_cpus} CPUs and at least {minimum_ram_mib} MiB RAM ({margin_percent}% margin).{class} {reason}"
                );
            }
        }
    }
}

fn candidate(
    lease: &Lease,
    catalog: &ClassesReport,
    capacity: u16,
    cpus: u32,
    ram_mib: u64,
) -> Option<ClassName> {
    let current = catalog.classes.iter().find(|class| {
        class.name == lease.class
            && class.provider() == lease.provider
            && class.apps.contains(&lease.app)
    })?;
    let ClassSpecs::Aws(source) = &current.specs else {
        return None;
    };
    let capacity = u32::from(capacity);
    if source.vcpus.min() > capacity || source.vcpus.max().is_some_and(|max| max < capacity) {
        return None;
    }
    catalog
        .classes
        .iter()
        .filter(|class| {
            let ClassSpecs::Aws(target) = &class.specs else {
                return false;
            };
            !class.needs_raised_cap
                && class.apps.contains(&lease.app)
                && class.max_hours >= current.max_hours
                && class.price_per_hour_usd < current.price_per_hour_usd
                && target.vcpus.min() >= cpus
                && target.vcpus.max().is_some_and(|max| max < capacity)
                && u64::from(target.memory_gib.min()) * 1024 >= ram_mib
                && compatible(source, target)
        })
        .min_by_key(|class| class.price_per_hour_usd)
        .map(|class| class.name.clone())
}

fn compatible(source: &AwsSpecs, target: &AwsSpecs) -> bool {
    let (Some(current), Some(candidate)) = (
        source.root_volume_performance,
        target.root_volume_performance,
    ) else {
        return false;
    };
    let (Ok(old), Ok(new)) = (
        MicroUsd::parse_dollars(&source.spot_max_price_usd),
        MicroUsd::parse_dollars(&target.spot_max_price_usd),
    ) else {
        return false;
    };
    new <= old
        && source.region == target.region
        && target.pools > 0
        && !target.instance_types.is_empty()
        && !source.architectures.is_empty()
        && source.architectures == target.architectures
        && source.local_storage == target.local_storage
        && target.root_volume_gib >= source.root_volume_gib
        && candidate.iops() >= current.iops()
        && candidate.throughput_mibps() >= current.throughput_mibps()
        && target.min_network_gbps >= source.min_network_gbps
        && !source.allow_accelerators
        && !target.allow_accelerators
        && source.allow_burstable == target.allow_burstable
        && source.allow_bare_metal == target.allow_bare_metal
        && source
            .exclude_types
            .iter()
            .all(|pattern| target.exclude_types.contains(pattern))
}

impl Decision {
    fn collect(reason: &'static str) -> Self {
        Self::CollectMore { reason }
    }
}

fn decide(
    lease: &Lease,
    capacity: u16,
    peak: u32,
    memory: Option<u32>,
    catalog: Option<&ClassesReport>,
) -> Decision {
    let checks = &lease.checks;
    if checks.len() < 2 || checks.iter().any(|c| c.window.reading().samples.get() < 30) {
        return Decision::collect(
            "Save at least two checks of 30 seconds or more during busy phases. Exclude short checks with --since.",
        );
    }
    // receipts are newest first and give only an estimate of the sample interval
    if checks.windows(2).any(|pair| {
        let latest = &pair[0];
        latest
            .recorded_at
            .0
            .as_millis()
            .saturating_sub(pair[1].recorded_at.0.as_millis())
            < u64::from(latest.window.reading().samples.get()) * 1000
    }) {
        return Decision::collect("Checks may overlap. Repeat in separate busy phases.");
    }
    let Some(memory) = memory.filter(|&m| m > 0) else {
        return Decision::collect("Repeat with readable host RAM counters for every check.");
    };
    if checks
        .iter()
        .any(|c| c.window.reading().peak_millicpus == 0)
    {
        return Decision::collect("A check saw no busy CPU. Repeat during active work.");
    }
    let candidate_cpus = (peak * 5).div_ceil(4000);
    let minimum_ram_mib = (u64::from(memory) * 5).div_ceil(4);
    if candidate_cpus >= u32::from(capacity) {
        return Decision::Retain {
            reason: "Peak CPU plus 25% leaves no smaller whole CPU count. Keep capacity and verify RAM under load.",
        };
    }
    let candidate_class = catalog
        .and_then(|classes| candidate(lease, classes, capacity, candidate_cpus, minimum_ram_mib));
    let reason = match (&candidate_class, lease.provider, catalog) {
        (Some(_), _, _) => {
            "Peaks plus 25% fit a smaller AWS Spot class at a lower catalog rate. Benchmark the same job."
        }
        (None, ProviderName::Aws, None) => {
            "Peak CPU leaves room. Catalog unavailable. Verify class constraints before a trial."
        }
        _ => {
            "Peak CPU leaves room. No verified class fit. Check app, price, RAM, storage, network, architecture, accelerators and provisioning before a trial."
        }
    };
    Decision::TrySmaller {
        candidate_cpus,
        minimum_ram_mib,
        margin_percent: 25,
        candidate_class,
        reason,
    }
}
