//! Opt-in host measurements kept with a run, independent of lease renewals

use std::num::NonZeroU16;

use serde::{Deserialize, Serialize};

use crate::{ids::MachineId, time::Timestamp};

/// Numeric fields submitted by a machine for one sampling window
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CpuReading {
    /// Online logical CPUs on the host
    pub logical_cpus: NonZeroU16,
    /// Number of one-second intervals
    pub samples: NonZeroU16,
    /// Mean busy CPUs in thousandths of a CPU
    pub average_millicpus: u32,
    /// Ninetieth percentile of busy CPUs in thousandths of a CPU
    pub p90_millicpus: u32,
    /// Maximum busy CPUs in thousandths of a CPU
    pub peak_millicpus: u32,
    /// Highest sampled host RAM use, absent when unavailable
    pub peak_memory_mib: Option<u32>,
}

/// A complete window with CPU counts within the reported host capacity
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "CpuReading")]
pub struct CpuWindow(CpuReading);

impl TryFrom<CpuReading> for CpuWindow {
    type Error = &'static str;

    fn try_from(reading: CpuReading) -> Result<Self, Self::Error> {
        if reading.peak_millicpus > u32::from(reading.logical_cpus.get()) * 1000
            || reading.average_millicpus > reading.peak_millicpus
            || reading.p90_millicpus > reading.peak_millicpus
        {
            return Err("CPU counts exceed the reported peak or capacity");
        }
        // nearest rank selects the largest sample until the tenth interval
        if (reading.samples.get() < 10 && reading.p90_millicpus != reading.peak_millicpus)
            || (reading.samples.get() == 1 && reading.average_millicpus != reading.peak_millicpus)
        {
            return Err("CPU counts do not match the sample count");
        }
        Ok(Self(reading))
    }
}

impl CpuWindow {
    /// Returns the measurements for display
    #[must_use]
    pub const fn reading(self) -> CpuReading {
        self.0
    }
}

/// A machine's window with the lease and receipt time assigned by the run object
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CpuCheck {
    /// The lease that reported the measurement
    pub lease_id: MachineId,
    /// When the run object accepted it
    pub recorded_at: Timestamp,
    /// Host measurements reported by the lease
    pub window: CpuWindow,
}

/// Recent checks across all machines in a run, newest first
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct CpuHistory(Vec<CpuCheck>);

impl CpuHistory {
    /// Returns the saved checks, newest first
    #[must_use]
    pub fn checks(&self) -> &[CpuCheck] {
        &self.0
    }

    /// Reports whether the run has no saved checks
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn record(&mut self, check: CpuCheck) {
        // bound both the SQLite record and the size of each run in a listing
        self.0.insert(0, check);
        self.0.truncate(200);
    }
}
