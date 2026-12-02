use cloudlease_queue::{
    ActiveLeaseIdentity, ArtifactAccessOperation, ArtifactAccessSpecs, ArtifactAccessState,
    ArtifactAccessTerminalReason, ArtifactIssuerId, ArtifactLocation, LeaseDurationSeconds,
    QueueProtocol, ResolveArtifactAccessRequest, WorkUnitSpec,
};

use super::{Harness, NOW, ServiceError, mutation, unit_id, worker};
use crate::service::ArtifactAccessAuthorization;
use crate::service::artifact::ARTIFACT_ACCESS_MAX_SECONDS;
use crate::store::QueueStore;

fn spec(expires_at: i64) -> cloudlease_queue::ArtifactAccessSpec {
    cloudlease_queue::ArtifactAccessSpec::new(
        ArtifactLocation::new("s3://bucket/model.bin").unwrap(),
        ArtifactAccessOperation::Read,
        expires_at,
    )
    .unwrap()
}

fn artifact_harness() -> (Harness, cloudlease_queue::ArtifactAccessSpec) {
    let spec = spec(NOW + 1_000);
    let unit = WorkUnitSpec::new_with_artifact_access(
        unit_id(0),
        0,
        serde_json::json!({"model": "candidate"}),
        None,
        vec![spec.clone()],
    )
    .unwrap();
    let harness = Harness::with_request(vec![unit], |request| {
        request.protocol = QueueProtocol::v3_issuer(ArtifactIssuerId::new("issuer").unwrap());
    });
    (harness, spec)
}

fn resolve_request(
    assignment: &cloudlease_queue::WorkAssignment,
    spec: cloudlease_queue::ArtifactAccessSpec,
    mutation_seed: u8,
) -> ResolveArtifactAccessRequest {
    ResolveArtifactAccessRequest::new(
        ActiveLeaseIdentity {
            queue_id: assignment.queue_id.clone(),
            unit_id: assignment.unit_id.clone(),
            worker_id: worker("worker-a"),
            lease_id: assignment.lease_id,
        },
        spec,
        mutation(mutation_seed),
    )
}

#[test]
fn issuer_assignments_carry_ordered_unit_declarations() {
    let (mut harness, spec) = artifact_harness();
    let assignment = harness.claim("worker-a", 1).unwrap();
    assert_eq!(
        assignment.artifact_access,
        ArtifactAccessState::issuer(
            ArtifactIssuerId::new("issuer").unwrap(),
            ArtifactAccessSpecs::new(vec![spec]).unwrap(),
        )
        .unwrap()
    );
}

#[test]
fn authorization_checks_the_exact_active_lease_and_declaration() {
    let (mut harness, declared) = artifact_harness();
    let assignment = harness.claim("worker-a", 1).unwrap();
    let request = resolve_request(&assignment, declared.clone(), 2);
    let plan = harness
        .service()
        .authorize_artifact_access(&request)
        .unwrap();
    let ArtifactAccessAuthorization::Authorized(plan) = plan else {
        panic!("active declared lease must authorize");
    };
    assert_eq!(plan.issuer_id.as_str(), "issuer");
    assert_eq!(plan.spec, declared);
    assert_eq!(plan.expires_at_unix_seconds, NOW + 60);

    let wrong_spec = cloudlease_queue::ArtifactAccessSpec::new(
        ArtifactLocation::new("s3://bucket/other.bin").unwrap(),
        declared.operation(),
        declared.not_after_unix_seconds(),
    )
    .unwrap();
    let terminal = harness
        .service()
        .authorize_artifact_access(&resolve_request(&assignment, wrong_spec, 3))
        .unwrap();
    assert!(matches!(
        terminal,
        ArtifactAccessAuthorization::Terminal(outcome)
            if outcome.reason == ArtifactAccessTerminalReason::Undeclared
    ));
}

#[test]
fn authorization_replay_binds_the_mutation_to_request_content() {
    let (mut harness, declared) = artifact_harness();
    let assignment = harness.claim("worker-a", 1).unwrap();
    let request = resolve_request(&assignment, declared.clone(), 2);
    harness
        .service()
        .authorize_artifact_access(&request)
        .unwrap();

    let changed = cloudlease_queue::ArtifactAccessSpec::new(
        declared.location().clone(),
        declared.operation(),
        declared.not_after_unix_seconds() + 1,
    )
    .unwrap();
    let conflict = harness
        .service()
        .authorize_artifact_access(&resolve_request(&assignment, changed, 2));
    assert!(matches!(conflict, Err(ServiceError::MutationConflict)));
}

