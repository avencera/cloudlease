//! Pure reconciliation decisions, kept apart from the Durable Object so they run under
//! `cargo test`

use std::time::Duration;

use cloudlease_core::lease::LeasePolicy;
use cloudlease_provider::error::{ProviderError, ProviderErrorCode};
use cloudlease_provider::vast::VastStatus;
use cloudlease_queue::{
    InspectWorkerResponse, ManagedWorkerFailure, ManagedWorkerLifecycle, ProviderResourceId,
    ProviderWorkerState, QueueClaimMode, QueueOverviewStatus, WorkerInterruption, WorkerProfile,
};

use super::state::PoolWorkerRow;

/// Idle replacements one slot may spend while work waits before the pool stops
pub const IDLE_REPLACEMENT_LIMIT: u8 = 1;

/// The longest gap between two renewals of a Vast.ai worker's lease
///
/// The pool renews every reconciliation pass, at most 15 seconds apart, so a lease that goes
/// ten minutes without one belongs to a pool object that stopped working; the sweep then
/// deletes its instance even though the pool cannot.
pub const VAST_LEASE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// What an idle timeout does to a slot
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleTimeoutDecision {
    /// No eligible work waits, so the slot ends without a replacement
    ScaleDown,
    /// Work waits, so the slot is replaced, for the attempt'th time
    Replace {
        /// The replacement count, from one
        attempt: u8,
    },
    /// The replacement stayed idle too, so the pool stops
    Exhausted {
        /// The replacement count
        attempts: u8,
    },
}

/// Returns how many idle slots may be replaced: pending work the queue lets workers claim
#[must_use]
pub fn replacement_demand(queue: &QueueOverviewStatus) -> u64 {
    if queue.claim_mode != QueueClaimMode::Open || queue.summary.pending_units == 0 {
        return 0;
    }
    let available_leases =
        u64::from(queue.max_active_leases.get()).saturating_sub(queue.summary.leased_units);
    queue.summary.pending_units.min(available_leases)
}

/// Decides an idle timeout from the waiting work and the slot's earlier replacements
#[must_use]
pub const fn idle_timeout_decision(
    eligible_demand: bool,
    previous_attempts: u8,
) -> IdleTimeoutDecision {
    if !eligible_demand {
        return IdleTimeoutDecision::ScaleDown;
    }
    let attempts = previous_attempts.saturating_add(1);
    if attempts > IDLE_REPLACEMENT_LIMIT {
        IdleTimeoutDecision::Exhausted { attempts }
    } else {
        IdleTimeoutDecision::Replace { attempt: attempts }
    }
}

/// Classifies an inspection that found the provider reclaimed the worker
#[must_use]
pub fn interruption_failure(observation: &InspectWorkerResponse) -> Option<ManagedWorkerFailure> {
    match observation.interruption {
        Some(WorkerInterruption::CapacityReclaimed)
            if observation.state != ProviderWorkerState::Active =>
        {
            Some(interrupted())
        }
        _ => None,
    }
}

/// The failure of a worker its provider took away
#[must_use]
pub fn interrupted() -> ManagedWorkerFailure {
    managed_failure(
        "worker_interrupted",
        "provider reclaimed worker capacity",
        true,
    )
}

/// What a Vast.ai instance's status means for its worker
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VastHealth {
    /// Still pulling its image or running its entrypoint
    Alive,
    /// The entrypoint ended or Vast.ai stopped it, so it serves no more work
    Ended,
    /// The host went away with the instance
    Lost,
}

/// Classifies a Vast.ai instance status
#[must_use]
pub const fn vast_health(status: &VastStatus) -> VastHealth {
    match status {
        VastStatus::Provisioning | VastStatus::Running | VastStatus::Unknown => VastHealth::Alive,
        VastStatus::Exited | VastStatus::Stopped | VastStatus::Frozen | VastStatus::Other(_) => {
            VastHealth::Ended
        }
        VastStatus::Offline => VastHealth::Lost,
    }
}

