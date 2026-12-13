//! Whole-machine CPU samples for a running Linux workload

use std::{
    fmt::Write as _,
    fs, io,
    num::{NonZeroU16, NonZeroU64, NonZeroU128, NonZeroUsize},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use cloudlease_machines::{
    boot::LEASE_FILE,
    cpu::{CpuCheck, CpuReading, CpuWindow},
    ids::MachineId,
};
use reqwest::{blocking::Client, header::CONTENT_TYPE, redirect::Policy};
use serde::{Deserialize, Serialize, Serializer};

use crate::{
    CliError,
    config::{Endpoint, Token, ensure_owner_only_file},
    report::{Report, write_report},
};

fn unavailable(reason: impl std::fmt::Display) -> CliError {
    CliError::Unavailable {
        message: format!("cannot measure CPU use from /proc/stat: {reason}"),
    }
}

#[derive(Clone, Copy)]
struct Snapshot {
    logical_cpus: NonZeroUsize,
    ticks: [u64; 8],
    memory: Option<Memory>,
}

impl Snapshot {
    fn read() -> Result<Self, CliError> {
        let stat = fs::read_to_string("/proc/stat").map_err(unavailable)?;
        let memory = fs::read_to_string("/proc/meminfo").ok();
        Self::parse(&stat, memory.as_deref())
    }

    fn parse(stat: &str, memory: Option<&str>) -> Result<Self, CliError> {
        let mut lines = stat.lines();
        let mut aggregate = lines.next().unwrap_or_default().split_ascii_whitespace();
        if aggregate.next() != Some("cpu") {
            return Err(unavailable("missing aggregate CPU counters"));
        }
        // guest and guest_nice are already included in user and nice
        let mut ticks = [0; 8];
        for tick in &mut ticks {
            *tick = aggregate
                .next()
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| unavailable("missing or invalid CPU counter"))?;
        }
        let mut count = 0;
        for row in lines.map_while(|line| line.strip_prefix("cpu")) {
            row.split_ascii_whitespace()
                .next()
                .ok_or_else(|| unavailable("missing CPU number"))?
                .parse::<u32>()
                .map_err(|_| unavailable("invalid CPU number"))?;
            count += 1;
        }
        let logical_cpus = NonZeroUsize::new(count).ok_or_else(|| unavailable("no CPUs listed"))?;
        Ok(Self {
            logical_cpus,
            ticks,
            memory: memory.and_then(Memory::parse),
        })
    }

    fn since(&self, before: &Self) -> Result<Interval, CliError> {
        if self.logical_cpus != before.logical_cpus {
            return Err(unavailable("CPU count changed during the sample"));
        }
        let [
            Some(user),
            Some(nice),
            Some(system),
            idle,
            iowait,
            Some(irq),
            Some(softirq),
            Some(steal),
        ] = std::array::from_fn(|index| {
            self.ticks[index]
                .checked_sub(before.ticks[index])
                .map(u128::from)
        })
        else {
            return Err(unavailable("CPU counter decreased"));
        };
        let busy = user + nice + system + irq + softirq;
        // the kernel can move ticks between idle and iowait, so take their combined
        // delta and withhold the wait percentage if either counter went backwards
        let inactive =
            |snapshot: &Self| u128::from(snapshot.ticks[3]) + u128::from(snapshot.ticks[4]);
        let idle_and_wait = inactive(self)
            .checked_sub(inactive(before))
            .ok_or_else(|| unavailable("combined idle and I/O wait time decreased"))?;
        let total = NonZeroU128::new(busy + idle_and_wait + steal)
            .ok_or_else(|| unavailable("CPU counters did not advance"))?;
        Ok(Interval {
            busy,
            total,
            iowait: idle.and(iowait),
            steal,
        })
    }
}

#[derive(Clone, Copy, Serialize)]
struct Memory {
    total_kib: NonZeroU64,
    used_kib: u64,
}

