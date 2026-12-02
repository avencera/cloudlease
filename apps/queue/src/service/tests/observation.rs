//! Worker telemetry, log pages, and observability retention

use super::{
    CancelQueueRequest, Harness, MAX_LOG_CHUNKS_PER_PUSH, MAX_WORKER_LOG_LINES, NOW,
    PublishWorkerObservationRequest, QueueAuthority, QueueState, QueueStore,
    RETAINED_OBSERVABILITY_SECONDS, RETAINED_WORKER_LOG_ROWS, RetryPolicy, ServiceError,
    WorkAction, WorkErrorCode, WorkFailureCategory, WorkResult, WorkerLogChunk, WorkerLogRow,
    WorkerLogStream, WorkerLogsRequest, WorkerTelemetrySample, complete, fail, mutation, queue_id,
    units, worker,
};

fn telemetry_sample(observed_at: i64) -> WorkerTelemetrySample {
    WorkerTelemetrySample {
        gpu_name: Some("NVIDIA GeForce RTX 4090".to_owned()),
        gpu_utilization_percent: Some(97),
        gpu_temperature_celsius: Some(69),
        gpu_memory_used_mib: Some(21_800),
        gpu_memory_total_mib: Some(24_564),
        provider_instance_id: Some("12345".to_owned()),
        observed_at_unix_seconds: observed_at,
    }
}

fn log_chunk(sequence: u64, text: &str) -> WorkerLogChunk {
    WorkerLogChunk {
        sequence,
        stream: WorkerLogStream::Stdout,
        observed_at_unix_seconds: NOW,
        text: text.to_owned(),
    }
}

fn observation(
    name: &str,
    seed: u8,
    telemetry: Option<WorkerTelemetrySample>,
    logs: Vec<WorkerLogChunk>,
) -> WorkAction {
    WorkAction::PublishWorkerObservation(PublishWorkerObservationRequest {
        queue_id: queue_id(),
        worker_id: worker(name),
        mutation_id: mutation(seed),
        telemetry,
        logs,
    })
}

fn worker_summary(harness: &mut Harness, name: &str) -> cloudlease_queue::WorkerSummary {
    harness
        .service()
        .worker_summaries()
        .unwrap()
        .into_iter()
        .find(|summary| summary.worker_id == worker(name))
        .expect("worker summary exists")
}

#[test]
fn a_worker_observation_surfaces_telemetry_with_zeroed_failure_counts() {
    let mut harness = Harness::new(2);
    harness.register("gpu-1", 0x0f);
    harness
        .execute(observation(
            "gpu-1",
            0x10,
            Some(telemetry_sample(NOW)),
            vec![log_chunk(1, "unit 8841 ok")],
        ))
        .unwrap();

    let summary = worker_summary(&mut harness, "gpu-1");
    let telemetry = summary.telemetry.expect("telemetry present");
    assert_eq!(telemetry.gpu_utilization_percent, Some(97));
    assert_eq!(telemetry.gpu_temperature_celsius, Some(69));
    assert_eq!(summary.failed_attempts, 0);
    assert_eq!(summary.retryable_failed_attempts, 0);
    assert_eq!(summary.expired_attempts, 0);
}

#[test]
fn a_future_dated_telemetry_sample_is_clamped_to_the_service_clock() {
    let mut harness = Harness::new(1);
    harness.register("gpu-1", 0x12);
    harness
        .execute(observation(
            "gpu-1",
            0x11,
            Some(telemetry_sample(NOW + 10_000)),
            Vec::new(),
        ))
        .unwrap();

    let summary = worker_summary(&mut harness, "gpu-1");
    assert_eq!(
        summary.telemetry.unwrap().observed_at_unix_seconds,
        harness.now
    );
}

#[test]
fn per_worker_counts_attribute_a_terminal_failure_to_its_worker() {
    let mut harness = Harness::with_request(units(1), |request| {
        request.retry_policy = RetryPolicy::new(1, false, false).unwrap();
    });
    let assignment = harness.claim("gpu-1", 0x20).unwrap();
    harness
        .execute(fail(
            &assignment,
            "gpu-1",
            0x21,
            WorkFailureCategory::HandlerFailed,
        ))
        .unwrap();

    let summary = worker_summary(&mut harness, "gpu-1");
    assert_eq!(summary.failed_attempts, 1);
    assert_eq!(summary.retryable_failed_attempts, 0);
}