/// Builds a failure from static text
///
/// # Panics
///
/// Never for the static codes and messages this crate passes, which stay within the bounds
#[must_use]
pub fn managed_failure(code: &str, message: &str, retryable: bool) -> ManagedWorkerFailure {
    ManagedWorkerFailure::new(code, message, retryable)
        .expect("static managed provider failure is valid")
}

/// Classifies an external adapter's HTTP error status
#[must_use]
pub fn provider_http_failure(status: u16) -> ManagedWorkerFailure {
    match status {
        // the adapter's web endpoint answers a request it is still running with a 303 after
        // 150 seconds, and redirects are not followed, so the outcome is unknown
        300..=399 => managed_failure(
            "provider_unavailable",
            "managed provider operation outcome is uncertain",
            true,
        ),
        408 | 425 | 429 | 500..=599 => managed_failure(
            "provider_unavailable",
            "managed provider operation is temporarily unavailable",
            true,
        ),
        401 | 403 => managed_failure(
            "provider_unauthorized",
            "managed provider rejected cloudlease authority",
            false,
        ),
        409 => managed_failure(
            "provider_conflict",
            "managed provider state conflicts with the requested identity",
            false,
        ),
        _ => managed_failure(
            "provider_rejected",
            "managed provider rejected the operation",
            false,
        ),
    }
}

/// What a failed Vast.ai create left behind
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateFailure {
    /// No offer could be rented, so nothing was created and the permit can return at once
    NothingRented,
    /// The answer was lost or the provider failed on its side, so an instance may exist; it
    /// is deleted by its label and the launch retries later
    Uncertain,
    /// Vast.ai refused the request, such as a bad key, so retrying cannot help
    Refused,
}

/// Classifies a Vast.ai create error
#[must_use]
pub const fn create_failure(error: &ProviderError) -> CreateFailure {
    match error.code {
        // the adapter reports no capacity only after every candidate answered that its offer
        // was gone; a conflict may come from a rent whose answer proves nothing
        ProviderErrorCode::NoCapacity => CreateFailure::NothingRented,
        ProviderErrorCode::Conflict
        | ProviderErrorCode::Timeout
        | ProviderErrorCode::Network
        | ProviderErrorCode::RateLimited
        | ProviderErrorCode::ServerError
        | ProviderErrorCode::InvalidResponse
        | ProviderErrorCode::NotFound => CreateFailure::Uncertain,
        ProviderErrorCode::PermissionDenied
        | ProviderErrorCode::Validation
        | ProviderErrorCode::QuotaExceeded
        | ProviderErrorCode::InvariantViolation => CreateFailure::Refused,
    }
}

/// The lease policy of every Vast.ai worker of a profile
///
/// The lease lasts at most the profile's timeout, and the pool must renew it within
/// [`VAST_LEASE_TIMEOUT`], or within the whole timeout when that is shorter.
#[must_use]
pub fn vast_lease_policy(profile: &WorkerProfile) -> LeasePolicy {
    let max = Duration::from_secs(u64::from(profile.timeout_seconds.get()));
    let renew_within = VAST_LEASE_TIMEOUT.min(max);

    // the timeout is positive and never above the maximum, so the policy is always valid
    LeasePolicy::new(renew_within, max).expect("a positive renewal window within the maximum")
}

/// Returns the provider resource of a lifecycle, when it has one
#[must_use]
pub fn provider_resource_id(lifecycle: &ManagedWorkerLifecycle) -> Option<ProviderResourceId> {
    match lifecycle {
        ManagedWorkerLifecycle::Launching {
            provider_resource_id,
        }
        | ManagedWorkerLifecycle::Failed {
            provider_resource_id,
            ..
        } => provider_resource_id.clone(),
        ManagedWorkerLifecycle::Active {
            provider_resource_id,
            ..
        }
        | ManagedWorkerLifecycle::Draining {
            provider_resource_id,
        }
        | ManagedWorkerLifecycle::Terminating {
            provider_resource_id,
        } => Some(provider_resource_id.clone()),
        ManagedWorkerLifecycle::Requested | ManagedWorkerLifecycle::Absent { .. } => None,
    }
}

