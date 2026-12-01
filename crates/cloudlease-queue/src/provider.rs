//! Narrow provider adapter contract for managed workers
//!
//! An external adapter, such as the Modal one, answers four operations: ensure, inspect,
//! terminate and prove absence. Workers run a command only, so the `service` and
//! `service_endpoint` fields the wire still carries are always `null`

use serde::{Deserialize, Serialize};

use crate::{
    AbsenceProof, BootstrapClaims, LaunchId, ManagedPoolRequest, ProviderResourceId, WorkerProfile,
    retired::RetiredService,
};

/// Exact durable launch target, with provider identity when known
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderWorkerTarget {
    /// Stable launch identity used to derive the provider-native name
    pub launch_id: LaunchId,
    /// Accepted provider resource identity after create or recovery
    pub provider_resource_id: Option<ProviderResourceId>,
}

/// Input for the idempotent `ensure_worker` provider operation
///
/// This type is not `Debug` because it carries a signed bootstrap token.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnsureWorkerRequest {
    /// Exact pool request
    pub pool: ManagedPoolRequest,
    /// Exact immutable profile content
    pub profile: WorkerProfile,
    /// Signed claims bound to this launch
    pub bootstrap_claims: BootstrapClaims,
    /// Signed one-time bootstrap token
    pub bootstrap_token: String,
    /// Public cloudlease bootstrap endpoint
    pub bootstrap_url: String,
}

/// Result of `ensure_worker`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnsureWorkerResponse {
    /// Exact created or recovered provider resource
    pub provider_resource_id: ProviderResourceId,
    /// Whether this call created the provider resource
    pub created: bool,
}

/// Input for the exact `inspect_worker` provider operation
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "InspectWorkerRequestWire", from = "InspectWorkerRequestWire")]
pub struct InspectWorkerRequest {
    /// Exact launch target
    pub target: ProviderWorkerTarget,
    /// Profile that owns the provider namespace and region
    pub profile: WorkerProfile,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectWorkerRequestWire {
    target: ProviderWorkerTarget,
    profile: WorkerProfile,
    #[serde(default)]
    service: RetiredService,
}

impl From<InspectWorkerRequest> for InspectWorkerRequestWire {
    fn from(request: InspectWorkerRequest) -> Self {
        Self {
            target: request.target,
            profile: request.profile,
            service: RetiredService,
        }
    }
}

impl From<InspectWorkerRequestWire> for InspectWorkerRequest {
    fn from(wire: InspectWorkerRequestWire) -> Self {
        let RetiredService = wire.service;
        Self {
            target: wire.target,
            profile: wire.profile,
        }
    }
}

/// Provider worker observation
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderWorkerState {
    /// Provider resource is running
    Active,
    /// Provider resource exists but has exited
    Exited,
    /// Provider confirms that the exact resource is absent
    Absent,
}

/// Result of `inspect_worker`
///
/// Accepts a `service_endpoint` that is `null` or omitted, as the adapters before and after
/// the retired service workers send it, and refuses any endpoint
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "InspectWorkerResponseWire", from = "InspectWorkerResponseWire")]
pub struct InspectWorkerResponse {
    /// Exact provider resource identity when one exists
    pub provider_resource_id: Option<ProviderResourceId>,
    /// Current non-blocking provider observation
    pub state: ProviderWorkerState,
    /// Entrypoint exit code when known
    pub exit_code: Option<i32>,
    /// Provider-attributed interruption cause when the exact resource is absent
    pub interruption: Option<WorkerInterruption>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectWorkerResponseWire {
    provider_resource_id: Option<ProviderResourceId>,
    state: ProviderWorkerState,
    exit_code: Option<i32>,
    #[serde(default)]
    service_endpoint: RetiredService,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interruption: Option<WorkerInterruption>,
}

impl From<InspectWorkerResponse> for InspectWorkerResponseWire {
    fn from(response: InspectWorkerResponse) -> Self {
        Self {
            provider_resource_id: response.provider_resource_id,
            state: response.state,
            exit_code: response.exit_code,
            service_endpoint: RetiredService,
            interruption: response.interruption,
        }
    }
}

impl From<InspectWorkerResponseWire> for InspectWorkerResponse {
    fn from(wire: InspectWorkerResponseWire) -> Self {
        let RetiredService = wire.service_endpoint;
        Self {
            provider_resource_id: wire.provider_resource_id,
            state: wire.state,
            exit_code: wire.exit_code,
            interruption: wire.interruption,
        }
    }
}

/// Provider-attributed reason the exact worker resource is absent
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerInterruption {
    /// Provider reclaimed the capacity that held the worker
    CapacityReclaimed,
}

/// Input for the idempotent `terminate_worker` provider operation
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminateWorkerRequest {
    /// Exact provider resource identity
    pub provider_resource_id: ProviderResourceId,
}

/// Result of `terminate_worker`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminateWorkerResponse {
    /// Exact provider resource identity
    pub provider_resource_id: ProviderResourceId,
    /// Provider accepted termination or already reported absence
    pub acknowledged: bool,
}

