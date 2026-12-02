//! Lease expiry, queue deadlines, cancellation, alarms, and replay pruning

use super::{
    CancelQueueRequest, Harness, LEASE_SECONDS, LeaseDurationSeconds, LeaseStatus,
    MUTATION_RETENTION_SECONDS, NOW, QueueState, QueueStore, RenewLeaseRequest,
    RequeueWorkUnitsRequest, RetryPolicy, WorkAction, WorkFailureCategory, WorkResult,
    WorkUnitState, complete, fail, lease_identity, mutation, queue_id, unit_id, units,
};

#[test]
fn an_expired_lease_returns_its_unit_to_pending_within_the_attempt_budget() {
    // default queue policy is max_attempts = 3, so the first expiry requeues
    let mut harness = Harness::new(1);
    let assignment = harness.claim("worker-a", 1).unwrap();

    let reaped = harness
        .at(NOW + i64::from(LEASE_SECONDS) + 1)
        .service()
        .reap_expired()
        .unwrap();

    assert_eq!(reaped, 1);
    assert_eq!(harness.unit_state(0), WorkUnitState::Pending);
    assert_eq!(
        harness
            .store
            .event_kinds(&assignment.unit_id)
            .last()
            .unwrap(),
        "lease_expired_requeued"
    );

    // reaping is driven by durable conditions, so a repeated alarm changes nothing
    assert_eq!(harness.service().reap_expired().unwrap(), 0);
}

#[test]
fn an_expired_lease_ends_its_unit_once_the_attempt_budget_is_spent() {
    let mut harness = Harness::with_request(units(1), |request| {
        request.retry_policy = RetryPolicy::new(1, true, true).unwrap();
    });
    harness.claim("worker-a", 1).unwrap();

    harness
        .at(NOW + i64::from(LEASE_SECONDS) + 1)
        .service()
        .reap_expired()
        .unwrap();

    assert_eq!(harness.unit_state(0), WorkUnitState::Failed);
    assert_eq!(harness.queue_state(), QueueState::Failed);
    assert_eq!(
        harness.store.event_kinds(&unit_id(0)).last().unwrap(),
        "lease_expired_terminal"
    );
}

#[test]
fn the_queue_deadline_ends_every_remaining_unit() {
    let mut harness = Harness::new(3);
    harness.claim("worker-a", 1).unwrap();

    harness.at(NOW + 3_601).service().reap_expired().unwrap();

    assert_eq!(harness.queue_state(), QueueState::DeadlineExceeded);
    for ordinal in 0..3 {
        assert_eq!(harness.unit_state(ordinal), WorkUnitState::Failed);
    }
    assert_eq!(harness.service().alarm_target().unwrap(), None);
}

#[test]
fn a_completed_queue_remains_completed_after_its_deadline() {
    let mut harness = Harness::new(1);
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(complete(&assignment, "worker-a", 2, "{}"))
        .unwrap();
    assert_eq!(harness.queue_state(), QueueState::Completed);

    let reaped = harness.at(NOW + 3_601).service().reap_expired().unwrap();

    assert_eq!(reaped, 0);
    assert_eq!(harness.queue_state(), QueueState::Completed);
    assert_eq!(harness.unit_state(0), WorkUnitState::Completed);
}

#[test]
fn the_alarm_targets_the_earlier_of_lease_expiry_and_queue_deadline() {
    let mut harness = Harness::new(2);
    assert_eq!(
        harness.service().alarm_target().unwrap(),
        Some(NOW + 3_600),
        "with no lease the deadline is the only scheduled change"
    );

    harness.claim("worker-a", 1).unwrap();
    assert_eq!(
        harness.service().alarm_target().unwrap(),
        Some(NOW + i64::from(LEASE_SECONDS))
    );

    let assignment = harness.claim("worker-b", 2).unwrap();
    harness
        .execute(complete(&assignment, "worker-b", 3, "{}"))
        .unwrap();
    assert_eq!(
        harness.service().alarm_target().unwrap(),
        Some(NOW + i64::from(LEASE_SECONDS)),
        "the remaining lease still needs reaping"
    );
}

#[test]
fn a_short_deadline_clamps_the_lease_window() {
    let mut harness = Harness::with_request(units(1), |request| {
        request.deadline_unix_seconds = NOW + 10;
    });

    let assignment = harness.claim("worker-a", 1).unwrap();

    assert_eq!(assignment.expires_at_unix_seconds, NOW + 10);
}

#[test]
fn cancellation_ends_pending_work_and_drains_active_leases() {
    let mut harness = Harness::new(2);
    let assignment = harness.claim("worker-a", 1).unwrap();

    harness
        .execute(WorkAction::Cancel(CancelQueueRequest {
            queue_id: queue_id(),
            mutation_id: mutation(2),
        }))
        .unwrap();

    assert_eq!(harness.queue_state(), QueueState::Cancelling);
    assert_eq!(harness.unit_state(1), WorkUnitState::Cancelled);
    assert_eq!(harness.unit_state(0), WorkUnitState::Leased);

    let renewed = harness
        .execute(WorkAction::Renew(RenewLeaseRequest {
            lease: lease_identity(&assignment, "worker-a"),
            mutation_id: mutation(3),
            progress: None,
        }))
        .unwrap();

    assert!(matches!(renewed, WorkResult::Renewed(outcome) if outcome.queue_cancelled));
    assert_eq!(harness.unit_state(0), WorkUnitState::Cancelled);
    assert_eq!(harness.queue_state(), QueueState::Cancelled);
    assert_eq!(harness.service().alarm_target().unwrap(), None);
}