impl Memory {
    fn parse(info: &str) -> Option<Self> {
        let kib = |key| {
            let mut fields = info
                .lines()
                .find_map(|line| line.strip_prefix(key))?
                .split_ascii_whitespace();
            let value = fields.next()?.parse::<u64>().ok()?;
            (fields.next()? == "kB").then_some(value)
        };
        let total_kib = NonZeroU64::new(kib("MemTotal:")?)?;
        let used_kib = total_kib.get().checked_sub(kib("MemAvailable:")?)?;
        Some(Self {
            total_kib,
            used_kib,
        })
    }

    fn peak(self, next: Self) -> Option<Self> {
        (self.total_kib == next.total_kib).then_some(Self {
            used_kib: self.used_kib.max(next.used_kib),
            ..self
        })
    }
}

struct Interval {
    busy: u128,
    total: NonZeroU128,
    iowait: Option<u128>,
    steal: u128,
}

impl Interval {
    fn extend(&mut self, next: Self) {
        self.total = self.total.saturating_add(next.total.get());
        self.busy += next.busy;
        self.steal += next.steal;
        self.iowait = self.iowait.zip(next.iowait).map(|(a, b)| a + b);
    }

    fn fraction(&self, ticks: u128) -> f64 {
        ticks as f64 / self.total.get() as f64
    }
}

#[derive(Serialize)]
#[serde(tag = "scope", rename = "linux_host")]
pub(crate) struct CpuReport {
    logical_cpus: NonZeroUsize,
    available_parallelism: Option<NonZeroUsize>,
    samples: NonZeroU16,
    elapsed_seconds: f64,
    average_busy_cpus: f64,
    p90_busy_cpus: f64,
    peak_busy_cpus: f64,
    busy_percent: f64,
    iowait_percent: Option<f64>,
    steal_percent: f64,
    peak_memory: Option<Memory>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SavePolicy {
    Automatic,
    Local,
    Required,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum History {
    Local,
    NoLease,
    Saved {
        lease_id: MachineId,
    },
    Unconfirmed {
        #[serde(serialize_with = "serialize_message")]
        message: CliError,
    },
}

fn serialize_message<S: Serializer>(error: &CliError, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(error)
}

#[derive(Serialize)]
struct CpuOutput<'a> {
    #[serde(flatten)]
    measurement: &'a CpuReport,
    history: History,
}

impl Report for CpuOutput<'_> {
    fn write_text(&self, out: &mut String) {
        self.measurement.write_text(out);
        match &self.history {
            History::Local => out.push_str("Local only (--no-save)\n"),
            History::NoLease => out.push_str("Local only (no Cloudlease lease file)\n"),
            History::Saved { lease_id } => {
                let _ = writeln!(out, "Saved for lease {lease_id}");
            }
            History::Unconfirmed { message } => {
                let _ = writeln!(out, "Save unconfirmed: {message}");
            }
        }
    }
}

impl CpuReport {
    pub(crate) fn publish(
        &self,
        policy: SavePolicy,
        stdout: &mut dyn io::Write,
        json: bool,
    ) -> Result<(), CliError> {
        self.publish_at(Path::new(LEASE_FILE), policy, stdout, json)
    }

    fn publish_at(
        &self,
        path: &Path,
        policy: SavePolicy,
        stdout: &mut dyn io::Write,
        json: bool,
    ) -> Result<(), CliError> {
        let history = self
            .save(path, policy)
            .unwrap_or_else(|message| History::Unconfirmed { message });
        let output = CpuOutput {
            measurement: self,
            history,
        };
        write_report(stdout, json, &output, &[])
            .map_err(|error| CliError::internal(format!("cannot write CPU report: {error}")))?;
        if policy == SavePolicy::Required
            && let History::Unconfirmed { message } = output.history
        {
            return Err(message);
        }
        Ok(())
    }