/// Picks the slot one reconciliation pass works on
///
/// Slots still converging come first, from the persisted cursor on, so a slow slot cannot
/// starve the others; active slots are inspected in turn when nothing else needs work.
#[must_use]
pub fn select_worker(
    workers: &[(u16, PoolWorkerRow)],
    next_slot: u16,
) -> Option<(u16, PoolWorkerRow)> {
    let start = workers
        .iter()
        .position(|(slot, _)| *slot >= next_slot)
        .unwrap_or(0);
    for active_fallback in [false, true] {
        for offset in 0..workers.len() {
            let candidate = &workers[(start + offset) % workers.len()];
            let eligible = if active_fallback {
                matches!(
                    candidate.1.worker.lifecycle,
                    ManagedWorkerLifecycle::Active { .. }
                )
            } else {
                !matches!(
                    candidate.1.worker.lifecycle,
                    ManagedWorkerLifecycle::Active { .. } | ManagedWorkerLifecycle::Absent { .. }
                )
            };
            if eligible {
                return Some(candidate.clone());
            }
        }
    }
    None
}

/// Returns the registry host an image is pulled from, as `docker login` names it
#[must_use]
pub fn registry_host(repository: &str) -> &str {
    let first = repository.split('/').next().unwrap_or(repository);
    // a first segment without a dot, port or `localhost` is a Docker Hub namespace
    if repository.contains('/')
        && (first.contains('.') || first.contains(':') || first == "localhost")
    {
        first
    } else {
        "docker.io"
    }
}

