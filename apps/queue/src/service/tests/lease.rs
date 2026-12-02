//! Lease renewal, completion, failure, and result retention

use super::{
    CompleteLeaseRequest, Harness, LEASE_SECONDS, NOW, QueueState, QueueStore, RenewLeaseRequest,
    ResultPolicy, ResultSizeLimit, RetryPolicy, ServiceError, WorkAction, WorkFailureCategory,
    WorkPayloadDigest, WorkProgress, WorkRate, WorkResult, WorkResultBody, WorkUnitState, complete,
    fail, lease_identity, mutation, unit_id, units,
};
use std::num::NonZeroU64;

#[test]
fn renewal_extends_the_lease_and_keeps_progress_monotonic() {
    let mut harness = Harness::new(1);
    let assignment = harness.claim("worker-a", 1).unwrap();
    let progress = |completed| {
        WorkProgress::new(
            completed,
            NonZeroU64::new(100),
            Some(WorkRate::new(2.0).unwrap()),
        )
        .unwrap()
    };

    let renewed = harness
        .at(NOW + 10)
        .execute(WorkAction::Renew(RenewLeaseRequest {
            lease: lease_identity(&assignment, "worker-a"),
            mutation_id: mutation(2),
            progress: Some(progress(30)),
        }));
    let backwards = harness.execute(WorkAction::Renew(RenewLeaseRequest {
        lease: lease_identity(&assignment, "worker-a"),
        mutation_id: mutation(3),
        progress: Some(progress(20)),
    }));

    assert!(matches!(
        renewed,
        Ok(WorkResult::Renewed(outcome))
            if outcome.expires_at_unix_seconds == NOW + 10 + i64::from(LEASE_SECONDS)
                && !outcome.queue_cancelled
    ));
    assert!(matches!(backwards, Err(ServiceError::ProgressConflict)));
}

#[test]
fn a_replayed_renewal_returns_its_first_expiry_and_conflicts_on_new_content() {
    let mut harness = Harness::new(1);
    let assignment = harness.claim("worker-a", 1).unwrap();
    let renew = |progress| {
        WorkAction::Renew(RenewLeaseRequest {
            lease: lease_identity(&assignment, "worker-a"),
            mutation_id: mutation(2),
            progress,
        })
    };

    let first = harness.at(NOW + 10).execute(renew(None)).unwrap();
    let replayed = harness.at(NOW + 20).execute(renew(None)).unwrap();
    let conflict = harness.execute(renew(Some(
        WorkProgress::new(5, NonZeroU64::new(100), None).unwrap(),
    )));

    assert_eq!(first, replayed);
    assert!(matches!(conflict, Err(ServiceError::MutationConflict)));
}

#[test]
fn a_mutation_identity_cannot_be_reused_for_another_operation() {
    let mut harness = Harness::new(1);
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(WorkAction::Renew(RenewLeaseRequest {
            lease: lease_identity(&assignment, "worker-a"),
            mutation_id: mutation(2),
            progress: None,
        }))
        .unwrap();

    let reused = harness.execute(complete(&assignment, "worker-a", 2, "{}"));

    assert!(matches!(reused, Err(ServiceError::MutationConflict)));
}

#[test]
fn lease_mutations_are_fenced_by_worker_unit_and_lease_identity() {
    let mut harness = Harness::new(2);
    let assignment = harness.claim("worker-a", 1).unwrap();

    let other_worker = harness.execute(complete(&assignment, "worker-b", 2, "{}"));
    let mut wrong_unit = assignment.clone();
    wrong_unit.unit_id = unit_id(1);
    let other_unit = harness.execute(complete(&wrong_unit, "worker-a", 3, "{}"));
    let mut wrong_lease = assignment.clone();
    wrong_lease.lease_id = cloudlease_queue::LeaseId::from_bytes([9; 16]);
    let other_lease = harness.execute(complete(&wrong_lease, "worker-a", 4, "{}"));

    assert!(matches!(other_worker, Err(ServiceError::LeaseMismatch)));
    assert!(matches!(other_unit, Err(ServiceError::LeaseMismatch)));
    assert!(matches!(other_lease, Err(ServiceError::LeaseMismatch)));
}

#[test]
fn completion_is_immutable_and_repeats_as_already_accepted() {
    let mut harness = Harness::new(1);
    let assignment = harness.claim("worker-a", 1).unwrap();

    let first = harness
        .execute(complete(&assignment, "worker-a", 2, "{}"))
        .unwrap();
    let repeated = harness
        .execute(complete(&assignment, "worker-a", 2, "{}"))
        .unwrap();
    let redelivered = harness
        .execute(complete(&assignment, "worker-a", 3, "{}"))
        .unwrap();
    let conflicting = harness.execute(complete(&assignment, "worker-a", 4, "{\"other\":1}"));

    assert!(matches!(first, WorkResult::Completed(outcome) if !outcome.already_accepted));
    assert!(matches!(repeated, WorkResult::Completed(outcome) if outcome.already_accepted));
    assert!(matches!(redelivered, WorkResult::Completed(outcome) if outcome.already_accepted));
    assert!(matches!(conflicting, Err(ServiceError::ResultConflict)));
    assert_eq!(harness.unit_state(0), WorkUnitState::Completed);
}

