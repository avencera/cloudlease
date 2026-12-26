//! Queue initialization, managed bootstrap, and uninitialized-object reads

use super::{
    BootstrapClaims, BootstrapId, ClaimWorkRequest, Harness, LaunchId, MAX_SAFE_COUNT,
    ManagedPoolId, MemoryQueueStore, NOW, ProfileDigest, QueueAuthority, QueueInitialization,
    QueueReservation, QueueService, QueueStore, QueueWorkerSource, RegisterWorkerRequest,
    RenewLeaseRequest, RetryPolicy, ServiceError, Sha256Digest, WorkAction, WorkProgress,
    WorkResult, WorkUnitSpec, WorkUnitState, WorkerCredential, assignment, complete, initialize,
    lease_identity, legacy_request, mutation, queue_id, queue_request, seed_legacy_queue,
    set_max_active_leases, unit_id, units, units_without_progress, worker,
};
use serde_json::json;
use std::num::NonZeroU64;

use crate::wire::{ManagedClaimsCloseReasonWire, ManagedWorkerActivity};

#[test]
fn managed_queue_bootstrap_is_one_time_and_binds_one_worker_identity() {
    let units = units(1);
    let request = queue_request(&units);
    let pool_id = ManagedPoolId::new();
    let credential = WorkerCredential::generate().unwrap();
    let claims = BootstrapClaims {
        queue_id: queue_id(),
        pool_id: pool_id.clone(),
        worker_id: worker("managed-0"),
        launch_id: LaunchId::new(),
        profile_digest: ProfileDigest::from_digest("1".repeat(64).parse::<Sha256Digest>().unwrap()),
        expires_at_unix_seconds: NOW + 60,
        bootstrap_id: BootstrapId::new().unwrap(),
    };
    let mut store = MemoryQueueStore::new();
    let mut service = QueueService::new(&mut store, NOW);
    service
        .initialize(&QueueInitialization {
            request,
            units,
            worker_source: QueueWorkerSource::Managed {
                pool_id,
                reuse: cloudlease_queue::ManagedReusePolicy::SingleLease,
            },
        })
        .unwrap();
    service.register_managed_worker(&claims).unwrap();
    service
        .consume_managed_bootstrap(&claims, &credential)
        .unwrap();

    assert!(
        service
            .consume_managed_bootstrap(&claims, &credential)
            .is_err()
    );
    let (credential_hash, worker_id) = service
        .managed_worker_for_credential(&credential)
        .unwrap()
        .unwrap();
    let wrong_identity = WorkAction::Register(RegisterWorkerRequest {
        queue_id: queue_id(),
        worker_id: worker("managed-1"),
        mutation_id: mutation(90),
    });
    assert!(matches!(
        service.execute(
            wrong_identity,
            QueueAuthority::ManagedWorker {
                credential_hash,
                worker_id
            }
        ),
        Err(ServiceError::Unauthorized)
    ));

    service
        .mark_managed_lease_finished(&claims.worker_id)
        .unwrap();
    assert!(matches!(
        service.claim(&claims.worker_id, &mutation(91)),
        Ok(WorkResult::Claimed(cloudlease_queue::ClaimOutcome {
            assignment: None,
            ..
        }))
    ));
    service
        .revoke_managed_worker(&claims.worker_id, &claims.launch_id)
        .unwrap();
    assert!(
        service
            .managed_worker_for_credential(&credential)
            .unwrap()
            .is_none()
    );
}

