//! Golden wire fixtures for protocol and cross-language value parity

use cloudlease_queue::{
    ArtifactRef, Sha256Digest, WorkPayloadDigest, WorkProtocolRequest, WorkProtocolResponse,
    WorkloadCapabilities,
};
use sha2::{Digest as _, Sha256};

const ACTIONS: &[&str] = &[
    include_str!("../fixtures/actions/register.json"),
    include_str!("../fixtures/actions/claim.json"),
    include_str!("../fixtures/actions/renew.json"),
    include_str!("../fixtures/actions/complete.json"),
    include_str!("../fixtures/actions/fail.json"),
    include_str!("../fixtures/actions/heartbeat.json"),
    include_str!("../fixtures/actions/queue_summary.json"),
    include_str!("../fixtures/actions/worker_summaries.json"),
    include_str!("../fixtures/actions/queue_controls.json"),
    include_str!("../fixtures/actions/queue_claim_control.json"),
    include_str!("../fixtures/actions/unit_summaries.json"),
    include_str!("../fixtures/actions/unit_results.json"),
    include_str!("../fixtures/actions/unit_inspection.json"),
    include_str!("../fixtures/actions/cancel.json"),
    include_str!("../fixtures/actions/requeue.json"),
    include_str!("../fixtures/actions/set_max_active_leases.json"),
    include_str!("../fixtures/actions/set_queue_claim_mode.json"),
    include_str!("../fixtures/actions/resolve_artifact_access.json"),
];

const RESULTS: &[&str] = &[
    include_str!("../fixtures/results/registered.json"),
    include_str!("../fixtures/results/claimed.json"),
    include_str!("../fixtures/results/renewed.json"),
    include_str!("../fixtures/results/completed.json"),
    include_str!("../fixtures/results/failed.json"),
    include_str!("../fixtures/results/heartbeat.json"),
    include_str!("../fixtures/results/queue_summary.json"),
    include_str!("../fixtures/results/worker_summaries.json"),
    include_str!("../fixtures/results/queue_controls.json"),
    include_str!("../fixtures/results/queue_claim_control.json"),
    include_str!("../fixtures/results/unit_summaries.json"),
    include_str!("../fixtures/results/unit_results.json"),
    include_str!("../fixtures/results/unit_inspection.json"),
    include_str!("../fixtures/results/cancelled.json"),
    include_str!("../fixtures/results/requeued.json"),
    include_str!("../fixtures/results/max_active_leases_set.json"),
    include_str!("../fixtures/results/queue_claim_mode_set.json"),
    include_str!("../fixtures/results/error.json"),
    include_str!("../fixtures/results/artifact_access_resolved.json"),
];

const DIGEST_VECTORS: &str = include_str!("../fixtures/digests/vectors.json");
const CAPABILITY_VECTORS: &str = include_str!("../fixtures/capabilities/vectors.json");
const ARTIFACT_VECTORS: &str = include_str!("../fixtures/artifacts/vectors.json");

#[test]
fn every_action_fixture_round_trips_with_exact_bytes() {
    assert_eq!(ACTIONS.len(), 18, "one fixture per WorkAction variant");
    for fixture in ACTIONS {
        let parsed: WorkProtocolRequest =
            serde_json::from_str(fixture).expect("fixture parses as a request envelope");
        let encoded = serde_json::to_string(&parsed).expect("request re-serializes");
        assert_eq!(
            encoded,
            fixture.strip_suffix('\n').unwrap_or(fixture),
            "canonical wire bytes are pinned"
        );
        let reparsed: WorkProtocolRequest =
            serde_json::from_str(&encoded).expect("re-encoded request parses");
        assert_eq!(reparsed, parsed, "request round-trips through serde");
    }
}

#[test]
fn every_result_fixture_round_trips_with_exact_bytes() {
    assert_eq!(RESULTS.len(), 19, "one fixture per WorkResult variant");
    for fixture in RESULTS {
        let parsed: WorkProtocolResponse =
            serde_json::from_str(fixture).expect("fixture parses as a response envelope");
        let encoded = serde_json::to_string(&parsed).expect("response re-serializes");
        assert_eq!(
            encoded,
            fixture.strip_suffix('\n').unwrap_or(fixture),
            "canonical wire bytes are pinned"
        );
        let reparsed: WorkProtocolResponse =
            serde_json::from_str(&encoded).expect("re-encoded response parses");
        assert_eq!(reparsed, parsed, "response round-trips through serde");
    }
}

#[test]
fn capability_vectors_pin_the_canonical_encoding_and_its_digest() {
    #[derive(serde::Deserialize)]
    struct Vector {
        document: WorkloadCapabilities,
        canonical: String,
        sha256: String,
    }

    let vectors: Vec<Vector> =
        serde_json::from_str(CAPABILITY_VECTORS).expect("capability vectors parse");
    assert_eq!(vectors.len(), 3, "a few capability vectors are pinned");
    for vector in vectors {
        let canonical = vector.document.canonical_bytes();
        assert_eq!(
            String::from_utf8(canonical.clone()).expect("canonical bytes are UTF-8"),
            vector.canonical,
            "canonical capability bytes are pinned"
        );

        let digest = Sha256Digest::from_bytes(Sha256::digest(&canonical).into());
        assert_eq!(
            digest.as_str(),
            vector.sha256,
            "the capability digest is the SHA-256 of the canonical bytes"
        );
    }
}

#[test]
fn artifact_reference_fixtures_round_trip_with_exact_bytes() {
    #[derive(serde::Deserialize)]
    struct Vector {
        document: ArtifactRef,
        canonical: String,
    }

    let vectors: Vec<Vector> =
        serde_json::from_str(ARTIFACT_VECTORS).expect("artifact vectors parse");
    assert_eq!(
        vectors.len(),
        3,
        "a few artifact reference vectors are pinned"
    );
    for vector in vectors {
        let encoded =
            serde_json::to_string(&vector.document).expect("artifact reference re-serializes");
        assert_eq!(
            encoded, vector.canonical,
            "canonical artifact bytes are pinned"
        );
        let reparsed: ArtifactRef =
            serde_json::from_str(&encoded).expect("re-encoded artifact reference parses");
        assert_eq!(
            reparsed, vector.document,
            "artifact reference round-trips through serde"
        );
    }
}

#[test]
fn digest_vectors_bind_raw_bytes_to_canonical_hex() {
    #[derive(serde::Deserialize)]
    struct Vector {
        bytes: Vec<u8>,
        hex: String,
    }

    let vectors: Vec<Vector> = serde_json::from_str(DIGEST_VECTORS).expect("digest vectors parse");
    assert!(vectors.len() >= 3, "a few digest vectors are pinned");
    for vector in vectors {
        let bytes: [u8; 32] = vector.bytes.try_into().expect("32 raw SHA-256 bytes");
        let digest = WorkPayloadDigest::from_sha256(bytes);
        assert_eq!(
            digest.to_string(),
            vector.hex,
            "raw bytes map to canonical hex"
        );

        let round_tripped: Sha256Digest = vector.hex.parse().expect("hex parses");
        assert_eq!(round_tripped.to_string(), vector.hex);
        let reparsed: WorkPayloadDigest = vector.hex.parse().expect("hex parses as payload digest");
        assert_eq!(reparsed, digest);
    }
}