    fn save(&self, path: &Path, policy: SavePolicy) -> Result<History, CliError> {
        match policy {
            SavePolicy::Local => return Ok(History::Local),
            SavePolicy::Automatic if matches!(path.try_exists(), Ok(false)) => {
                return Ok(History::NoLease);
            }
            SavePolicy::Automatic | SavePolicy::Required => {}
        }
        let millicpus = |cpus: f64| (cpus * 1000.0).round() as u32;
        let window = CpuWindow::try_from(CpuReading {
            logical_cpus: NonZeroU16::try_from(self.logical_cpus)
                .map_err(|_| CliError::usage("too many CPUs for a saved check"))?,
            samples: self.samples,
            average_millicpus: millicpus(self.average_busy_cpus),
            p90_millicpus: millicpus(self.p90_busy_cpus),
            peak_millicpus: millicpus(self.peak_busy_cpus),
            peak_memory_mib: self
                .peak_memory
                .map(|memory| u32::try_from(memory.used_kib.div_ceil(1024)))
                .transpose()
                .map_err(|_| CliError::usage("memory use exceeds the reporting range"))?,
        })
        .map_err(CliError::internal)?;
        let receipt = save_window(path, window)?;
        Ok(History::Saved {
            lease_id: receipt.lease_id,
        })
    }
}

fn save_window(path: &Path, window: CpuWindow) -> Result<CpuCheck, CliError> {
    #[derive(Deserialize)]
    struct LeaseFile {
        lease_id: MachineId,
        api_base: String,
        token: String,
    }

    ensure_owner_only_file(path, "lease").map_err(CliError::usage)?;
    let bytes = fs::read(path)
        .map_err(|error| CliError::usage(format!("cannot read lease file: {error}")))?;
    let lease: LeaseFile = serde_json::from_slice(&bytes)
        .map_err(|_| CliError::usage("invalid Cloudlease lease file"))?;
    let token = Token::parse(&lease.token).ok_or_else(|| CliError::usage("invalid lease token"))?;
    let url = Endpoint::parse(&lease.api_base)
        .and_then(|base| base.join(&format!("/v1/leases/{}/cpu", lease.lease_id)))
        .map_err(CliError::usage)?;
    let client = Client::builder()
        .timeout(Duration::from_secs(8))
        .redirect(Policy::none())
        .build()
        .map_err(|_| CliError::internal("cannot create CPU report client"))?;
    let response = client
        .post(url)
        .bearer_auth(token.expose())
        .header(CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&window).map_err(|error| CliError::internal(error.to_string()))?)
        .send()
        .map_err(|_| CliError::Unavailable {
            message: "could not confirm CPU check upload".into(),
        })?;
    match response.status().as_u16() {
        201 => {
            let receipt: CpuCheck = serde_json::from_reader(response)
                .map_err(|_| CliError::internal("invalid CPU check receipt"))?;
            if receipt.lease_id != lease.lease_id || receipt.window != window {
                return Err(CliError::internal(
                    "CPU check receipt does not match the submitted window",
                ));
            }
            Ok(receipt)
        }
        401 | 403 => Err(CliError::Authentication {
            message: "CPU check needs this machine's lease".into(),
        }),
        410 => Err(CliError::Conflict {
            message: "cannot save a CPU check after the lease ends".into(),
        }),
        status => Err(CliError::Unavailable {
            message: format!("CPU check upload returned HTTP {status}"),
        }),
    }
}

impl Report for CpuReport {
    fn write_text(&self, out: &mut String) {
        let _ = writeln!(
            out,
            "Linux host, {} logical CPUs, {:.1}s elapsed",
            self.logical_cpus, self.elapsed_seconds
        );
        if let Some(available) = self.available_parallelism
            && available != self.logical_cpus
        {
            let _ = writeln!(out, "Estimated CPUs available to this process: {available}");
        }
        let _ = writeln!(
            out,
            "Busy CPUs: {:.1} average ({:.1}%), {:.1} p90, {:.1} peak",
            self.average_busy_cpus, self.busy_percent, self.p90_busy_cpus, self.peak_busy_cpus
        );
        if let Some(memory) = self.peak_memory {
            const KIB_PER_GIB: f64 = 1024.0 * 1024.0;
            let _ = writeln!(
                out,
                "Peak host RAM: {:.1} / {:.1} GiB",
                memory.used_kib as f64 / KIB_PER_GIB,
                memory.total_kib.get() as f64 / KIB_PER_GIB
            );
        } else {
            out.push_str("Peak host RAM unavailable\n");
        }
        let wait = self
            .iowait_percent
            .map_or_else(|| "unavailable".to_owned(), |pct| format!("{pct:.1}%"));
        let _ = writeln!(out, "I/O wait: {wait}   Steal: {:.1}%", self.steal_percent);
    }
}