#[test]
fn a_retained_result_keeps_the_exact_bytes_the_worker_sent() {
    // whitespace and key order are part of the accepted digest identity
    let body = r#"{"z":1,  "a":[ 2 ]}"#;
    let result: WorkResultBody = serde_json::from_str(body).unwrap();
    let mut harness = Harness::with_request(units(1), |request| {
        request.result_policy = ResultPolicy::RetainJson {
            max_bytes: ResultSizeLimit::new(1024).unwrap(),
        };
    });
    let assignment = harness.claim("worker-a", 1).unwrap();

    harness
        .execute(WorkAction::Complete(CompleteLeaseRequest {
            lease: lease_identity(&assignment, "worker-a"),
            mutation_id: mutation(2),
            result_digest: result.digest().unwrap(),
            result: Some(result.clone()),
        }))
        .unwrap();

    let stored = harness.store.unit(&unit_id(0)).unwrap().unwrap();
    assert_eq!(stored.result.as_deref(), Some(body));
    assert_eq!(stored.result_digest, Some(result.digest().unwrap()));
}

#[test]
fn a_result_body_is_rejected_unless_the_policy_retains_it_and_it_matches() {
    let result: WorkResultBody = serde_json::from_str(r#"{"ok":true}"#).unwrap();
    let mut digest_only = Harness::new(1);
    let assignment = digest_only.claim("worker-a", 1).unwrap();

    let refused = digest_only.execute(WorkAction::Complete(CompleteLeaseRequest {
        lease: lease_identity(&assignment, "worker-a"),
        mutation_id: mutation(2),
        result_digest: result.digest().unwrap(),
        result: Some(result.clone()),
    }));

    let mut retaining = Harness::with_request(units(1), |request| {
        request.result_policy = ResultPolicy::RetainJson {
            max_bytes: ResultSizeLimit::new(1024).unwrap(),
        };
    });
    let assignment = retaining.claim("worker-a", 1).unwrap();
    let mismatched = retaining.execute(WorkAction::Complete(CompleteLeaseRequest {
        lease: lease_identity(&assignment, "worker-a"),
        mutation_id: mutation(2),
        result_digest: WorkPayloadDigest::digest("{}"),
        result: Some(result),
    }));

    assert!(matches!(refused, Err(ServiceError::ResultRejected(_))));
    assert!(matches!(mismatched, Err(ServiceError::ResultRejected(_))));
}

#[test]
fn failure_applies_the_retry_policy_by_category_and_attempt_budget() {
    let mut retryable = Harness::new(1);
    let assignment = retryable.claim("worker-a", 1).unwrap();
    let outcome = retryable
        .execute(fail(
            &assignment,
            "worker-a",
            2,
            WorkFailureCategory::HandlerFailed,
        ))
        .unwrap();
    assert!(
        matches!(outcome, WorkResult::Failed(outcome) if outcome.unit_state == WorkUnitState::Pending)
    );

    let mut terminal = Harness::new(1);
    let assignment = terminal.claim("worker-a", 1).unwrap();
    let outcome = terminal
        .execute(fail(
            &assignment,
            "worker-a",
            2,
            WorkFailureCategory::ApplicationRejected,
        ))
        .unwrap();

    assert!(
        matches!(outcome, WorkResult::Failed(outcome) if outcome.unit_state == WorkUnitState::Failed)
    );
    assert_eq!(terminal.queue_state(), QueueState::Failed);
}

#[test]
fn the_last_permitted_attempt_ends_the_unit() {
    let mut harness = Harness::with_request(units(1), |request| {
        request.retry_policy = RetryPolicy::new(1, true, true).unwrap();
    });
    let assignment = harness.claim("worker-a", 1).unwrap();

    let outcome = harness
        .execute(fail(
            &assignment,
            "worker-a",
            2,
            WorkFailureCategory::HandlerFailed,
        ))
        .unwrap();

    assert!(
        matches!(outcome, WorkResult::Failed(outcome) if outcome.unit_state == WorkUnitState::Failed)
    );
    assert_eq!(harness.queue_state(), QueueState::Failed);
}

#[test]
fn a_late_renewal_after_completion_keeps_the_accepted_result() {
    let mut harness = Harness::new(1);
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(complete(&assignment, "worker-a", 2, "{}"))
        .unwrap();

    // the queue is closed by now, so the renewal tells the worker to stop
    let renewed = harness
        .execute(WorkAction::Renew(RenewLeaseRequest {
            lease: lease_identity(&assignment, "worker-a"),
            mutation_id: mutation(3),
            progress: None,
        }))
        .unwrap();
    let redelivered = harness
        .execute(complete(&assignment, "worker-a", 4, "{}"))
        .unwrap();

    assert!(matches!(renewed, WorkResult::Renewed(outcome) if outcome.queue_cancelled));
    assert!(matches!(redelivered, WorkResult::Completed(outcome) if outcome.already_accepted));
    assert_eq!(harness.unit_state(0), WorkUnitState::Completed);
    assert_eq!(harness.queue_state(), QueueState::Completed);
}