#[test]
fn managed_idle_reconciliation_closes_claims_at_five_minutes_but_not_during_a_lease() {
    let manifest = units(2);
    let pool_id = ManagedPoolId::new();
    let credential = WorkerCredential::generate().unwrap();
    let claims = BootstrapClaims {
        queue_id: queue_id(),
        pool_id: pool_id.clone(),
        worker_id: worker("managed-idle"),
        launch_id: LaunchId::new(),
        profile_digest: ProfileDigest::from_digest("2".repeat(64).parse::<Sha256Digest>().unwrap()),
        expires_at_unix_seconds: NOW + 600,
        bootstrap_id: BootstrapId::new().unwrap(),
    };
    let mut store = MemoryQueueStore::new();
    QueueService::new(&mut store, NOW)
        .initialize(&QueueInitialization {
            request: queue_request(&manifest),
            units: manifest,
            worker_source: QueueWorkerSource::Managed {
                pool_id: pool_id.clone(),
                reuse: cloudlease_queue::ManagedReusePolicy::QueueLifetime,
            },
        })
        .unwrap();
    QueueService::new(&mut store, NOW)
        .register_managed_worker(&claims)
        .unwrap();
    QueueService::new(&mut store, NOW)
        .consume_managed_bootstrap(&claims, &credential)
        .unwrap();

    let before = QueueService::new(&mut store, NOW + 299)
        .reconcile_managed_pool(&pool_id, true)
        .unwrap();
    assert!(matches!(
        before.workers[0].activity,
        ManagedWorkerActivity::Idle {
            since_unix_seconds: NOW,
            had_lease: false,
        }
    ));

    let credential_hash = credential.hash();
    let authority = QueueAuthority::ManagedWorker {
        credential_hash,
        worker_id: claims.worker_id.clone(),
    };
    QueueService::new(&mut store, NOW + 299)
        .execute(
            WorkAction::Register(RegisterWorkerRequest {
                queue_id: queue_id(),
                worker_id: claims.worker_id.clone(),
                mutation_id: mutation(80),
            }),
            authority.clone(),
        )
        .unwrap();
    let claim = QueueService::new(&mut store, NOW + 299)
        .execute(
            WorkAction::Claim(ClaimWorkRequest {
                queue_id: queue_id(),
                worker_id: claims.worker_id.clone(),
                mutation_id: mutation(81),
            }),
            authority.clone(),
        )
        .unwrap();
    assert!(matches!(
        &claim,
        WorkResult::Claimed(cloudlease_queue::ClaimOutcome {
            assignment: Some(_),
            ..
        })
    ));
    let leased = QueueService::new(&mut store, NOW + 300)
        .reconcile_managed_pool(&pool_id, true)
        .unwrap();
    assert!(matches!(
        leased.workers[0].activity,
        ManagedWorkerActivity::Leased
    ));
    let assignment = assignment(claim).unwrap();
    QueueService::new(&mut store, NOW + 301)
        .execute(complete(&assignment, "managed-idle", 83, "{}"), authority)
        .unwrap();
    let after_lease = QueueService::new(&mut store, NOW + 600)
        .reconcile_managed_pool(&pool_id, true)
        .unwrap();
    assert!(matches!(
        after_lease.workers[0].activity,
        ManagedWorkerActivity::Idle {
            since_unix_seconds,
            had_lease: true,
        } if since_unix_seconds == NOW + 301
    ));
    let after_lease_timeout = QueueService::new(&mut store, NOW + 601)
        .reconcile_managed_pool(&pool_id, true)
        .unwrap();
    assert!(matches!(
        after_lease_timeout.workers[0].activity,
        ManagedWorkerActivity::ClaimsClosed {
            reason: ManagedClaimsCloseReasonWire::IdleTimeout,
            had_lease: true,
            ..
        }
    ));

    let mut fresh_store = MemoryQueueStore::new();
    let fresh_manifest = units(1);
    QueueService::new(&mut fresh_store, NOW)
        .initialize(&QueueInitialization {
            request: queue_request(&fresh_manifest),
            units: fresh_manifest,
            worker_source: QueueWorkerSource::Managed {
                pool_id: pool_id.clone(),
                reuse: cloudlease_queue::ManagedReusePolicy::QueueLifetime,
            },
        })
        .unwrap();
    QueueService::new(&mut fresh_store, NOW)
        .register_managed_worker(&claims)
        .unwrap();
    QueueService::new(&mut fresh_store, NOW)
        .consume_managed_bootstrap(&claims, &credential)
        .unwrap();
    let service_exempt = QueueService::new(&mut fresh_store, NOW + 300)
        .reconcile_managed_pool(&pool_id, false)
        .unwrap();
    assert!(matches!(
        service_exempt.workers[0].activity,
        ManagedWorkerActivity::Idle { .. }
    ));
    let closed = QueueService::new(&mut fresh_store, NOW + 301)
        .reconcile_managed_pool(&pool_id, true)
        .unwrap();
    assert!(matches!(
        closed.workers[0].activity,
        ManagedWorkerActivity::ClaimsClosed {
            reason: ManagedClaimsCloseReasonWire::IdleTimeout,
            closed_at_unix_seconds,
            had_lease: false,
        } if closed_at_unix_seconds == NOW + 301
    ));
    assert!(matches!(
        QueueService::new(&mut fresh_store, NOW + 302).claim(&claims.worker_id, &mutation(82)),
        Ok(WorkResult::Claimed(cloudlease_queue::ClaimOutcome {
            assignment: None,
            ..
        }))
    ));
}

