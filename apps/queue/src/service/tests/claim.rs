//! Claim order, the active lease ceiling, and the queue claim controls

use super::{
    ClaimWorkRequest, Harness, LEASE_SECONDS, MaximumActiveLeases, NOW, QueueClaimMode, QueueState,
    QueueStore, RegisterWorkerRequest, RequeueWorkUnitsRequest, RetryPolicy, ServiceError,
    WorkAction, WorkFailureCategory, WorkResult, WorkUnitState, complete, fail, mutation, queue_id,
    set_max_active_leases, set_queue_claim_mode, unit_id, units, worker,
};

#[test]
fn claims_follow_manifest_order_until_a_unit_is_retried() {
    let mut harness = Harness::new(3);

    let first = harness.claim("worker-a", 1).unwrap();
    let second = harness.claim("worker-b", 2).unwrap();
    assert_eq!(first.unit_id, unit_id(0));
    assert_eq!(second.unit_id, unit_id(1));
    assert_eq!(
        first.workload_payload,
        serde_json::json!({"campaign": "test"})
    );
    assert_eq!(
        first.workload_payload_digest,
        super::WorkPayloadDigest::digest(br#"{"campaign":"test"}"#)
    );

    // returning the first unit to pending gives it a higher attempt count, so it
    // is retried before the untried third unit
    harness
        .execute(fail(
            &first,
            "worker-a",
            3,
            WorkFailureCategory::HandlerFailed,
        ))
        .unwrap();
    let retried = harness.claim("worker-a", 4).unwrap();

    assert_eq!(retried.unit_id, unit_id(0));
    assert_eq!(retried.attempt.get(), 2);
    assert_eq!(harness.claim("worker-c", 5).unwrap().unit_id, unit_id(2));
}

#[test]
fn repeating_a_claim_mutation_returns_the_same_active_lease() {
    let mut harness = Harness::new(2);

    let first = harness.claim("worker-a", 1).unwrap();
    let repeated = harness.claim("worker-a", 1).unwrap();

    assert_eq!(first.lease_id, repeated.lease_id);
    assert_eq!(first.unit_id, repeated.unit_id);

    // once the lease is reaped the same claim identity can no longer recover it
    let expired = harness
        .at(NOW + i64::from(LEASE_SECONDS) + 1)
        .execute(WorkAction::Claim(ClaimWorkRequest {
            queue_id: queue_id(),
            worker_id: worker("worker-a"),
            mutation_id: mutation(1),
        }));

    assert!(matches!(expired, Err(ServiceError::LeaseExpired)));
}

#[test]
fn a_claim_mutation_whose_lease_ended_reports_the_lost_lease() {
    let mut harness = Harness::new(1);
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(complete(&assignment, "worker-a", 2, "{}"))
        .unwrap();

    let outcome = harness.execute(WorkAction::Claim(ClaimWorkRequest {
        queue_id: queue_id(),
        worker_id: worker("worker-a"),
        mutation_id: mutation(1),
    }));

    assert!(matches!(outcome, Err(ServiceError::LeaseExpired)));
}

#[test]
fn an_empty_claim_refreshes_the_idle_worker() {
    let mut harness = Harness::new(1);
    harness.claim("busy", 1).unwrap();
    harness.register("idle", 2);
    assert!(harness.at(NOW + 5).claim("idle", 3).is_none());
    let contact = harness.store.worker(&worker("idle")).unwrap().unwrap();
    assert_eq!(contact.last_seen_at, NOW + 5);
    assert_eq!(contact.last_mutation_id, mutation(3));
}

#[test]
fn claims_stop_at_the_active_lease_ceiling_and_when_the_queue_ends() {
    let mut harness = Harness::with_request(units(3), |request| {
        request.max_active_leases = MaximumActiveLeases::new(1).unwrap();
    });

    assert!(harness.claim("worker-a", 1).is_some());
    assert!(harness.claim("worker-b", 2).is_none());

    let assignment = harness.store.active_leases().unwrap();
    assert_eq!(assignment.len(), 1);
}

#[test]
fn active_lease_limit_scales_up_and_drains_down_without_revocation() {
    let mut harness = Harness::with_request(units(5), |request| {
        request.max_active_leases = MaximumActiveLeases::new(2).unwrap();
    });
    let first = harness.claim("worker-a", 1).unwrap();
    let second = harness.claim("worker-b", 2).unwrap();
    assert!(harness.claim("worker-c", 3).is_none());

    let raised = harness.execute(set_max_active_leases(10, 3)).unwrap();
    assert!(matches!(
        raised,
        WorkResult::MaxActiveLeasesSet(outcome) if outcome.max_active_leases.get() == 3
    ));
    let third = harness.claim("worker-c", 4).unwrap();

    harness.execute(set_max_active_leases(11, 1)).unwrap();
    assert_eq!(harness.store.active_lease_count().unwrap(), 3);
    assert!(harness.claim("worker-d", 5).is_none());

    harness
        .execute(complete(&first, "worker-a", 12, "first"))
        .unwrap();
    harness
        .execute(complete(&second, "worker-b", 13, "second"))
        .unwrap();
    assert!(harness.claim("worker-d", 6).is_none());

    harness
        .execute(complete(&third, "worker-c", 14, "third"))
        .unwrap();
    assert!(harness.claim("worker-d", 7).is_some());
}

#[test]
fn pause_stops_new_claims_without_revoking_active_leases() {
    let mut harness = Harness::new(2);
    let first = harness.claim("worker-a", 1).unwrap();

    let paused = harness
        .execute(set_queue_claim_mode(10, QueueClaimMode::Paused))
        .unwrap();
    assert!(matches!(
        paused,
        WorkResult::QueueClaimModeSet(outcome)
            if outcome.claim_mode == QueueClaimMode::Paused
    ));
    assert!(harness.claim("worker-b", 2).is_none());

    harness
        .execute(complete(&first, "worker-a", 3, "done"))
        .unwrap();
    assert_eq!(harness.unit_state(0), WorkUnitState::Completed);
    assert!(harness.claim("worker-b", 4).is_none());

    harness
        .execute(set_queue_claim_mode(11, QueueClaimMode::Open))
        .unwrap();
    assert!(harness.claim("worker-b", 5).is_some());
}

#[test]
fn pause_keeps_active_claim_replay_and_mutation_history() {
    let mut harness = Harness::new(2);
    let first = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(set_queue_claim_mode(10, QueueClaimMode::Paused))
        .unwrap();

    let replayed = harness.claim("worker-a", 1).unwrap();
    assert_eq!(replayed.lease_id, first.lease_id);

    harness
        .execute(set_queue_claim_mode(11, QueueClaimMode::Open))
        .unwrap();
    let replay = harness
        .execute(set_queue_claim_mode(10, QueueClaimMode::Paused))
        .unwrap();
    assert!(matches!(
        replay,
        WorkResult::QueueClaimModeSet(outcome)
            if outcome.claim_mode == QueueClaimMode::Paused
    ));
    assert_eq!(
        harness.service().queue_claim_control().unwrap().claim_mode,
        QueueClaimMode::Open
    );
    assert!(matches!(
        harness.execute(set_queue_claim_mode(10, QueueClaimMode::Open)),
        Err(ServiceError::MutationConflict)
    ));
}

#[test]
fn lease_limit_updates_replay_without_overwriting_a_later_value() {
    let mut harness = Harness::new(2);
    harness.execute(set_max_active_leases(10, 4)).unwrap();
    harness.execute(set_max_active_leases(11, 5)).unwrap();

    let replay = harness.execute(set_max_active_leases(10, 4)).unwrap();
    assert!(matches!(
        replay,
        WorkResult::MaxActiveLeasesSet(outcome) if outcome.max_active_leases.get() == 4
    ));
    assert_eq!(
        harness
            .service()
            .queue_controls()
            .unwrap()
            .max_active_leases
            .get(),
        5
    );
    assert!(matches!(
        harness.execute(set_max_active_leases(10, 6)),
        Err(ServiceError::MutationConflict)
    ));
}

#[test]
fn lease_limit_updates_accept_failed_queues_and_reject_closed_queues() {
    let mut failed = Harness::with_request(units(1), |request| {
        request.retry_policy = RetryPolicy::new(1, true, true).unwrap();
    });
    let assignment = failed.claim("worker-a", 1).unwrap();
    failed
        .execute(fail(
            &assignment,
            "worker-a",
            2,
            WorkFailureCategory::HandlerFailed,
        ))
        .unwrap();
    assert_eq!(failed.queue_state(), QueueState::Failed);
    assert!(failed.execute(set_max_active_leases(10, 4)).is_ok());

    let mut completed = Harness::new(1);
    completed.execute(set_max_active_leases(20, 4)).unwrap();
    let assignment = completed.claim("worker-a", 21).unwrap();
    completed
        .execute(complete(&assignment, "worker-a", 22, "done"))
        .unwrap();
    assert_eq!(completed.queue_state(), QueueState::Completed);
    assert!(matches!(
        completed.execute(set_max_active_leases(23, 5)),
        Err(ServiceError::QueueClosed)
    ));
    assert!(completed.execute(set_max_active_leases(20, 4)).is_ok());
}

#[test]
fn a_failed_queue_keeps_its_pause_control_when_work_is_requeued() {
    let mut harness = Harness::with_request(units(1), |request| {
        request.retry_policy = RetryPolicy::new(1, true, true).unwrap();
    });
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(fail(
            &assignment,
            "worker-a",
            2,
            WorkFailureCategory::HandlerFailed,
        ))
        .unwrap();
    harness
        .execute(set_queue_claim_mode(10, QueueClaimMode::Paused))
        .unwrap();
    harness
        .execute(WorkAction::Requeue(RequeueWorkUnitsRequest {
            queue_id: queue_id(),
            mutation_id: mutation(11),
            unit_ids: vec![unit_id(0)],
        }))
        .unwrap();

    assert_eq!(harness.queue_state(), QueueState::Active);
    assert!(harness.claim("worker-b", 3).is_none());
    assert_eq!(
        harness.service().queue_claim_control().unwrap().claim_mode,
        QueueClaimMode::Paused
    );
}

#[test]
fn an_empty_and_a_terminal_queue_both_answer_with_no_assignment() {
    let mut harness = Harness::new(1);
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(complete(&assignment, "worker-a", 2, "{}"))
        .unwrap();

    assert_eq!(harness.queue_state(), QueueState::Completed);
    assert!(harness.claim("worker-b", 3).is_none());
}

#[test]
fn registration_records_a_worker_before_it_holds_any_lease() {
    let mut harness = Harness::new(1);

    let registered = harness
        .execute(WorkAction::Register(RegisterWorkerRequest {
            queue_id: queue_id(),
            worker_id: worker("worker-a"),
            mutation_id: mutation(1),
        }))
        .unwrap();

    assert!(matches!(registered, WorkResult::Registered(_)));
    assert_eq!(harness.service().worker_summaries().unwrap().len(), 1);
}
