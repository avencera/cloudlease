//! Operator reads and interventions: requeue, inspection, and summaries

use super::{
    CompleteLeaseRequest, FailLeaseRequest, Harness, HeartbeatRequest, LEASE_SECONDS,
    MAX_SAFE_COUNT, NOW, QueueClaimMode, QueueState, QueueStore, RenewLeaseRequest,
    RequeueWorkUnitsRequest, ResultPolicy, ResultSizeLimit, RetryPolicy, ServiceError,
    UnitInspectionRequest, UnitResultsRequest, UnitSummariesRequest, WorkAction, WorkAssignment,
    WorkFailureCategory, WorkFailureReason, WorkPayloadDigest, WorkProgress, WorkRate, WorkResult,
    WorkResultBody, WorkUnitId, WorkUnitState, WorkUnitSummaryStatus, WorkerState, complete, fail,
    lease_identity, mutation, queue_id, set_max_active_leases, set_queue_claim_mode, unit_id,
    units, worker,
};
use super::{ManagedPoolId, QueueWorkerSource};
use cloudlease_queue::{CancelQueueRequest, RequeueClosedReason, RequeueEligibility};
use std::num::NonZeroU64;

#[test]
fn requeue_returns_terminal_failures_and_reopens_the_queue() {
    let mut harness = Harness::new(1);
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(fail(
            &assignment,
            "worker-a",
            2,
            WorkFailureCategory::ApplicationRejected,
        ))
        .unwrap();
    assert_eq!(harness.queue_state(), QueueState::Failed);
    // a failed external queue can still reopen, so the dashboard offers requeue
    assert_eq!(harness.requeue_eligibility(), RequeueEligibility::Open);

    let requeue = WorkAction::Requeue(RequeueWorkUnitsRequest {
        queue_id: queue_id(),
        mutation_id: mutation(3),
        unit_ids: vec![unit_id(0)],
    });
    let first = harness.execute(requeue.clone()).unwrap();
    let replayed = harness.execute(requeue).unwrap();

    assert!(matches!(&first, WorkResult::Requeued(outcome) if outcome.requeued_units == 1));
    assert_eq!(first, replayed);
    assert_eq!(harness.unit_state(0), WorkUnitState::Pending);
    assert_eq!(harness.queue_state(), QueueState::Active);
}

#[test]
fn requeue_refuses_units_that_are_not_terminal_failures() {
    let mut harness = Harness::new(2);
    harness.claim("worker-a", 1).unwrap();

    let leased = harness.execute(WorkAction::Requeue(RequeueWorkUnitsRequest {
        queue_id: queue_id(),
        mutation_id: mutation(2),
        unit_ids: vec![unit_id(0)],
    }));
    let unknown = harness.execute(WorkAction::Requeue(RequeueWorkUnitsRequest {
        queue_id: queue_id(),
        mutation_id: mutation(3),
        unit_ids: vec![WorkUnitId::new("absent").unwrap()],
    }));
    let repeated = harness.execute(WorkAction::Requeue(RequeueWorkUnitsRequest {
        queue_id: queue_id(),
        mutation_id: mutation(4),
        unit_ids: vec![unit_id(1), unit_id(1)],
    }));

    assert!(matches!(leased, Err(ServiceError::UnitNotRequeueable)));
    assert!(matches!(unknown, Err(ServiceError::UnknownUnit)));
    assert!(matches!(repeated, Err(ServiceError::InvalidRequest(_))));
}

#[test]
fn unit_inspection_pages_the_append_only_event_history() {
    let mut harness = Harness::new(2);
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(complete(&assignment, "worker-a", 2, "{}"))
        .unwrap();

    let inspect = |harness: &mut Harness, after, limit| {
        harness
            .service()
            .inspect_unit(&UnitInspectionRequest {
                queue_id: queue_id(),
                unit_id: unit_id(0),
                after_event_sequence: after,
                event_limit: limit,
            })
            .unwrap()
    };

    let first = inspect(&mut harness, 0, 2);
    let next = inspect(&mut harness, first.next_event_sequence, 10);

    assert_eq!(
        first
            .events
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>(),
        ["created", "assigned"]
    );
    assert_eq!(
        next.events
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>(),
        ["completed"]
    );
    assert!(
        first.events[0].sequence < first.events[1].sequence,
        "sequences increase across the whole queue"
    );
    assert_eq!(next.state, WorkUnitState::Completed);
    assert!(next.result_digest.is_some());
}