#[test]
fn initialization_is_idempotent_and_binds_the_credential_verifier() {
    let units = units(2);
    let request = queue_request(&units);
    let credential = WorkerCredential::generate().unwrap();
    let mut store = MemoryQueueStore::new();
    let initialization = QueueInitialization {
        request: request.clone(),
        units: units.clone(),
        worker_source: QueueWorkerSource::External(credential.hash()),
    };

    let created = QueueService::new(&mut store, NOW)
        .initialize(&initialization)
        .unwrap();
    QueueService::new(&mut store, NOW + 1)
        .execute(set_max_active_leases(10, 4), QueueAuthority::Operator)
        .unwrap();
    let repeated = QueueService::new(&mut store, NOW)
        .initialize(&initialization)
        .unwrap();

    assert_eq!(created, QueueReservation::Created);
    assert_eq!(repeated, QueueReservation::Existing);
    assert_eq!(
        store
            .queue()
            .unwrap()
            .unwrap()
            .controls
            .max_active_leases
            .get(),
        4
    );
    assert!(
        QueueService::new(&mut store, NOW)
            .verify_worker_credential(&credential)
            .unwrap()
    );
    assert!(
        !QueueService::new(&mut store, NOW)
            .verify_worker_credential(&WorkerCredential::generate().unwrap())
            .unwrap()
    );
}

#[test]
fn identical_legacy_v2_creation_replays_from_migrated_rows() {
    let units = units_without_progress(1);
    let request = legacy_request(&units);
    let worker_source = QueueWorkerSource::External(WorkerCredential::generate().unwrap().hash());
    let mut store = MemoryQueueStore::new();
    seed_legacy_queue(&mut store, &request, &units, &worker_source);

    let repeated = QueueService::new(&mut store, NOW).initialize(&QueueInitialization {
        request,
        units,
        worker_source,
    });

    assert!(matches!(repeated, Ok(QueueReservation::Existing)));
    assert_eq!(
        store.queue().unwrap().unwrap().policy.protocol,
        cloudlease_queue::QueueProtocol::legacy_v2()
    );
    assert!(
        store
            .unit(&unit_id(0))
            .unwrap()
            .unwrap()
            .artifact_access_specs
            .is_empty()
    );
}

#[test]
fn a_new_v2_queue_is_rejected_before_any_rows_are_written() {
    let units = units_without_progress(1);
    let request = legacy_request(&units);
    let worker_source = QueueWorkerSource::External(WorkerCredential::generate().unwrap().hash());
    let mut store = MemoryQueueStore::new();

    let rejected = QueueService::new(&mut store, NOW).initialize(&QueueInitialization {
        request,
        units,
        worker_source,
    });

    assert!(matches!(
        rejected,
        Err(ServiceError::InvalidRequest(
            "new queues require work protocol version 3"
        ))
    ));
    assert!(store.queue().unwrap().is_none());
    assert!(store.units().unwrap().is_empty());
}

#[test]
fn initialization_rejects_a_different_definition_for_the_same_queue() {
    let units = units(2);
    let credential = WorkerCredential::generate().unwrap();
    let mut store = MemoryQueueStore::new();
    QueueService::new(&mut store, NOW)
        .initialize(&QueueInitialization {
            request: queue_request(&units),
            units: units.clone(),
            worker_source: QueueWorkerSource::External(credential.hash()),
        })
        .unwrap();

    let mut changed = queue_request(&units);
    changed.retry_policy = RetryPolicy::new(9, true, true).unwrap();
    let conflict = QueueService::new(&mut store, NOW).initialize(&QueueInitialization {
        request: changed,
        units: units.clone(),
        worker_source: QueueWorkerSource::External(credential.hash()),
    });
    let rotated = QueueService::new(&mut store, NOW).initialize(&QueueInitialization {
        request: queue_request(&units),
        units,
        worker_source: QueueWorkerSource::External(WorkerCredential::generate().unwrap().hash()),
    });

    assert!(matches!(conflict, Err(ServiceError::QueueConflict)));
    assert!(matches!(rotated, Err(ServiceError::QueueConflict)));
}

#[test]
fn an_identical_creation_replays_after_its_deadline_elapsed() {
    let manifest = units(1);
    let credential = WorkerCredential::generate().unwrap();
    let mut store = MemoryQueueStore::new();
    let initialization = QueueInitialization {
        request: queue_request(&manifest),
        units: manifest,
        worker_source: QueueWorkerSource::External(credential.hash()),
    };

    let created = QueueService::new(&mut store, NOW)
        .initialize(&initialization)
        .unwrap();
    // rejecting the retry as invalid would leave an alarm that a failed first
    // attempt never armed with no way left to heal it
    let repeated = QueueService::new(&mut store, NOW + 3_601).initialize(&initialization);
    let changed = QueueService::new(&mut store, NOW + 3_601).initialize(&QueueInitialization {
        request: queue_request(&units(1)),
        units: units(1),
        worker_source: QueueWorkerSource::External(WorkerCredential::generate().unwrap().hash()),
    });

    assert_eq!(created, QueueReservation::Created);
    assert!(matches!(repeated, Ok(QueueReservation::Existing)));
    // identity still decides the answer, so a rotated credential conflicts
    // rather than reporting the elapsed deadline
    assert!(matches!(changed, Err(ServiceError::QueueConflict)));
}