pub(crate) fn measure(seconds: NonZeroU16) -> Result<CpuReport, CliError> {
    if !cfg!(target_os = "linux") {
        return Err(unavailable(
            "run this command on the Linux machine doing the work",
        ));
    }
    sample(seconds, Snapshot::read, || {
        thread::sleep(Duration::from_secs(1))
    })
}

fn sample(
    seconds: NonZeroU16,
    mut read: impl FnMut() -> Result<Snapshot, CliError>,
    mut wait: impl FnMut(),
) -> Result<CpuReport, CliError> {
    let first = read()?;
    let start = Instant::now();
    let mut previous = first;
    let mut peak_memory = first.memory;
    let count = usize::from(seconds.get());
    let mut fractions = Vec::with_capacity(count);
    let mut next_interval = || -> Result<Interval, CliError> {
        wait();
        let next = read()?;
        let interval = next.since(&previous)?;
        fractions.push(interval.fraction(interval.busy));
        // a missing memory reading invalidates the peak for the entire window
        peak_memory = peak_memory.and_then(|peak| peak.peak(next.memory?));
        previous = next;
        Ok(interval)
    };
    // weight unequal intervals by their CPU time
    let mut window = next_interval()?;
    for _ in 1..count {
        window.extend(next_interval()?);
    }
    let elapsed_seconds = start.elapsed().as_secs_f64();
    fractions.sort_unstable_by(f64::total_cmp);
    let cpus = first.logical_cpus.get() as f64;
    let busy = window.fraction(window.busy);
    Ok(CpuReport {
        logical_cpus: first.logical_cpus,
        peak_memory,
        available_parallelism: thread::available_parallelism().ok(),
        samples: seconds,
        elapsed_seconds,
        average_busy_cpus: cpus * busy,
        p90_busy_cpus: cpus * fractions[(count * 9).div_ceil(10) - 1],
        peak_busy_cpus: cpus * fractions[count - 1],
        busy_percent: 100.0 * busy,
        iowait_percent: window.iowait.map(|ticks| 100.0 * window.fraction(ticks)),
        steal_percent: 100.0 * window.fraction(window.steal),
    })
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead as _, BufReader, Read as _, Write as _},
        net::TcpListener,
        thread,
    };

    use serde_json::{Value, json};
    use tempfile::NamedTempFile;

    use super::{CliError, CpuReport, Report, SavePolicy, Snapshot, sample};

    #[test]
    fn automatic_save_requires_a_receipt_for_the_same_lease_and_window() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut file = NamedTempFile::new().unwrap();
        let id = "run_0123456789abcdef01234567-1";
        let token = "cll_0123456789abcdef0123456789abcdef";
        let lease = json!({"api_base":format!("http://{}", listener.local_addr().unwrap()),
            "lease_id":id, "token":token});
        write!(file, "{lease}").unwrap();
        let report = measure_fixture(&["0 0 0 0 0 0 0 0", "100 0 0 100 0 0 0 0"]).unwrap();
        let window = json!({
            "logical_cpus": 2, "samples": 1, "average_millicpus": 1000,
            "p90_millicpus": 1000, "peak_millicpus": 1000, "peak_memory_mib": null
        });
        let server = thread::spawn(move || {
            for receipt_id in [
                Some(id),
                Some(id),
                Some("run_0123456789abcdef01234567-2"),
                None,
            ] {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let headers = reader
                    .by_ref()
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|line| !line.is_empty())
                    .collect::<Vec<_>>();
                assert_eq!(headers[0], format!("POST /v1/leases/{id}/cpu HTTP/1.1"));
                assert!(headers.iter().any(|line| {
                    line.eq_ignore_ascii_case(&format!("authorization: Bearer {token}"))
                }));
                let mut body = vec![0; serde_json::to_vec(&window).unwrap().len()];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap(),
                    json!(window)
                );
                let Some(receipt_id) = receipt_id else {
                    // simulate a lost reply after receiving the entire measurement
                    continue;
                };
                let receipt = json!({"lease_id":receipt_id, "window":window, "recorded_at":"2026-12-01T00:00:00Z"}).to_string();
                write!(reader.into_inner(), "HTTP/1.1 201 Created\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{receipt}", receipt.len()).unwrap();
            }
        });
        let publish = |policy| {
            let mut out = Vec::new();
            report
                .publish_at(file.path(), policy, &mut out, true)
                .unwrap();
            let output: Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(output["average_busy_cpus"], 1.0);
            assert!(!output.to_string().contains(token));
            output["history"].clone()
        };
        assert_eq!(publish(SavePolicy::Local), json!({"status":"local"}));
        for policy in [SavePolicy::Automatic, SavePolicy::Required] {
            assert_eq!(publish(policy), json!({"status":"saved","lease_id":id}));
        }
        assert_eq!(publish(SavePolicy::Automatic)["status"], "unconfirmed");
        let mut text = Vec::new();
        assert!(matches!(
            report.publish_at(file.path(), SavePolicy::Required, &mut text, false),
            Err(CliError::Unavailable { .. })
        ));
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("Busy CPUs: 1.0 average"));
        assert!(text.contains("Save unconfirmed:"));
        assert!(!text.contains(token));
        server.join().unwrap();
    }

    #[test]
    fn missing_or_invalid_lease_keeps_the_measurement_and_only_required_save_fails() {
        let report = measure_fixture(&["0 0 0 0 0 0 0 0", "100 0 0 100 0 0 0 0"]).unwrap();
        let file = NamedTempFile::new().unwrap();
        let missing = file.path().join("missing");
        let absent = file.path().with_extension("missing");
        for (path, status) in [
            (absent.as_path(), "no_lease"),
            (file.path(), "unconfirmed"),
            (missing.as_path(), "unconfirmed"),
        ] {
            for policy in [SavePolicy::Automatic, SavePolicy::Required] {
                let mut out = Vec::new();
                let result = report.publish_at(path, policy, &mut out, true);
                let output: Value = serde_json::from_slice(&out).unwrap();
                assert_eq!(output["peak_busy_cpus"], 1.0);
                if policy == SavePolicy::Required {
                    assert!(matches!(result, Err(CliError::Usage { .. })));
                    assert_eq!(output["history"]["status"], "unconfirmed");
                } else {
                    result.unwrap();
                    assert_eq!(output["history"]["status"], status);
                }
            }
        }
    }

    fn measure_fixture(rows: &[&str]) -> Result<CpuReport, CliError> {
        let mut stats = rows
            .iter()
            .map(|row| Snapshot::parse(&format!("cpu  {row}\ncpu0 0\ncpu2 0\nintr 3\n"), None));
        sample(
            (rows.len() as u16 - 1).try_into().unwrap(),
            || stats.next().unwrap(),
            || {},
        )
    }

    #[test]
    fn same_average_distinguishes_a_burst_from_steady_work() {
        let start = "100 0 0 0 0 0 0 0";
        let end = "300 0 0 200 0 0 0 0";
        let burst = measure_fixture(&[start, "300 0 0 0 0 0 0 0", end]).unwrap();
        let steady = measure_fixture(&[start, "200 0 0 100 0 0 0 0", end]).unwrap();
        assert_eq!(burst.average_busy_cpus, 1.0);
        assert_eq!(steady.average_busy_cpus, 1.0);
        assert_eq!(burst.peak_busy_cpus, 2.0);
        assert_eq!(steady.peak_busy_cpus, 1.0);
        let mut text = String::new();
        burst.write_text(&mut text);
        assert!(text.contains("1.0 average (50.0%), 2.0 p90, 2.0 peak"));
    }

    #[test]
    fn a_single_burst_sets_the_peak_but_not_the_ninetieth_percentile() {
        let mut step = 0;
        let report = sample(
            10.try_into().unwrap(),
            || {
                let idle = step.min(9) * 100;
                let user = step * 100 - idle;
                let available = if step == 3 { 100 } else { 700 };
                step += 1;
                Snapshot::parse(
                    &format!("cpu {user} 0 0 {idle} 0 0 0 0\ncpu0 1"),
                    Some(&format!("MemTotal: 1024 kB\nMemAvailable: {available} kB")),
                )
            },
            || {},
        )
        .unwrap();
        assert_eq!(report.average_busy_cpus, 0.1);
        assert_eq!(report.p90_busy_cpus, 0.0);
        assert_eq!(report.peak_busy_cpus, 1.0);
        assert_eq!(report.peak_memory.unwrap().used_kib, 924);
    }

    #[test]
    fn missing_memory_invalidates_only_the_memory_peak() {
        let mut readings = [
            "MemTotal: 1024 kB\nMemAvailable: 700 kB",
            "MemTotal: 1024 kB\nMemAvailable: 1100 kB",
            "MemTotal: 1024 kB\nMemAvailable: 100 kB",
        ]
        .into_iter()
        .enumerate();
        let report = sample(
            2.try_into().unwrap(),
            || {
                let (tick, memory) = readings.next().unwrap();
                Snapshot::parse(&format!("cpu {tick} 0 0 0 0 0 0 0\ncpu0 1"), Some(memory))
            },
            || {},
        )
        .unwrap();
        assert!(report.peak_memory.is_none());
        assert_eq!(report.average_busy_cpus, 1.0);
    }

    #[test]
    fn counts_guest_time_once_and_weights_intervals_by_ticks() {
        let report = measure_fixture(&[
            "0 0 0 0 0 0 0 0 0 0",
            "40 20 20 0 0 10 10 0 30 10",
            "40 20 20 180 80 10 10 40 30 10",
        ])
        .unwrap();
        assert_eq!(report.busy_percent, 25.0);
        assert_eq!(report.iowait_percent, Some(20.0));
        assert_eq!(report.steal_percent, 10.0);
        assert_eq!(report.average_busy_cpus, 0.5);
    }

    #[test]
    fn reclassifying_idle_and_wait_time_keeps_the_cpu_denominator() {
        for middle in ["200 0 0 250 50 0 0 0", "200 0 0 50 250 0 0 0"] {
            let report =
                measure_fixture(&["100 0 0 100 100 0 0 0", middle, "300 0 0 300 100 0 0 0"])
                    .unwrap();
            assert_eq!(report.average_busy_cpus, 1.0);
            assert_eq!(report.peak_busy_cpus, 1.0);
            assert!(serde_json::to_value(&report).unwrap()["iowait_percent"].is_null());
        }
    }

    #[test]
    fn invalid_intervals_cannot_produce_a_partial_report() {
        let first = "0 0 0 0 0 0 0 0";
        let second = "50 0 0 150 0 0 0 0";
        for last in [
            second,
            "49 0 0 300 0 0 0 0",
            "50 0 0 350",
            "x 0 0 350 0 0 0 0",
        ] {
            assert!(
                matches!(
                    measure_fixture(&[first, second, last]),
                    Err(CliError::Unavailable { .. })
                ),
                "{last}"
            );
        }
        let one = Snapshot::parse("cpu 1 2 3 4 5 6 7 8\ncpu0 1", None).unwrap();
        let two = Snapshot::parse("cpu 2 3 4 5 6 7 8 9\ncpu0 1\ncpu1 1", None).unwrap();
        assert!(matches!(two.since(&one), Err(CliError::Unavailable { .. })));
    }
}