#[test]
fn cancellation_is_monotonic_and_replays_without_further_change() {
    let mut harness = Harness::new(1);
    let cancel = WorkAction::Cancel(CancelQueueRequest {
        queue_id: queue_id(),
        mutation_id: mutation(2),
    });

    harness.execute(cancel.clone()).unwrap();
    let replayed = harness.execute(cancel);

    assert!(replayed.is_ok());
    assert_eq!(harness.queue_state(), QueueState::Cancelled);
}

#[test]
fn replay_records_are_pruned_once_no_caller_could_still_retry() {
    let mut harness = Harness::with_request(units(1), |request| {
        request.deadline_unix_seconds = NOW + MUTATION_RETENTION_SECONDS * 4;
    });
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(WorkAction::Renew(RenewLeaseRequest {
            lease: lease_identity(&assignment, "worker-a"),
            mutation_id: mutation(2),
            progress: None,
        }))
        .unwrap();
    assert_eq!(harness.store.mutation_count(), 1);

    harness
        .at(NOW + MUTATION_RETENTION_SECONDS + 1)
        .service()
        .reap_expired()
        .unwrap();

    assert_eq!(harness.store.mutation_count(), 0);
}

#[test]
fn pruning_keeps_the_operator_replay_records_it_cannot_re_execute() {
    let mut harness = Harness::with_request(units(1), |request| {
        request.deadline_unix_seconds = NOW + MUTATION_RETENTION_SECONDS * 4;
    });
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(WorkAction::Renew(RenewLeaseRequest {
            lease: lease_identity(&assignment, "worker-a"),
            mutation_id: mutation(2),
            progress: None,
        }))
        .unwrap();
    harness
        .execute(fail(
            &assignment,
            "worker-a",
            3,
            WorkFailureCategory::ApplicationRejected,
        ))
        .unwrap();
    let requeue = WorkAction::Requeue(RequeueWorkUnitsRequest {
        queue_id: queue_id(),
        mutation_id: mutation(4),
        unit_ids: vec![unit_id(0)],
    });
    harness.execute(requeue.clone()).unwrap();

    harness
        .at(NOW + MUTATION_RETENTION_SECONDS + 1)
        .service()
        .reap_expired()
        .unwrap();

    assert!(harness.store.mutation(&mutation(2)).unwrap().is_none());
    assert!(harness.store.mutation(&mutation(3)).unwrap().is_some());
    assert!(harness.store.mutation(&mutation(4)).unwrap().is_some());
    // an operator requeue is bounded by operator action rather than by queue
    // life, so its record is kept forever: a delayed duplicate delivery has to
    // replay the count it returned instead of running against the manifest again
    let replayed = harness.execute(requeue).unwrap();

    assert!(matches!(replayed, WorkResult::Requeued(outcome) if outcome.requeued_units == 1));
}

#[test]
fn replay_retention_covers_a_lease_longer_than_the_retention_floor() {
    let lease_seconds = i64::from(LeaseDurationSeconds::MAX);
    let mut harness = Harness::with_request(units(1), |request| {
        request.lease_duration_seconds =
            LeaseDurationSeconds::new(LeaseDurationSeconds::MAX).unwrap();
        request.deadline_unix_seconds = NOW + lease_seconds * 8;
    });
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(WorkAction::Renew(RenewLeaseRequest {
            lease: lease_identity(&assignment, "worker-a"),
            mutation_id: mutation(2),
            progress: None,
        }))
        .unwrap();

    harness
        .at(NOW + MUTATION_RETENTION_SECONDS + 1)
        .service()
        .reap_expired()
        .unwrap();

    // the lease this renewal belongs to still has most of a day to run, so the
    // flat floor would drop the record while the worker can still replay it
    assert_eq!(harness.store.mutation_count(), 1);

    harness
        .at(NOW + lease_seconds * 2 + 1)
        .service()
        .reap_expired()
        .unwrap();

    assert_eq!(harness.store.mutation_count(), 0);
}

#[test]
fn reaping_closes_an_active_lease_its_unit_no_longer_points_at() {
    let mut harness = Harness::new(1);
    let assignment = harness.claim("worker-a", 1).unwrap();

    // durable state should never hold this, but an active row no unit refers to
    // would otherwise stay active forever, inflating the claim ceiling
    let mut unit = harness.store.unit(&unit_id(0)).unwrap().unwrap();
    unit.state = WorkUnitState::Completed;
    unit.active_lease_id = None;
    harness.store.put_unit(&unit).unwrap();

    let reaped_at = NOW + i64::from(LEASE_SECONDS) + 1;
    harness.at(reaped_at).service().reap_expired().unwrap();

    let lease = harness.store.lease(assignment.lease_id).unwrap().unwrap();
    assert_eq!(lease.status, LeaseStatus::Expired);
    assert_eq!(lease.finished_at, Some(reaped_at));
    assert_eq!(harness.store.active_lease_count().unwrap(), 0);
    assert_eq!(
        harness.unit_state(0),
        WorkUnitState::Completed,
        "the unit already moved on and must not be touched"
    );
}