#[test]
fn worker_log_lines_page_by_cursor_and_ignore_replayed_sequences() {
    let mut harness = Harness::new(1);
    harness.register("gpu-1", 0x2f);
    harness
        .execute(observation(
            "gpu-1",
            0x30,
            None,
            vec![log_chunk(1, "first"), log_chunk(2, "second")],
        ))
        .unwrap();
    // a resend of sequence 2 plus a new line 3 must not duplicate line 2
    harness
        .execute(observation(
            "gpu-1",
            0x31,
            None,
            vec![log_chunk(2, "second"), log_chunk(3, "third")],
        ))
        .unwrap();

    let page = match harness
        .execute(WorkAction::WorkerLogs(WorkerLogsRequest {
            queue_id: queue_id(),
            worker_id: worker("gpu-1"),
            after_sequence: 0,
            limit: 2,
        }))
        .unwrap()
    {
        WorkResult::WorkerLogs(page) => page,
        other => panic!("expected worker logs, got {other:?}"),
    };
    assert_eq!(page.lines.len(), 2);
    assert_eq!(page.lines[0].sequence, 1);
    assert_eq!(page.lines[1].sequence, 2);
    assert_eq!(page.next_after_sequence, Some(2));

    let rest = match harness
        .execute(WorkAction::WorkerLogs(WorkerLogsRequest {
            queue_id: queue_id(),
            worker_id: worker("gpu-1"),
            after_sequence: 2,
            limit: 2,
        }))
        .unwrap()
    {
        WorkResult::WorkerLogs(page) => page,
        other => panic!("expected worker logs, got {other:?}"),
    };
    assert_eq!(rest.lines.len(), 1);
    assert_eq!(rest.lines[0].sequence, 3);
    assert_eq!(rest.lines[0].text, "third");
    assert_eq!(rest.next_after_sequence, None);
}

#[test]
fn a_worker_cannot_read_worker_logs_and_an_operator_cannot_publish() {
    let mut harness = Harness::new(1);
    harness.register("gpu-1", 0x3f);
    let credential_hash = harness.queue().external_credential_hash().unwrap();

    let worker_reads_logs = harness.service().execute(
        WorkAction::WorkerLogs(WorkerLogsRequest {
            queue_id: queue_id(),
            worker_id: worker("gpu-1"),
            after_sequence: 0,
            limit: 16,
        }),
        QueueAuthority::Worker(credential_hash),
    );
    assert!(matches!(worker_reads_logs, Err(ServiceError::Unauthorized)));

    let operator_publishes = harness.service().execute(
        observation("gpu-1", 0x40, Some(telemetry_sample(NOW)), Vec::new()),
        QueueAuthority::Operator,
    );
    assert!(matches!(
        operator_publishes,
        Err(ServiceError::Unauthorized)
    ));
}

#[test]
fn an_out_of_range_telemetry_sample_is_rejected() {
    let mut harness = Harness::new(1);
    harness.register("gpu-1", 0x4f);
    let credential_hash = harness.queue().external_credential_hash().unwrap();
    let mut sample = telemetry_sample(NOW);
    sample.gpu_utilization_percent = Some(150);
    let rejected = harness.service().execute(
        observation("gpu-1", 0x50, Some(sample), Vec::new()),
        QueueAuthority::Worker(credential_hash),
    );
    assert!(matches!(rejected, Err(ServiceError::InvalidRequest(_))));
}

#[test]
fn an_observation_from_an_unregistered_worker_is_rejected_without_a_worker_row() {
    let mut harness = Harness::new(1);

    let rejected = harness.execute(observation(
        "ghost",
        0x51,
        Some(telemetry_sample(NOW)),
        vec![log_chunk(1, "phantom")],
    ));

    let Err(error) = rejected else {
        panic!("expected an unregistered worker rejection");
    };
    assert!(matches!(error, ServiceError::WorkerNotRegistered));
    assert_eq!(
        error.response(),
        (404, WorkErrorCode::WorkerNotRegistered, false)
    );
    // a push must never be the thing that materializes a worker
    assert!(harness.service().worker_summaries().unwrap().is_empty());
    assert!(retained_logs(&harness, "ghost").is_empty());
}

#[test]
fn a_restarted_worker_seeded_far_ahead_keeps_the_earlier_tail() {
    let mut harness = Harness::new(1);
    harness.register("gpu-1", 0x52);
    harness
        .execute(observation(
            "gpu-1",
            0x53,
            None,
            vec![log_chunk(1, "before")],
        ))
        .unwrap();

    // a restart reseeds the sequence from the wall clock, which lands millions
    // above the previous run; retention counts rows, so the old tail survives
    harness
        .execute(observation(
            "gpu-1",
            0x54,
            None,
            vec![log_chunk(1_700_000_000_000, "after")],
        ))
        .unwrap();

    let retained = retained_logs(&harness, "gpu-1");
    assert_eq!(retained.len(), 2);
    assert_eq!(retained[0].text, "before");
    assert_eq!(retained[1].text, "after");
}