/// Returns the Worker secret that holds a profile's registry login, `CLOUDLEASE_SECRET_<NAME>`
///
/// The name must be a valid environment name, so it cannot address any other binding.
#[must_use]
pub fn registry_secret_names(binding: &str) -> Option<[String; 2]> {
    let valid = binding
        .as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        && binding
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');

    valid.then(|| {
        [
            format!("CLOUDLEASE_SECRET_{binding}"),
            format!("CLOUDECK_SECRET_{binding}"),
        ]
    })
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        num::{NonZeroU8, NonZeroU16, NonZeroU32},
        time::Duration,
    };

    use cloudlease_provider::{
        error::{ProviderError, ProviderErrorCode},
        vast::VastStatus,
    };
    use cloudlease_queue::{
        CapabilityDigest, ContainerImage, CpuMillis, InspectWorkerResponse, LaunchId,
        ManagedProvider, ManagedWorker, ManagedWorkerLifecycle, MaximumActiveLeases, MemoryMib,
        NetworkPolicy, PoolCapacity, ProviderResourceId, ProviderWorkerState, QueueClaimMode,
        QueueOverviewStatus, QueueState, QueueSummary, Sha256Digest, VastAiProviderProfile,
        WorkerId, WorkerInterruption, WorkerProfile, WorkerProfileId, WorkerTimeoutSeconds,
    };

    use super::{
        CreateFailure, IdleTimeoutDecision, VastHealth, create_failure, idle_timeout_decision,
        interruption_failure, provider_http_failure, registry_host, registry_secret_names,
        replacement_demand, select_worker, vast_health, vast_lease_policy,
    };
    use crate::pool_object::state::PoolWorkerRow;

    fn vast_profile(timeout_seconds: u32) -> WorkerProfile {
        WorkerProfile {
            profile_id: WorkerProfileId::new("vast-4090").unwrap(),
            provider: ManagedProvider::vast_ai(VastAiProviderProfile {
                gpu_name: "RTX_4090".to_owned(),
                num_gpus: NonZeroU8::new(1).unwrap(),
                min_reliability_percent: 98,
                max_hourly_price_cents: NonZeroU32::new(75).unwrap(),
                disk_gb: NonZeroU16::new(64).unwrap(),
                min_cuda: None,
                geolocations: BTreeSet::new(),
                verified_only: true,
            }),
            image: ContainerImage::new(
                "registry.example/worker",
                "1".repeat(64).parse::<Sha256Digest>().unwrap(),
            )
            .unwrap(),
            command: vec!["/usr/local/bin/worker".to_owned()],
            cpu_millis: CpuMillis::new(2_000).unwrap(),
            memory_mib: MemoryMib::new(4096).unwrap(),
            timeout_seconds: WorkerTimeoutSeconds::new(timeout_seconds).unwrap(),
            network: NetworkPolicy::Egress,
            registry_auth_secret: None,
            allowed_secrets: BTreeSet::new(),
            capacity_limit: PoolCapacity::new(4).unwrap(),
            capability_digest: CapabilityDigest::from_sha256([7; 32]),
        }
    }

    fn worker(slot: u16, lifecycle: ManagedWorkerLifecycle) -> (u16, PoolWorkerRow) {
        (
            slot,
            PoolWorkerRow::requested(
                ManagedWorker {
                    worker_id: WorkerId::new(format!("worker-{slot}")).unwrap(),
                    launch_id: LaunchId::new(),
                    lifecycle,
                    last_failure: None,
                },
                0,
            ),
        )
    }

    fn active(slot: u16) -> (u16, PoolWorkerRow) {
        worker(
            slot,
            ManagedWorkerLifecycle::Active {
                provider_resource_id: ProviderResourceId::new(format!("sb-{slot}")).unwrap(),
                authenticated_at_unix_seconds: 1,
            },
        )
    }

    fn queue_status(
        claim_mode: QueueClaimMode,
        pending_units: u64,
        leased_units: u64,
        max_active_leases: u32,
    ) -> QueueOverviewStatus {
        QueueOverviewStatus {
            summary: QueueSummary {
                queue_id: "01912345-6789-7abc-8def-0123456789ab".parse().unwrap(),
                state: QueueState::Active,
                total_units: pending_units + leased_units,
                pending_units,
                leased_units,
                completed_units: 0,
                failed_units: 0,
                cancelled_units: 0,
                reschedule_count: 0,
                attempt_count: leased_units,
                active_workers: 0,
                stale_workers: 0,
                aggregate_rate: None,
                eta_seconds: None,
            },
            max_active_leases: MaximumActiveLeases::new(max_active_leases).unwrap(),
            claim_mode,
        }
    }

    #[test]
    fn reconciliation_prioritizes_incomplete_workers_before_active_workers() {
        let workers = vec![active(0), worker(1, ManagedWorkerLifecycle::Requested)];

        assert_eq!(select_worker(&workers, 0).unwrap().0, 1);
    }

    #[test]
    fn active_worker_inspection_rotates_from_the_persisted_cursor() {
        let workers = vec![active(0), active(1), active(2)];

        assert_eq!(select_worker(&workers, 0).unwrap().0, 0);
        assert_eq!(select_worker(&workers, 1).unwrap().0, 1);
        assert_eq!(select_worker(&workers, 2).unwrap().0, 2);
    }

    #[test]
    fn idle_replacement_needs_open_claims_pending_work_and_lease_capacity() {
        assert_eq!(
            replacement_demand(&queue_status(QueueClaimMode::Open, 3, 1, 4)),
            3
        );
        assert_eq!(
            replacement_demand(&queue_status(QueueClaimMode::Paused, 3, 1, 4)),
            0
        );
        assert_eq!(
            replacement_demand(&queue_status(QueueClaimMode::Open, 0, 1, 4)),
            0
        );
        assert_eq!(
            replacement_demand(&queue_status(QueueClaimMode::Open, 3, 4, 4)),
            0
        );
    }

    #[test]
    fn one_idle_replacement_is_allowed_before_the_pool_stops() {
        assert_eq!(
            idle_timeout_decision(false, 1),
            IdleTimeoutDecision::ScaleDown
        );
        assert_eq!(
            idle_timeout_decision(true, 0),
            IdleTimeoutDecision::Replace { attempt: 1 }
        );
        assert_eq!(
            idle_timeout_decision(true, 1),
            IdleTimeoutDecision::Exhausted { attempts: 2 }
        );
    }

    #[test]
    fn provider_status_classification_separates_retryable_uncertainty() {
        assert!(provider_http_failure(503).retryable);
        assert!(provider_http_failure(303).retryable);
        assert!(provider_http_failure(429).retryable);
        assert!(!provider_http_failure(409).retryable);
        assert!(!provider_http_failure(401).retryable);
    }

    fn inspect(state: ProviderWorkerState, interrupted: bool) -> InspectWorkerResponse {
        InspectWorkerResponse {
            provider_resource_id: None,
            state,
            exit_code: None,
            interruption: interrupted.then_some(WorkerInterruption::CapacityReclaimed),
        }
    }

    #[test]
    fn interruption_failure_classifies_reclaimed_absent_workers() {
        let failure = interruption_failure(&inspect(ProviderWorkerState::Absent, true)).unwrap();
        assert_eq!(failure.code, "worker_interrupted");
        assert!(failure.retryable);
        assert!(interruption_failure(&inspect(ProviderWorkerState::Active, true)).is_none());
        assert!(interruption_failure(&inspect(ProviderWorkerState::Absent, false)).is_none());
    }

    #[test]
    fn a_vast_create_error_says_whether_an_instance_may_exist() {
        let error = |code| ProviderError::new(code, false, "test");

        assert_eq!(
            create_failure(&error(ProviderErrorCode::NoCapacity)),
            CreateFailure::NothingRented
        );
        assert_eq!(
            create_failure(&error(ProviderErrorCode::Timeout)),
            CreateFailure::Uncertain
        );
        assert_eq!(
            create_failure(&error(ProviderErrorCode::InvalidResponse)),
            CreateFailure::Uncertain
        );
        assert_eq!(
            create_failure(&error(ProviderErrorCode::PermissionDenied)),
            CreateFailure::Refused
        );
    }

    #[test]
    fn vast_statuses_map_to_worker_health() {
        assert_eq!(vast_health(&VastStatus::Provisioning), VastHealth::Alive);
        assert_eq!(vast_health(&VastStatus::Running), VastHealth::Alive);
        assert_eq!(vast_health(&VastStatus::Exited), VastHealth::Ended);
        assert_eq!(vast_health(&VastStatus::Offline), VastHealth::Lost);
    }

    #[test]
    fn a_vast_lease_lasts_the_profile_timeout_and_needs_renewal_within_ten_minutes() {
        let hour = vast_lease_policy(&vast_profile(3_600));
        assert_eq!(hour.max_duration(), Duration::from_secs(3_600));
        assert_eq!(hour.heartbeat_timeout(), Duration::from_secs(600));

        let minute = vast_lease_policy(&vast_profile(60));
        assert_eq!(minute.heartbeat_timeout(), Duration::from_secs(60));
    }

    #[test]
    fn registry_logins_come_from_the_named_secret_and_the_image_host() {
        assert_eq!(registry_host("ghcr.io/acme/worker"), "ghcr.io");
        assert_eq!(registry_host("localhost:5000/worker"), "localhost:5000");
        assert_eq!(registry_host("acme/worker"), "docker.io");
        assert_eq!(
            registry_secret_names("GHCR_PULL").unwrap(),
            [
                "CLOUDLEASE_SECRET_GHCR_PULL".to_owned(),
                "CLOUDECK_SECRET_GHCR_PULL".to_owned()
            ]
        );
        assert!(registry_secret_names("VAST-KEY").is_none());
        assert!(registry_secret_names("1PULL").is_none());
    }
}
