//! Worker-side observability: GPU telemetry sampling and a bounded log tail
//!
//! The runtime spawns one [`spawn_observability`] task after registration. That
//! task samples `nvidia-smi` on a slow cadence, drains a bounded [`LogSink`] on a
//! faster cadence, and pushes both to the control plane through
//! [`WorkClient::publish_observation`]. It runs fully apart from the renew loop,
//! so a slow or failing observation never delays lease safety. Log content is
//! sanitized at the sink before it ever leaves the process.

use std::{
    collections::VecDeque,
    env,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use cloudlease_client::{WorkClient, WorkClientError, WorkEndpoint};
use cloudlease_queue::{
    MAX_LOG_CHUNKS_PER_PUSH, MAX_LOG_LINE_BYTES, MutationId, PublishWorkerObservationRequest,
    WorkErrorCode, WorkQueueId, WorkerId, WorkerLogChunk, WorkerLogStream, WorkerTelemetrySample,
};
use tokio::{process::Command, task::JoinHandle, time::MissedTickBehavior};

const LOG_BUFFER_CAPACITY: usize = 1_024;
const GPU_SAMPLE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PROVIDER_INSTANCE_ID_BYTES: usize = 64;
const MAX_GPU_NAME_BYTES: usize = 128;
const MIN_GPU_TEMPERATURE_CELSIUS: i16 = -50;
const MAX_GPU_TEMPERATURE_CELSIUS: i16 = 150;
const PROVIDER_INSTANCE_ID_ENV: &str = "CLOUDECK_PROVIDER_INSTANCE_ID";
const VAST_CONTAINER_LABEL_ENV: &str = "VAST_CONTAINERLABEL";

/// A cloneable bounded sink for sanitized worker log lines
///
/// Lines are sanitized and assigned a strictly increasing sequence at push time.
/// The sequence counter is seeded from the wall clock so a restarted worker never
/// reuses a sequence the control plane already stored. When the buffer is full the
/// oldest line is dropped and counted; the next drain reports the loss as one
/// `system` line.
#[derive(Clone)]
pub(crate) struct LogSink {
    inner: Arc<Mutex<LogSinkInner>>,
    next_sequence: Arc<AtomicU64>,
}

struct LogSinkInner {
    lines: VecDeque<WorkerLogChunk>,
    dropped: u64,
    idle: bool,
}

impl LogSink {
    /// Constructs an empty sink with a wall-clock-seeded sequence counter
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(LogSinkInner {
                lines: VecDeque::new(),
                dropped: 0,
                idle: false,
            })),
            next_sequence: Arc::new(AtomicU64::new(sequence_seed())),
        }
    }

    /// Records the start of each idle period once
    pub(crate) fn enter_idle(&self) {
        if !std::mem::replace(&mut self.lock().idle, true) {
            self.push(WorkerLogStream::System, "idle: no work available");
        }
    }

    /// Resumes telemetry when the next assignment arrives
    pub(crate) fn leave_idle(&self) {
        self.lock().idle = false;
    }

    /// Sanitizes and enqueues one text block, splitting it into single lines
    pub(crate) fn push(&self, stream: WorkerLogStream, text: &str) {
        let observed_at_unix_seconds = now_unix_seconds();
        let mut guard = self.lock();
        for raw in text.split('\n') {
            let sanitized = sanitize_line(raw);
            if sanitized.is_empty() {
                continue;
            }
            let sequence = self.next_sequence.fetch_add(1, Ordering::Relaxed);
            if guard.lines.len() >= LOG_BUFFER_CAPACITY {
                guard.lines.pop_front();
                guard.dropped = guard.dropped.saturating_add(1);
            }
            guard.lines.push_back(WorkerLogChunk {
                sequence,
                stream,
                observed_at_unix_seconds,
                text: sanitized,
            });
        }
    }

    /// Removes up to `max` oldest lines, prepending a drop notice when needed
    ///
    /// The returned lines are strictly increasing by sequence: buffered lines were
    /// numbered in push order, and a drop notice takes a fresh larger sequence and
    /// is appended last, so the batch never violates the push contract.
    pub(crate) fn drain(&self, max: usize) -> Vec<WorkerLogChunk> {
        let max = max.min(MAX_LOG_CHUNKS_PER_PUSH);
        if max == 0 {
            return Vec::new();
        }
        let mut guard = self.lock();
        let mut chunks = Vec::with_capacity(max);
        while chunks.len() < max {
            match guard.lines.pop_front() {
                Some(chunk) => chunks.push(chunk),
                None => break,
            }
        }
        if guard.dropped > 0 && chunks.len() < max {
            let dropped = std::mem::take(&mut guard.dropped);
            let sequence = self.next_sequence.fetch_add(1, Ordering::Relaxed);
            chunks.push(WorkerLogChunk {
                sequence,
                stream: WorkerLogStream::System,
                observed_at_unix_seconds: now_unix_seconds(),
                text: format!("dropped {dropped} log lines"),
            });
        }
        chunks
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LogSinkInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Cadence settings for the observability task
#[derive(Debug, Clone, Copy)]
pub(crate) struct ObservabilitySettings {
    pub telemetry_interval: Duration,
    pub log_flush_interval: Duration,
}

// the dashboard learns the provider instance id only from an accepted sample,
// even when a worker's first claim is empty
#[derive(Clone, Copy)]
enum TelemetryPublication {
    AwaitingFirstSample,
    Published,
}

impl TelemetryPublication {
    fn should_sample(self, sink: &LogSink) -> bool {
        matches!(self, Self::AwaitingFirstSample) || !sink.lock().idle
    }

    fn acknowledged(&mut self, sent_sample: bool) {
        if sent_sample {
            *self = Self::Published;
        }
    }
}

/// Aborts the observability task when the runtime drops it
pub(crate) struct ObservabilityGuard {
    handle: JoinHandle<()>,
}

impl Drop for ObservabilityGuard {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Spawns the background observability task and returns its abort-on-drop guard
pub(crate) fn spawn_observability(
    client: WorkClient,
    endpoint: WorkEndpoint,
    queue_id: WorkQueueId,
    worker_id: WorkerId,
    sink: LogSink,
    settings: ObservabilitySettings,
) -> ObservabilityGuard {
    let handle = tokio::spawn(observability_loop(
        client, endpoint, queue_id, worker_id, sink, settings,
    ));
    ObservabilityGuard { handle }
}

async fn observability_loop(
    client: WorkClient,
    endpoint: WorkEndpoint,
    queue_id: WorkQueueId,
    worker_id: WorkerId,
    sink: LogSink,
    settings: ObservabilitySettings,
) {
    let mut log_tick = tokio::time::interval(settings.log_flush_interval);
    let mut telemetry_tick = tokio::time::interval(settings.telemetry_interval);
    log_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    telemetry_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // the first tick of each interval fires immediately; skip it so the task does
    // not race a just-registered worker with an empty first push
    log_tick.tick().await;
    telemetry_tick.tick().await;

    let mut pending_logs: Vec<WorkerLogChunk> = Vec::new();
    let mut publication = TelemetryPublication::AwaitingFirstSample;
    let mut consecutive_failures: u32 = 0;
    loop {
        let telemetry = tokio::select! {
            _ = log_tick.tick() => None,
            _ = telemetry_tick.tick() => {
                if !publication.should_sample(&sink) {
                    continue;
                }
                sample_gpu(GPU_SAMPLE_TIMEOUT).await
            }
        };

        // resend an unacknowledged batch before draining new lines, so a transient
        // failure never silently discards logs; resend is idempotent by sequence
        if pending_logs.is_empty() {
            pending_logs = sink.drain(MAX_LOG_CHUNKS_PER_PUSH);
        }
        if pending_logs.is_empty() && telemetry.is_none() {
            continue;
        }

        let sent_sample = telemetry.is_some();
        let request = PublishWorkerObservationRequest {
            queue_id: queue_id.clone(),
            worker_id: worker_id.clone(),
            mutation_id: MutationId::new(),
            telemetry,
            logs: pending_logs.clone(),
        };
        let error = match client.publish_observation(&endpoint, request).await {
            Ok(_) => {
                publication.acknowledged(sent_sample);
                pending_logs.clear();
                if consecutive_failures > 0 {
                    // the outage is only visible to an operator once it reaches
                    // the retained log, so record it where the logs already go
                    sink.push(
                        WorkerLogStream::System,
                        &push_recovery_line(consecutive_failures),
                    );
                    consecutive_failures = 0;
                }
                continue;
            }
            Err(error) => error,
        };

        match classify_push_error(&error) {
            PushFailure::Unsupported => {
                eprintln!(
                    "cloudlease: control plane does not accept worker observations; disabling telemetry for worker {worker_id}"
                );
                return;
            }
            PushFailure::Fatal => {
                eprintln!(
                    "cloudlease: worker observation push was rejected for worker {worker_id}, disabling telemetry: {error}"
                );
                return;
            }
            PushFailure::Transient => {
                // keep the batch and retry on the next tick
                consecutive_failures = consecutive_failures.saturating_add(1);
                // the tick is seconds long, so reporting on powers of two keeps a
                // long outage visible without flooding stderr
                if consecutive_failures.is_power_of_two() {
                    eprintln!(
                        "cloudlease: worker observation push failed {consecutive_failures} times for worker {worker_id}: {error}"
                    );
                }
            }
        }
    }
}

/// How the observability task must react to one failed push
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushFailure {
    /// The control plane does not implement observation pushes
    Unsupported,
    /// The same push can succeed later, so the batch is kept
    Transient,
    /// The control plane refuses this worker's pushes for good
    Fatal,
}

/// Decides whether a failed push may be retried, is hopeless, or is unsupported
///
/// Retry advice comes from the client rather than from a status list here, so a
/// service that marks an error retryable keeps its telemetry flowing.
fn classify_push_error(error: &WorkClientError) -> PushFailure {
    if is_unsupported(error) {
        return PushFailure::Unsupported;
    }
    if error.is_retryable() {
        return PushFailure::Transient;
    }
    PushFailure::Fatal
}

/// Renders the system log line that closes a push outage
fn push_recovery_line(failures: u32) -> String {
    format!("observation push recovered after {failures} failures")
}

/// Samples the first GPU through `nvidia-smi`, tolerating absent hardware
pub(crate) async fn sample_gpu(timeout: Duration) -> Option<WorkerTelemetrySample> {
    let output = tokio::time::timeout(timeout, run_nvidia_smi())
        .await
        .ok()??;
    let line = output.lines().next()?;
    let mut sample = parse_nvidia_smi_row(line);
    sample.observed_at_unix_seconds = now_unix_seconds();
    sample.provider_instance_id = provider_instance_id();
    // a bad reading must never poison the push; drop an out-of-bounds sample
    sample.validate().ok()?;
    Some(sample)
}

async fn run_nvidia_smi() -> Option<String> {
    let output = Command::new("nvidia-smi")
        .args([
            "--query-gpu=name,utilization.gpu,temperature.gpu,memory.used,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// Parses one `nvidia-smi` CSV row, clamping values into their reported bounds
///
/// The row is `name, utilization, temperature, memory.used, memory.total` with
/// `nounits`. Any field may be `[N/A]` or `[Not Supported]` and becomes `None`.
/// The caller stamps the observation time and provider identity.
pub(crate) fn parse_nvidia_smi_row(line: &str) -> WorkerTelemetrySample {
    let mut fields = line.split(',').map(str::trim);
    let gpu_name = fields.next().and_then(non_empty_field).map(clamp_gpu_name);
    let gpu_utilization_percent = fields
        .next()
        .and_then(parse_field::<u8>)
        .map(|v| v.min(100));
    let gpu_temperature_celsius = fields
        .next()
        .and_then(parse_field::<i16>)
        .map(|v| v.clamp(MIN_GPU_TEMPERATURE_CELSIUS, MAX_GPU_TEMPERATURE_CELSIUS));
    let gpu_memory_used_mib = fields.next().and_then(parse_field::<u32>);
    let gpu_memory_total_mib = fields.next().and_then(parse_field::<u32>);
    // never report used above total; a mismatched pair drops the used figure
    let gpu_memory_used_mib = match (gpu_memory_used_mib, gpu_memory_total_mib) {
        (Some(used), Some(total)) if used > total => None,
        (used, _) => used,
    };

    WorkerTelemetrySample {
        gpu_name,
        gpu_utilization_percent,
        gpu_temperature_celsius,
        gpu_memory_used_mib,
        gpu_memory_total_mib,
        provider_instance_id: None,
        observed_at_unix_seconds: 0,
    }
}

/// Reads the provider instance identity from the worker's environment
pub(crate) fn provider_instance_id() -> Option<String> {
    let raw = env::var(PROVIDER_INSTANCE_ID_ENV)
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| env::var(VAST_CONTAINER_LABEL_ENV).ok())?;
    sanitize_provider_instance_id(&raw)
}

/// Strips a Vast.ai `C.` prefix and bounds a provider instance identity
fn sanitize_provider_instance_id(raw: &str) -> Option<String> {
    let candidate = raw.strip_prefix("C.").unwrap_or(raw).trim();
    if candidate.is_empty() {
        return None;
    }
    let truncated = truncate_on_boundary(candidate, MAX_PROVIDER_INSTANCE_ID_BYTES);
    let valid = truncated
        .bytes()
        .all(|byte| byte.is_ascii_graphic() || byte == b' ');
    valid.then(|| truncated.to_owned())
}

fn is_unsupported(error: &WorkClientError) -> bool {
    match error {
        WorkClientError::Remote(remote) => remote.code == WorkErrorCode::InvalidRequest,
        WorkClientError::HttpStatus(status) => *status == 400,
        _ => false,
    }
}

fn non_empty_field(field: &str) -> Option<&str> {
    if field.is_empty() || field.starts_with('[') {
        return None;
    }
    Some(field)
}

fn parse_field<T: std::str::FromStr>(field: &str) -> Option<T> {
    non_empty_field(field)?.parse().ok()
}

fn clamp_gpu_name(name: &str) -> String {
    let sanitized = sanitize_line(name);
    truncate_on_boundary(&sanitized, MAX_GPU_NAME_BYTES).to_owned()
}

/// Removes ANSI escape sequences and control characters, then bounds the length
fn sanitize_line(raw: &str) -> String {
    let without_ansi = strip_ansi(raw);
    let cleaned: String = without_ansi
        .chars()
        .filter_map(|character| match character {
            '\t' => Some(' '),
            other if other.is_control() => None,
            other => Some(other),
        })
        .collect();
    let trimmed = cleaned.trim();
    truncate_on_boundary(trimmed, MAX_LOG_LINE_BYTES).to_owned()
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\u{1b}' {
            out.push(character);
            continue;
        }
        // ESC [ ... final byte in @..~ is a CSI sequence; other escapes drop the
        // single following byte
        if chars.peek() == Some(&'[') {
            chars.next();
            while let Some(&next) = chars.peek() {
                chars.next();
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            chars.next();
        }
    }
    out
}

fn truncate_on_boundary(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn sequence_seed() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn now_unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use cloudlease_client::WorkClientError;
    use cloudlease_queue::{WorkErrorCode, WorkProtocolError, WorkerLogStream};

    use super::{
        LogSink, PushFailure, classify_push_error, parse_nvidia_smi_row, push_recovery_line,
        sanitize_line, strip_ansi,
    };

    fn remote(code: WorkErrorCode, retryable: bool) -> WorkClientError {
        WorkClientError::Remote(WorkProtocolError {
            code,
            message: "rejected".to_owned(),
            retryable,
        })
    }

    #[test]
    fn parses_a_real_nvidia_smi_row() {
        let sample = parse_nvidia_smi_row("NVIDIA GeForce RTX 4090, 97, 69, 21800, 24564");
        assert_eq!(sample.gpu_name.as_deref(), Some("NVIDIA GeForce RTX 4090"));
        assert_eq!(sample.gpu_utilization_percent, Some(97));
        assert_eq!(sample.gpu_temperature_celsius, Some(69));
        assert_eq!(sample.gpu_memory_used_mib, Some(21_800));
        assert_eq!(sample.gpu_memory_total_mib, Some(24_564));
    }

    #[test]
    fn tolerates_unavailable_fields() {
        let sample = parse_nvidia_smi_row("Tesla T4, [N/A], [Not Supported], [N/A], 15360");
        assert_eq!(sample.gpu_name.as_deref(), Some("Tesla T4"));
        assert_eq!(sample.gpu_utilization_percent, None);
        assert_eq!(sample.gpu_temperature_celsius, None);
        assert_eq!(sample.gpu_memory_used_mib, None);
        assert_eq!(sample.gpu_memory_total_mib, Some(15_360));
    }

    #[test]
    fn drops_used_memory_above_total() {
        let sample = parse_nvidia_smi_row("GPU, 10, 40, 9999, 1000");
        assert_eq!(sample.gpu_memory_used_mib, None);
        assert_eq!(sample.gpu_memory_total_mib, Some(1_000));
    }

    #[test]
    fn strips_ansi_and_control_characters() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m"), "red");
        assert_eq!(
            sanitize_line("\u{1b}[1mhello\u{1b}[0m\tworld\u{7}"),
            "hello world"
        );
    }

    #[test]
    fn initial_idle_keeps_sampling_until_the_first_accepted_gpu_report() {
        let sink = LogSink::new();
        let mut publication = super::TelemetryPublication::AwaitingFirstSample;
        sink.enter_idle();
        assert!(publication.should_sample(&sink));
        publication.acknowledged(false);
        assert!(
            publication.should_sample(&sink),
            "a log-only push has no instance id"
        );
        publication.acknowledged(true);
        assert!(!publication.should_sample(&sink));
        sink.leave_idle();
        assert!(publication.should_sample(&sink));
    }

    #[test]
    fn a_new_assignment_rearms_idle_logging_and_telemetry() {
        let sink = LogSink::new();
        sink.enter_idle();
        sink.enter_idle();
        assert!(sink.lock().idle);
        sink.leave_idle();
        assert!(!sink.lock().idle);
        sink.enter_idle();
        let logs = sink.drain(10);
        assert_eq!(logs.len(), 2);
        assert!(
            logs.iter()
                .all(|line| line.text == "idle: no work available")
        );
    }

    #[test]
    fn sink_assigns_increasing_sequences_across_streams() {
        let sink = LogSink::new();
        sink.push(WorkerLogStream::Stdout, "first\nsecond");
        sink.push(WorkerLogStream::Stderr, "third");
        let drained = sink.drain(16);
        let sequences: Vec<u64> = drained.iter().map(|chunk| chunk.sequence).collect();
        assert_eq!(drained.len(), 3);
        assert!(sequences.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(drained[0].text, "first");
        assert_eq!(drained[2].stream, WorkerLogStream::Stderr);
    }

    #[test]
    fn overflow_drops_oldest_and_reports_the_loss() {
        let sink = LogSink::new();
        for index in 0..(super::LOG_BUFFER_CAPACITY + 5) {
            sink.push(WorkerLogStream::Stdout, &format!("line-{index}"));
        }
        let mut drained = Vec::new();
        loop {
            let batch = sink.drain(super::MAX_LOG_CHUNKS_PER_PUSH);
            if batch.is_empty() {
                break;
            }
            drained.extend(batch);
        }
        // the oldest five lines were evicted, replaced by one system drop notice
        assert!(drained.iter().any(|chunk| {
            chunk.stream == WorkerLogStream::System && chunk.text == "dropped 5 log lines"
        }));
        assert!(drained.iter().all(|chunk| chunk.text != "line-0"));
    }

    #[test]
    fn an_older_control_plane_reads_as_unsupported_rather_than_fatal() {
        assert_eq!(
            classify_push_error(&remote(WorkErrorCode::InvalidRequest, false)),
            PushFailure::Unsupported
        );
        assert_eq!(
            classify_push_error(&WorkClientError::HttpStatus(400)),
            PushFailure::Unsupported
        );
    }

    #[test]
    fn a_retryable_rejection_keeps_the_batch_pending() {
        assert_eq!(
            classify_push_error(&remote(WorkErrorCode::StateUnavailable, true)),
            PushFailure::Transient
        );
        assert_eq!(
            classify_push_error(&WorkClientError::HttpStatus(503)),
            PushFailure::Transient
        );
    }

    #[test]
    fn a_refusal_this_worker_cannot_outlive_is_fatal() {
        for code in [
            WorkErrorCode::Unauthorized,
            WorkErrorCode::WorkerNotRegistered,
            WorkErrorCode::MutationConflict,
        ] {
            assert_eq!(
                classify_push_error(&remote(code, false)),
                PushFailure::Fatal
            );
        }
    }

    #[test]
    fn a_recovered_outage_lands_in_the_retained_log() {
        let sink = LogSink::new();
        sink.push(WorkerLogStream::System, &push_recovery_line(3));
        let drained = sink.drain(4);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].stream, WorkerLogStream::System);
        assert_eq!(
            drained[0].text,
            "observation push recovered after 3 failures"
        );
    }

    #[test]
    fn provider_id_strips_the_vast_prefix() {
        assert_eq!(
            super::sanitize_provider_instance_id("C.12345").as_deref(),
            Some("12345")
        );
        assert_eq!(
            super::sanitize_provider_instance_id("i-0abc123").as_deref(),
            Some("i-0abc123")
        );
        assert_eq!(super::sanitize_provider_instance_id("C.").as_deref(), None);
    }
}