#[test]
fn retention_keeps_only_the_newest_thousand_log_lines_per_worker() {
    const PUSHES: u64 = 20;
    const CHUNKS_PER_PUSH: u64 = MAX_LOG_CHUNKS_PER_PUSH as u64;

    let mut harness = Harness::new(1);
    harness.register("gpu-1", 0x55);
    for push in 0..PUSHES {
        let logs = (1..=CHUNKS_PER_PUSH)
            .map(|offset| {
                let sequence = push * CHUNKS_PER_PUSH + offset;
                log_chunk(sequence, &format!("line-{sequence}"))
            })
            .collect();
        harness
            .execute(observation("gpu-1", 0x56, None, logs))
            .unwrap();
    }

    let total = PUSHES * CHUNKS_PER_PUSH;
    let retained = retained_logs(&harness, "gpu-1");
    assert_eq!(retained.len() as u64, RETAINED_WORKER_LOG_ROWS);
    assert_eq!(retained[0].sequence, total - RETAINED_WORKER_LOG_ROWS + 1);
    assert_eq!(retained.last().unwrap().sequence, total);
}

#[test]
fn a_terminal_queue_keeps_its_observability_for_a_day_and_then_purges_it() {
    let mut harness = Harness::new(1);
    harness.register("gpu-1", 0x57);
    harness
        .execute(observation(
            "gpu-1",
            0x58,
            Some(telemetry_sample(NOW)),
            vec![log_chunk(1, "unit ok")],
        ))
        .unwrap();
    let assignment = harness.claim("gpu-1", 0x59).unwrap();
    harness
        .execute(complete(&assignment, "gpu-1", 0x5a, "{}"))
        .unwrap();
    assert_eq!(harness.queue_state(), QueueState::Completed);

    let purge_at = NOW + RETAINED_OBSERVABILITY_SECONDS;
    harness.at(purge_at - 1).service().reap_expired().unwrap();
    assert_eq!(retained_logs(&harness, "gpu-1").len(), 1);
    assert_eq!(
        harness.service().alarm_target().unwrap(),
        Some(purge_at),
        "the retention window is the only remaining scheduled change"
    );

    harness.at(purge_at).service().reap_expired().unwrap();

    assert!(retained_logs(&harness, "gpu-1").is_empty());
    assert!(harness.store.worker_telemetry().unwrap().is_empty());
    // nothing is left to schedule, so the object goes quiet
    assert_eq!(harness.service().alarm_target().unwrap(), None);
}

#[test]
fn a_cancelled_queue_retains_its_observability_across_the_window() {
    let mut harness = Harness::new(1);
    harness.register("gpu-1", 0x5b);
    harness
        .execute(observation(
            "gpu-1",
            0x5c,
            Some(telemetry_sample(NOW)),
            vec![log_chunk(1, "cancelled mid-run")],
        ))
        .unwrap();
    harness
        .execute(WorkAction::Cancel(CancelQueueRequest {
            queue_id: queue_id(),
            mutation_id: mutation(0x5d),
        }))
        .unwrap();
    assert_eq!(harness.queue_state(), QueueState::Cancelled);

    let purge_at = NOW + RETAINED_OBSERVABILITY_SECONDS;
    harness.at(purge_at - 1).service().reap_expired().unwrap();
    assert_eq!(retained_logs(&harness, "gpu-1").len(), 1);
    assert_eq!(harness.store.worker_telemetry().unwrap().len(), 1);

    harness.at(purge_at).service().reap_expired().unwrap();

    assert!(retained_logs(&harness, "gpu-1").is_empty());
    assert!(harness.store.worker_telemetry().unwrap().is_empty());
}

/// Reads every retained log line for one worker by paging the store
fn retained_logs(harness: &Harness, name: &str) -> Vec<WorkerLogRow> {
    let mut lines: Vec<WorkerLogRow> = Vec::new();
    let mut after = 0;
    loop {
        let page = harness
            .store
            .worker_logs(&worker(name), after, MAX_WORKER_LOG_LINES)
            .unwrap();
        let Some(last) = page.last() else {
            return lines;
        };
        after = last.sequence;
        lines.extend(page);
    }
}
