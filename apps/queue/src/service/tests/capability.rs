//! Capability handshake, credential admission, and its expiry

use super::{
    Harness, HeartbeatRequest, MemoryQueueStore, NOW, PayloadCapacity, ProtocolVersions,
    QueueAuthority, QueueService, QueueStore, RegisterWorkerRequest, RenewLeaseRequest,
    ResultCapacity, ResultPolicy, ResultSizeLimit, ResumeSupport, ServiceError, WorkAction,
    WorkHandshakeRequest, WorkProtocolVersion, WorkResult, WorkerCredential, capabilities,
    complete, lease_identity, legacy_harness, mutation, queue_id, required_capability, units,
    worker,
};

#[test]
fn an_object_holding_no_queue_refuses_a_credential_like_any_other() {
    let mut store = MemoryQueueStore::new();

    let verified = QueueService::new(&mut store, NOW)
        .verify_worker_credential(&WorkerCredential::generate().unwrap());

    // reporting the missing queue instead would tell an unauthenticated caller
    // which queue identities exist
    assert!(matches!(verified, Ok(false)));
}

#[test]
fn a_bound_queue_requires_durable_admission_before_register_and_claim() {
    let required = required_capability();
    let mut harness = Harness::with_request(units(1), |request| {
        request.required_capability = Some(required.clone());
    });
    let register = WorkAction::Register(RegisterWorkerRequest {
        queue_id: queue_id(),
        worker_id: worker("worker-a"),
        mutation_id: mutation(1),
    });

    assert!(matches!(
        harness.execute(register.clone()),
        Err(ServiceError::Forbidden)
    ));

    let credential_hash = harness.queue().external_credential_hash().unwrap();
    let accepted = harness
        .service()
        .handshake(
            &WorkHandshakeRequest::new(queue_id(), worker("worker-a"), capabilities()),
            credential_hash,
        )
        .unwrap();
    assert!(accepted.capability_bound);
    assert_eq!(accepted.capability_digest, required.capability_digest);

    // a new service value models a Durable Object instance reconstructed after
    // eviction; admission is in the store rather than instance memory
    harness.execute(register).unwrap();
    assert!(harness.claim("worker-a", 2).is_some());
}

#[test]
fn a_failed_handshake_revokes_an_earlier_admission() {
    let required = required_capability();
    let mut harness = Harness::with_request(units(1), |request| {
        request.required_capability = Some(required);
    });
    let credential_hash = harness.queue().external_credential_hash().unwrap();
    let request = WorkHandshakeRequest::new(queue_id(), worker("worker-a"), capabilities());
    harness
        .service()
        .handshake(&request, credential_hash)
        .unwrap();

    let mut changed = capabilities();
    changed.resume = ResumeSupport::Checkpoint;
    let rejected = harness.service().handshake(
        &WorkHandshakeRequest::new(queue_id(), worker("worker-a"), changed),
        credential_hash,
    );
    assert!(matches!(rejected, Err(ServiceError::Capability(_))));

    let register = WorkAction::Register(RegisterWorkerRequest {
        queue_id: queue_id(),
        worker_id: worker("worker-a"),
        mutation_id: mutation(1),
    });
    assert!(matches!(
        harness.execute(register),
        Err(ServiceError::Forbidden)
    ));
}

#[test]
fn authenticated_activity_refreshes_a_live_admission_until_it_lapses() {
    let mut harness = Harness::with_request(units(1), |request| {
        request.required_capability = Some(required_capability());
    });
    let credential_hash = harness.queue().external_credential_hash().unwrap();
    harness
        .service()
        .handshake(
            &WorkHandshakeRequest::new(queue_id(), worker("worker-a"), capabilities()),
            credential_hash,
        )
        .unwrap();

    harness
        .at(NOW + 100)
        .execute(WorkAction::Heartbeat(HeartbeatRequest {
            queue_id: queue_id(),
            worker_id: worker("worker-a"),
            mutation_id: mutation(1),
        }))
        .unwrap();
    harness
        .at(NOW + 219)
        .execute(WorkAction::Register(RegisterWorkerRequest {
            queue_id: queue_id(),
            worker_id: worker("worker-a"),
            mutation_id: mutation(2),
        }))
        .unwrap();

    let lapsed = harness
        .at(NOW + 340)
        .execute(WorkAction::Register(RegisterWorkerRequest {
            queue_id: queue_id(),
            worker_id: worker("worker-a"),
            mutation_id: mutation(3),
        }));
    assert!(matches!(lapsed, Err(ServiceError::Forbidden)));
}

#[test]
fn credential_generation_changes_invalidate_admission() {
    let mut harness = Harness::with_request(units(1), |request| {
        request.required_capability = Some(required_capability());
    });
    let credential_hash = harness.queue().external_credential_hash().unwrap();
    harness
        .service()
        .handshake(
            &WorkHandshakeRequest::new(queue_id(), worker("worker-a"), capabilities()),
            credential_hash,
        )
        .unwrap();

    let changed_hash = WorkerCredential::generate().unwrap().hash();
    let register = WorkAction::Register(RegisterWorkerRequest {
        queue_id: queue_id(),
        worker_id: worker("worker-a"),
        mutation_id: mutation(1),
    });
    let rejected = harness
        .service()
        .execute(register.clone(), QueueAuthority::Worker(changed_hash));
    assert!(matches!(rejected, Err(ServiceError::Forbidden)));

    let revoked = harness
        .service()
        .execute(register, QueueAuthority::Worker(credential_hash));
    assert!(matches!(revoked, Err(ServiceError::Forbidden)));
}