#[test]
fn unit_inspection_preserves_the_exact_retained_result_bytes() {
    let body = r#"{ "z": 1, "a": [ true, false ] }"#;
    let mut harness = Harness::with_request(units(1), |request| {
        request.result_policy = ResultPolicy::RetainJson {
            max_bytes: ResultSizeLimit::new(1024).unwrap(),
        };
    });
    let assignment = harness.claim("worker-a", 1).unwrap();
    let retained: WorkResultBody = serde_json::from_str(body).unwrap();
    harness
        .execute(WorkAction::Complete(CompleteLeaseRequest {
            lease: lease_identity(&assignment, "worker-a"),
            mutation_id: mutation(2),
            result_digest: retained.digest().unwrap(),
            result: Some(retained),
        }))
        .unwrap();

    let inspection = harness
        .service()
        .inspect_unit(&UnitInspectionRequest {
            queue_id: queue_id(),
            unit_id: unit_id(0),
            after_event_sequence: 0,
            event_limit: 10,
        })
        .unwrap();
    let result = inspection.result.as_ref().expect("result is retained");

    assert_eq!(result.raw_json(), body);
    assert_eq!(Some(result.digest().unwrap()), inspection.result_digest);

    let encoded = serde_json::to_string(&inspection).unwrap();
    assert!(encoded.contains(r#""result":{ "z": 1, "a": [ true, false ] }"#));
}

#[test]
fn completed_results_page_preserves_bodies_and_reports_digest_only_gaps() {
    let mut harness = Harness::with_request(units(3), |request| {
        request.result_policy = ResultPolicy::RetainJson {
            max_bytes: ResultSizeLimit::new(1024).unwrap(),
        };
    });
    let bodies = [Some(r#"{ "finding": 1 }"#), None, Some(r#"[ 3, 2, 1 ]"#)];
    for (ordinal, body) in bodies.into_iter().enumerate() {
        let assignment = harness
            .claim(&format!("worker-{ordinal}"), ordinal as u8 + 1)
            .unwrap();
        let result = body.map(|body| serde_json::from_str::<WorkResultBody>(body).unwrap());
        let digest = result.as_ref().map_or_else(
            || WorkPayloadDigest::digest("not-retained"),
            |body| body.digest().unwrap(),
        );
        harness
            .execute(WorkAction::Complete(CompleteLeaseRequest {
                lease: lease_identity(&assignment, &format!("worker-{ordinal}")),
                mutation_id: mutation(ordinal as u8 + 10),
                result_digest: digest,
                result,
            }))
            .unwrap();
    }

    let first = harness
        .service()
        .unit_results(&UnitResultsRequest {
            queue_id: queue_id(),
            after_ordinal: None,
            limit: 2,
        })
        .unwrap();
    assert_eq!(first.units.len(), 2);
    assert_eq!(first.next_after_ordinal, Some(1));
    assert_eq!(
        first.units[0].result.as_ref().unwrap().raw_json(),
        r#"{ "finding": 1 }"#
    );
    assert!(first.units[1].result.is_none());

    let next = harness
        .service()
        .unit_results(&UnitResultsRequest {
            queue_id: queue_id(),
            after_ordinal: first.next_after_ordinal,
            limit: 2,
        })
        .unwrap();
    assert_eq!(next.units.len(), 1);
    assert_eq!(next.next_after_ordinal, None);
    assert_eq!(
        next.units[0].result.as_ref().unwrap().raw_json(),
        r#"[ 3, 2, 1 ]"#
    );
}

#[test]
fn unit_inspection_rejects_an_out_of_range_event_page() {
    let mut harness = Harness::new(1);
    let inspect = |harness: &mut Harness, after, limit| {
        harness.service().inspect_unit(&UnitInspectionRequest {
            queue_id: queue_id(),
            unit_id: unit_id(0),
            after_event_sequence: after,
            event_limit: limit,
        })
    };

    let empty_page = inspect(&mut harness, 0, 0);
    // the store cannot bind this cursor through a JavaScript number, so without
    // the check it would answer as unusable state and retry forever
    let unsafe_cursor = inspect(&mut harness, MAX_SAFE_COUNT + 1, 10);

    assert!(matches!(empty_page, Err(ServiceError::InvalidRequest(_))));
    assert!(matches!(
        unsafe_cursor,
        Err(ServiceError::InvalidRequest(_))
    ));
}

#[test]
fn the_queue_summary_counts_states_and_estimates_from_fresh_rates_only() {
    let mut harness = Harness::new(3);
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(WorkAction::Renew(RenewLeaseRequest {
            lease: lease_identity(&assignment, "worker-a"),
            mutation_id: mutation(2),
            progress: Some(
                WorkProgress::new(10, NonZeroU64::new(100), Some(WorkRate::new(2.0).unwrap()))
                    .unwrap(),
            ),
        }))
        .unwrap();

    let summary = harness.service().queue_summary().unwrap();

    assert_eq!(summary.total_units, 3);
    assert_eq!(summary.leased_units, 1);
    assert_eq!(summary.pending_units, 2);
    assert_eq!(summary.attempt_count, 1);
    assert_eq!(summary.active_workers, 1);
    assert_eq!(
        summary.aggregate_rate.map(WorkRate::units_per_second),
        Some(2.0)
    );
    // 90 remaining in the leased unit plus 100 in each pending unit, at 2 per second
    assert_eq!(summary.eta_seconds, Some(145));

    let stale = harness
        .at(NOW + i64::from(LEASE_SECONDS) * 2 + 1)
        .service()
        .queue_summary()
        .unwrap();

    assert_eq!(stale.active_workers, 0);
    assert_eq!(stale.stale_workers, 1);
    assert_eq!(stale.aggregate_rate, None);
    assert_eq!(stale.eta_seconds, None);
}

#[test]
fn queue_overview_status_combines_summary_and_controls() {
    let mut harness = Harness::new(2);
    harness.execute(set_max_active_leases(1, 4)).unwrap();
    harness
        .execute(set_queue_claim_mode(2, QueueClaimMode::Paused))
        .unwrap();

    let status = harness.service().queue_overview_status().unwrap();

    assert_eq!(status.summary.queue_id, queue_id());
    assert_eq!(status.summary.total_units, 2);
    assert_eq!(status.max_active_leases.get(), 4);
    assert_eq!(status.claim_mode, QueueClaimMode::Paused);
}

#[test]
fn worker_summaries_report_freshness_and_the_lease_each_worker_holds() {
    let mut harness = Harness::new(2);
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(WorkAction::Heartbeat(HeartbeatRequest {
            queue_id: queue_id(),
            worker_id: worker("worker-b"),
            mutation_id: mutation(2),
        }))
        .unwrap();

    let summaries = harness.service().worker_summaries().unwrap();

    assert_eq!(summaries.len(), 2);
    assert_eq!(summaries[0].worker_id, worker("worker-a"));
    assert_eq!(summaries[0].state, WorkerState::Active);
    assert_eq!(summaries[0].active_lease_id, Some(assignment.lease_id));
    assert_eq!(summaries[1].worker_id, worker("worker-b"));
    assert_eq!(summaries[1].active_lease_id, None);
}

#[test]
fn unit_summaries_filter_and_page_state_specific_rows() {
    let mut harness = Harness::with_request(units(3), |request| {
        request.retry_policy = RetryPolicy::new(1, true, true).unwrap();
    });
    let failed = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(WorkAction::Fail(FailLeaseRequest {
            lease: lease_identity(&failed, "worker-a"),
            mutation_id: mutation(2),
            category: WorkFailureCategory::HandlerFailed,
            reason: WorkFailureReason::new("handler exited").unwrap(),
        }))
        .unwrap();
    let leased = harness.claim("worker-a", 3).unwrap();
    let first = harness
        .service()
        .unit_summaries(&UnitSummariesRequest {
            queue_id: queue_id(),
            states: Some(vec![WorkUnitState::Failed, WorkUnitState::Pending]),
            after_ordinal: None,
            limit: 1,
        })
        .unwrap();

    assert_eq!(first.units.len(), 1);
    assert_eq!(first.units[0].unit_id, failed.unit_id);
    assert!(matches!(
        &first.units[0].status,
        WorkUnitSummaryStatus::Failed { failure }
            if failure.category == WorkFailureCategory::HandlerFailed
    ));
    assert_eq!(first.next_after_ordinal, Some(0));

    let leased_page = harness
        .service()
        .unit_summaries(&UnitSummariesRequest {
            queue_id: queue_id(),
            states: Some(vec![WorkUnitState::Leased]),
            after_ordinal: None,
            limit: 10,
        })
        .unwrap();
    assert!(matches!(
        &leased_page.units[0].status,
        WorkUnitSummaryStatus::Leased { lease_id, .. } if *lease_id == leased.lease_id
    ));
}

#[test]
fn unit_summaries_reject_invalid_limits_filters_and_cursors() {
    let mut harness = Harness::new(1);
    let summarize = |harness: &mut Harness, states, after_ordinal, limit| {
        harness.service().unit_summaries(&UnitSummariesRequest {
            queue_id: queue_id(),
            states,
            after_ordinal,
            limit,
        })
    };

    assert!(summarize(&mut harness, None, None, 0).is_err());
    assert!(summarize(&mut harness, Some(Vec::new()), None, 10).is_err());
    assert!(
        summarize(
            &mut harness,
            Some(vec![WorkUnitState::Pending, WorkUnitState::Pending]),
            None,
            10
        )
        .is_err()
    );
    assert!(summarize(&mut harness, None, Some(MAX_SAFE_COUNT + 1), 10).is_err());
}

#[test]
fn requeue_refuses_a_terminal_managed_queue_whose_pool_has_stopped() {
    let mut harness = Harness::new(1);
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(fail(
            &assignment,
            "worker-a",
            2,
            WorkFailureCategory::ApplicationRejected,
        ))
        .unwrap();
    assert_eq!(harness.queue_state(), QueueState::Failed);
    // the same terminal queue, owned by a managed pool that drained when it failed
    let mut queue = harness.queue();
    queue.worker_source = QueueWorkerSource::Managed {
        pool_id: ManagedPoolId::new(),
        reuse: cloudlease_queue::ManagedReusePolicy::SingleLease,
    };
    harness.store.put_queue(&queue).unwrap();
    assert_eq!(
        harness.requeue_eligibility(),
        RequeueEligibility::Closed {
            reason: RequeueClosedReason::ManagedPoolDrained
        }
    );

    let outcome = harness.execute(WorkAction::Requeue(RequeueWorkUnitsRequest {
        queue_id: queue_id(),
        mutation_id: mutation(3),
        unit_ids: vec![unit_id(0)],
    }));

    assert!(matches!(outcome, Err(ServiceError::QueueClosed)));
    assert_eq!(harness.unit_state(0), WorkUnitState::Failed);
    assert_eq!(harness.queue_state(), QueueState::Failed);
}

#[test]
fn requeue_refuses_a_cancelled_queue_and_says_so_before_it_is_tried() {
    let mut harness = Harness::new(2);
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(fail(
            &assignment,
            "worker-a",
            2,
            WorkFailureCategory::ApplicationRejected,
        ))
        .unwrap();
    harness
        .execute(WorkAction::Cancel(CancelQueueRequest {
            queue_id: queue_id(),
            mutation_id: mutation(3),
        }))
        .unwrap();
    assert_eq!(
        harness.requeue_eligibility(),
        RequeueEligibility::Closed {
            reason: RequeueClosedReason::Cancelled
        }
    );

    let outcome = harness.execute(WorkAction::Requeue(RequeueWorkUnitsRequest {
        queue_id: queue_id(),
        mutation_id: mutation(4),
        unit_ids: vec![unit_id(0)],
    }));

    assert!(matches!(outcome, Err(ServiceError::QueueClosed)));
    assert_eq!(harness.unit_state(0), WorkUnitState::Failed);
}

#[test]
fn requeue_refuses_a_queue_whose_deadline_has_passed() {
    let mut harness = Harness::new(1);
    let assignment = harness.claim("worker-a", 1).unwrap();
    harness
        .execute(fail(
            &assignment,
            "worker-a",
            2,
            WorkFailureCategory::ApplicationRejected,
        ))
        .unwrap();
    assert_eq!(
        harness.at(NOW + 3_601).requeue_eligibility(),
        RequeueEligibility::Closed {
            reason: RequeueClosedReason::DeadlinePassed
        }
    );

    let outcome = harness
        .at(NOW + 3_601)
        .execute(WorkAction::Requeue(RequeueWorkUnitsRequest {
            queue_id: queue_id(),
            mutation_id: mutation(3),
            unit_ids: vec![unit_id(0)],
        }));

    assert!(matches!(outcome, Err(ServiceError::QueueClosed)));
    // reactivating the queue would let the next alarm fail the unit again and
    // overwrite the reason an operator is triaging
    let unit = harness.store.unit(&unit_id(0)).unwrap().unwrap();
    assert_eq!(unit.state, WorkUnitState::Failed);
    assert_eq!(
        unit.failure_category,
        Some(WorkFailureCategory::ApplicationRejected)
    );
}

#[test]
fn a_summary_survives_rates_that_overflow_or_divide_to_nothing() {
    let renew = |assignment: &WorkAssignment, name: &str, seed, rate| {
        WorkAction::Renew(RenewLeaseRequest {
            lease: lease_identity(assignment, name),
            mutation_id: mutation(seed),
            progress: Some(
                WorkProgress::new(0, NonZeroU64::new(100), Some(WorkRate::new(rate).unwrap()))
                    .unwrap(),
            ),
        })
    };

    let mut harness = Harness::new(2);
    let first = harness.claim("worker-a", 1).unwrap();
    let second = harness.claim("worker-b", 2).unwrap();
    harness
        .execute(renew(&first, "worker-a", 3, f64::MAX))
        .unwrap();
    harness
        .execute(renew(&second, "worker-b", 4, f64::MAX))
        .unwrap();

    let summary = harness.service().queue_summary().unwrap();

    assert_eq!(
        summary.aggregate_rate.map(WorkRate::units_per_second),
        Some(f64::MAX),
        "a sum that reaches infinity clamps instead of failing every status call"
    );

    // the smallest rate a caller can send divides the remaining work into an
    // estimate no f64 can hold, which is no estimate rather than a wrong one
    let mut tiny = Harness::new(1);
    let assignment = tiny.claim("worker-a", 1).unwrap();
    tiny.execute(renew(&assignment, "worker-a", 2, f64::from_bits(1)))
        .unwrap();

    assert_eq!(tiny.service().queue_summary().unwrap().eta_seconds, None);
}

#[test]
fn the_lean_queries_answer_exactly_what_the_full_rows_would() {
    let mut harness = Harness::new(3);
    let first = harness.claim("worker-a", 1).unwrap();
    let second = harness.claim("worker-b", 2).unwrap();
    harness
        .execute(complete(&first, "worker-a", 3, "{}"))
        .unwrap();
    harness
        .execute(fail(
            &second,
            "worker-b",
            4,
            WorkFailureCategory::ApplicationRejected,
        ))
        .unwrap();
    harness.claim("worker-c", 5).unwrap();

    let stats = harness.store.unit_stats().unwrap();
    assert_eq!(stats.len(), 3);
    for state in [
        WorkUnitState::Leased,
        WorkUnitState::Completed,
        WorkUnitState::Failed,
    ] {
        let group = stats.iter().find(|group| group.state == state).unwrap();
        assert_eq!(
            (group.count, group.attempt_count, group.reschedule_count),
            (1, 1, 0)
        );
    }
    assert_eq!(harness.store.remaining_progress().unwrap(), 100);
    assert_eq!(
        harness.store.active_lease_count().unwrap(),
        harness.store.active_leases().unwrap().len() as u64
    );
}

#[test]
fn a_worker_holding_several_leases_reports_the_latest_one() {
    let mut harness = Harness::new(2);
    let first = harness.claim("worker-a", 1).unwrap();
    let second = harness.at(NOW + 5).claim("worker-a", 2).unwrap();
    assert_ne!(first.lease_id, second.lease_id);

    let summaries = harness.service().worker_summaries().unwrap();

    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].active_lease_id, Some(second.lease_id));
    assert_eq!(summaries[0].active_unit_id, Some(unit_id(1)));
}