#[test]
fn identical_replay_reauthorizes_without_persisting_an_issuer_url() {
    let (mut harness, declared) = artifact_harness();
    let assignment = harness.claim("worker-a", 1).unwrap();
    let request = resolve_request(&assignment, declared, 2);

    let first = harness
        .service()
        .authorize_artifact_access(&request)
        .unwrap();
    let second = harness
        .service()
        .authorize_artifact_access(&request)
        .unwrap();

    assert!(matches!(
        (first, second),
        (
            ArtifactAccessAuthorization::Authorized(first),
            ArtifactAccessAuthorization::Authorized(second),
        ) if first.request_digest == second.request_digest
    ));
    assert_eq!(harness.store.mutation_count(), 1);
    let outcome = harness
        .store
        .mutation(&mutation(2))
        .unwrap()
        .unwrap()
        .outcome;
    assert_eq!(outcome, "authorized");
    assert!(!outcome.contains("https://"));
}

#[test]
fn expired_declarations_return_a_typed_terminal_outcome() {
    let declared = spec(NOW + 30);
    let unit = WorkUnitSpec::new_with_artifact_access(
        unit_id(0),
        0,
        serde_json::json!({"model": "candidate"}),
        None,
        vec![declared.clone()],
    )
    .unwrap();
    let mut harness = Harness::with_request(vec![unit], |request| {
        request.protocol = QueueProtocol::v3_issuer(ArtifactIssuerId::new("issuer").unwrap());
    });
    let assignment = harness.claim("worker-a", 1).unwrap();
    let request = resolve_request(&assignment, declared.clone(), 2);
    let terminal = harness
        .at(declared.not_after_unix_seconds())
        .service()
        .authorize_artifact_access(&request)
        .unwrap();
    assert!(matches!(
        terminal,
        ArtifactAccessAuthorization::Terminal(outcome)
            if outcome.reason == ArtifactAccessTerminalReason::DeadlineExceeded
    ));
}

#[test]
fn granted_expiry_is_the_earliest_of_issuer_cap_lease_spec_and_queue_deadline() {
    let spec_cap = spec(NOW + 3_600);
    let unit = WorkUnitSpec::new_with_artifact_access(
        unit_id(0),
        0,
        serde_json::json!({"model": "candidate"}),
        None,
        vec![spec_cap.clone()],
    )
    .unwrap();
    let mut harness = Harness::with_request(vec![unit], |request| {
        request.protocol = QueueProtocol::v3_issuer(ArtifactIssuerId::new("issuer").unwrap());
        request.lease_duration_seconds = LeaseDurationSeconds::new(3_600).unwrap();
        request.deadline_unix_seconds = NOW + 3_600;
    });
    let assignment = harness.claim("worker-a", 1).unwrap();
    let issuer_capped = harness
        .service()
        .authorize_artifact_access(&resolve_request(&assignment, spec_cap, 2))
        .unwrap();
    let ArtifactAccessAuthorization::Authorized(plan) = issuer_capped else {
        panic!("long-lived declaration must authorize");
    };
    assert_eq!(
        plan.expires_at_unix_seconds,
        NOW + ARTIFACT_ACCESS_MAX_SECONDS
    );

    let spec_deadline = spec(NOW + 30);
    let unit = WorkUnitSpec::new_with_artifact_access(
        unit_id(0),
        0,
        serde_json::json!({"model": "candidate"}),
        None,
        vec![spec_deadline.clone()],
    )
    .unwrap();
    let mut harness = Harness::with_request(vec![unit], |request| {
        request.protocol = QueueProtocol::v3_issuer(ArtifactIssuerId::new("issuer").unwrap());
    });
    let assignment = harness.claim("worker-a", 1).unwrap();
    let spec_capped = harness
        .service()
        .authorize_artifact_access(&resolve_request(&assignment, spec_deadline, 2))
        .unwrap();
    let ArtifactAccessAuthorization::Authorized(plan) = spec_capped else {
        panic!("spec-capped declaration must authorize");
    };
    assert_eq!(plan.expires_at_unix_seconds, NOW + 30);

    let queue_deadline = spec(NOW + 45);
    let unit = WorkUnitSpec::new_with_artifact_access(
        unit_id(0),
        0,
        serde_json::json!({"model": "candidate"}),
        None,
        vec![queue_deadline.clone()],
    )
    .unwrap();
    let mut harness = Harness::with_request(vec![unit], |request| {
        request.protocol = QueueProtocol::v3_issuer(ArtifactIssuerId::new("issuer").unwrap());
        request.deadline_unix_seconds = NOW + 45;
    });
    let assignment = harness.claim("worker-a", 1).unwrap();
    let queue_capped = harness
        .service()
        .authorize_artifact_access(&resolve_request(&assignment, queue_deadline, 2))
        .unwrap();
    let ArtifactAccessAuthorization::Authorized(plan) = queue_capped else {
        panic!("queue-capped declaration must authorize");
    };
    assert_eq!(plan.expires_at_unix_seconds, NOW + 45);
}