#[test]
fn admission_expiry_participates_in_alarm_reaping() {
    let mut harness = Harness::with_request(units(1), |request| {
        request.required_capability = Some(required_capability());
    });
    let credential_hash = harness.queue().external_credential_hash().unwrap();
    harness
        .service()
        .handshake(
            &WorkHandshakeRequest::new(queue_id(), worker("worker-a"), capabilities()),
            credential_hash,
        )
        .unwrap();

    assert_eq!(harness.service().alarm_target().unwrap(), Some(NOW + 120));
    harness.at(NOW + 121).service().reap_expired().unwrap();
    assert!(
        harness
            .store
            .worker_admission(&worker("worker-a"))
            .unwrap()
            .is_none()
    );
    assert_eq!(harness.service().alarm_target().unwrap(), Some(NOW + 3_600));
}

#[test]
fn an_unbound_queue_negotiates_without_creating_admission() {
    let mut harness = Harness::new(1);
    let credential_hash = harness.queue().external_credential_hash().unwrap();
    let accepted = harness
        .service()
        .handshake(
            &WorkHandshakeRequest::new(queue_id(), worker("worker-a"), capabilities()),
            credential_hash,
        )
        .unwrap();

    assert!(!accepted.capability_bound);
    assert!(
        harness
            .store
            .worker_admission(&worker("worker-a"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn handshake_rejects_a_version_mismatch_against_the_durable_queue_contract() {
    let mut harness = Harness::new(1);
    let credential_hash = harness.queue().external_credential_hash().unwrap();
    let request = WorkHandshakeRequest::for_version(
        WorkProtocolVersion::LegacyV2,
        queue_id(),
        worker("worker-a"),
        capabilities(),
    );

    let rejected = harness.service().handshake(&request, credential_hash);

    assert!(matches!(
        rejected,
        Err(ServiceError::ProtocolVersionMismatch {
            expected: WorkProtocolVersion::V3,
            actual: WorkProtocolVersion::LegacyV2,
        })
    ));
}

#[test]
fn a_legacy_v2_queue_runs_handshake_register_claim_renew_and_complete() {
    let mut harness = legacy_harness(1);
    let mut v2_capabilities = capabilities();
    v2_capabilities.protocol_versions = ProtocolVersions::new(vec![2]).unwrap();
    let credential_hash = harness.queue().external_credential_hash().unwrap();
    let accepted = harness
        .service()
        .handshake(
            &WorkHandshakeRequest::for_version(
                WorkProtocolVersion::LegacyV2,
                queue_id(),
                worker("worker-a"),
                v2_capabilities,
            ),
            credential_hash,
        )
        .unwrap();
    assert_eq!(accepted.protocol_version, 2);

    harness
        .execute(WorkAction::Register(RegisterWorkerRequest {
            queue_id: queue_id(),
            worker_id: worker("worker-a"),
            mutation_id: mutation(1),
        }))
        .unwrap();
    let assignment = harness.claim("worker-a", 2).unwrap();
    assert!(assignment.artifact_access.is_disabled());

    let renewed = harness
        .at(NOW + 10)
        .execute(WorkAction::Renew(RenewLeaseRequest {
            lease: lease_identity(&assignment, "worker-a"),
            mutation_id: mutation(3),
            progress: None,
        }));
    assert!(matches!(renewed, Ok(WorkResult::Renewed(_))));

    let completed = harness
        .at(NOW + 11)
        .execute(complete(&assignment, "worker-a", 4, "legacy-v2"));
    assert!(matches!(completed, Ok(WorkResult::Completed(_))));
}

#[test]
fn handshake_checks_queue_capacities() {
    let mut harness = Harness::new(1);
    let credential_hash = harness.queue().external_credential_hash().unwrap();
    let mut too_small = capabilities();
    too_small.max_payload_bytes = PayloadCapacity::new(1).unwrap();

    let rejected = harness.service().handshake(
        &WorkHandshakeRequest::new(queue_id(), worker("worker-a"), too_small),
        credential_hash,
    );
    assert!(matches!(rejected, Err(ServiceError::Capability(_))));

    let mut retaining = Harness::with_request(units(1), |request| {
        request.result_policy = ResultPolicy::RetainJson {
            max_bytes: ResultSizeLimit::new(64 * 1024).unwrap(),
        };
    });
    let credential_hash = retaining.queue().external_credential_hash().unwrap();
    let mut too_small = capabilities();
    too_small.max_result_bytes = ResultCapacity::new(1).unwrap();

    let rejected = retaining.service().handshake(
        &WorkHandshakeRequest::new(queue_id(), worker("worker-a"), too_small),
        credential_hash,
    );
    assert!(matches!(rejected, Err(ServiceError::Capability(_))));
}