/// Input for the authoritative `prove_absence` provider operation
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProveAbsenceRequest {
    /// Exact launch target
    pub target: ProviderWorkerTarget,
    /// Profile that owns the provider namespace and region
    pub profile: WorkerProfile,
}

/// Result of `prove_absence`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProveAbsenceResponse {
    /// Exact provider absence evidence
    pub proof: AbsenceProof,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        InspectWorkerRequest, InspectWorkerResponse, ProviderWorkerState, ProviderWorkerTarget,
    };
    use crate::{
        CapabilityDigest, ContainerImage, CpuMillis, ManagedProvider, ManagedRuntime, MemoryMib,
        ModalWorkerProfile, NetworkPolicy, PoolCapacity, RegionName, Sha256Digest, WorkerProfile,
        WorkerProfileId, WorkerTimeoutSeconds,
    };

    #[test]
    fn legacy_inspect_worker_json_decodes_without_an_interruption_field() {
        let response: InspectWorkerResponse = serde_json::from_value(serde_json::json!({
            "provider_resource_id": null,
            "state": "absent",
            "exit_code": null,
            "service_endpoint": null
        }))
        .unwrap();
        assert_eq!(response.state, ProviderWorkerState::Absent);
        assert_eq!(response.interruption, None);
        let encoded = serde_json::to_value(&response).unwrap();
        assert!(encoded.get("interruption").is_none());
    }

    #[test]
    fn inspect_responses_accept_an_omitted_service_endpoint_and_refuse_a_real_one() {
        let omitted: InspectWorkerResponse = serde_json::from_value(json!({
            "provider_resource_id": "sb-123",
            "state": "active",
            "exit_code": null
        }))
        .unwrap();
        assert_eq!(omitted.state, ProviderWorkerState::Active);
        assert_eq!(
            serde_json::to_string(&omitted).unwrap(),
            r#"{"provider_resource_id":"sb-123","state":"active","exit_code":null,"service_endpoint":null}"#
        );

        let endpoint = serde_json::from_value::<InspectWorkerResponse>(json!({
            "provider_resource_id": "sb-123",
            "state": "active",
            "exit_code": null,
            "service_endpoint": {
                "protocol": "tcp",
                "host": "fd00::5",
                "port": 8080,
                "ready_at_unix_seconds": 1786406400
            }
        }));
        assert!(endpoint.is_err());
    }

    #[test]
    fn inspect_requests_keep_their_null_service_slot() {
        let profile = WorkerProfile {
            profile_id: WorkerProfileId::new("modal-cpu").unwrap(),
            provider: ManagedProvider::Modal(ModalWorkerProfile {
                app_name: "cloudlease-workers".to_owned(),
                runtime: ManagedRuntime::Sandbox,
                region: RegionName::new("us-east").unwrap(),
            }),
            image: ContainerImage::new(
                "registry.example/worker",
                "1".repeat(64).parse::<Sha256Digest>().unwrap(),
            )
            .unwrap(),
            command: vec!["/usr/local/bin/worker".to_owned()],
            cpu_millis: CpuMillis::new(2_000).unwrap(),
            memory_mib: MemoryMib::new(4096).unwrap(),
            timeout_seconds: WorkerTimeoutSeconds::new(3600).unwrap(),
            network: NetworkPolicy::Egress,
            registry_auth_secret: None,
            allowed_secrets: Default::default(),
            capacity_limit: PoolCapacity::new(1).unwrap(),
            capability_digest: CapabilityDigest::from_sha256([7; 32]),
        };
        let request = InspectWorkerRequest {
            target: ProviderWorkerTarget {
                launch_id: "01912345-6789-7abc-8def-0123456789ad".parse().unwrap(),
                provider_resource_id: None,
            },
            profile,
        };

        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["service"], json!(null));
        assert_eq!(
            wire.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["profile", "service", "target"]
        );
        assert_eq!(
            serde_json::from_value::<InspectWorkerRequest>(wire.clone()).unwrap(),
            request
        );

        let mut service = wire;
        service["service"] = json!({"protocol": "tcp", "port": 8080});
        assert!(serde_json::from_value::<InspectWorkerRequest>(service).is_err());
    }
}