#[test]
fn initialization_rejects_a_deadline_outside_its_usable_window() {
    let elapsed = initialize(units(1), |request| {
        request.deadline_unix_seconds = NOW - 1;
    });
    // a deadline this far out is milliseconds submitted as seconds, which would
    // disable deadline enforcement for the life of the queue
    let unreachable = initialize(units(1), |request| {
        request.deadline_unix_seconds = NOW + 200 * 365 * 24 * 60 * 60;
    });

    assert!(matches!(elapsed, Err(ServiceError::InvalidRequest(_))));
    assert!(matches!(unreachable, Err(ServiceError::InvalidRequest(_))));
}

#[test]
fn a_count_beyond_the_safe_integer_range_is_a_caller_error() {
    // the store cannot round-trip either count through a JavaScript number, so
    // both have to be refused as bad requests rather than as unusable state
    let oversized = initialize(
        vec![
            WorkUnitSpec::new(
                unit_id(0),
                0,
                json!({ "n": 0 }),
                NonZeroU64::new(MAX_SAFE_COUNT + 1),
            )
            .unwrap(),
        ],
        |_| {},
    );

    let mut harness = Harness::with_request(units_without_progress(1), |request| {
        request.progress_unit = None;
    });
    let assignment = harness.claim("worker-a", 1).unwrap();
    let renewed = harness.execute(WorkAction::Renew(RenewLeaseRequest {
        lease: lease_identity(&assignment, "worker-a"),
        mutation_id: mutation(2),
        progress: Some(WorkProgress::new(MAX_SAFE_COUNT + 1, None, None).unwrap()),
    }));

    assert!(matches!(oversized, Err(ServiceError::InvalidRequest(_))));
    assert!(matches!(renewed, Err(ServiceError::InvalidRequest(_))));
}

#[test]
fn actions_against_an_uninitialized_object_report_a_missing_queue() {
    let mut store = MemoryQueueStore::new();

    let credential_hash = WorkerCredential::generate().unwrap().hash();
    let outcome = QueueService::new(&mut store, NOW).execute(
        WorkAction::Claim(ClaimWorkRequest {
            queue_id: queue_id(),
            worker_id: worker("worker-a"),
            mutation_id: mutation(1),
        }),
        QueueAuthority::Worker(credential_hash),
    );

    assert!(matches!(outcome, Err(ServiceError::QueueNotFound)));
    assert_eq!(
        QueueService::new(&mut store, NOW).alarm_target().unwrap(),
        None
    );
    assert!(matches!(
        QueueService::new(&mut store, NOW).queue_summary(),
        Err(ServiceError::QueueNotFound)
    ));
    assert!(matches!(
        QueueService::new(&mut store, NOW).worker_summaries(),
        Err(ServiceError::QueueNotFound)
    ));
}

#[test]
fn every_read_of_an_uninitialized_object_answers_as_empty_state() {
    // the SQLite store creates its schema only on the admin-authenticated init
    // path, so each of these has to answer without touching durable storage
    let store = MemoryQueueStore::new();

    assert!(store.queue().unwrap().is_none());
    assert!(store.unit(&unit_id(0)).unwrap().is_none());
    assert!(store.units().unwrap().is_empty());
    assert!(store.unit_stats().unwrap().is_empty());
    assert!(
        store
            .units_in_state(WorkUnitState::Pending)
            .unwrap()
            .is_empty()
    );
    assert!(store.next_claimable_unit().unwrap().is_none());
    assert!(
        store
            .lease(cloudlease_queue::LeaseId::from_bytes([0; 16]))
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .lease_by_claim(&worker("worker-a"), &mutation(1))
            .unwrap()
            .is_none()
    );
    assert!(store.active_leases().unwrap().is_empty());
    assert_eq!(store.active_lease_count().unwrap(), 0);
    assert!(store.expired_active_leases(NOW).unwrap().is_empty());
    assert!(store.earliest_active_lease_expiry().unwrap().is_none());
    assert!(store.mutation(&mutation(1)).unwrap().is_none());
    assert!(store.worker(&worker("worker-a")).unwrap().is_none());
    assert!(store.workers().unwrap().is_empty());
    assert!(store.unit_events(&unit_id(0), 0, 10).unwrap().is_empty());
}
