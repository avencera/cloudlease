//! Lease-scoped artifact access authorization

use cloudlease_queue::{
    ActiveLeaseIdentity, ArtifactAccessSpec, ArtifactAccessTerminal, ArtifactAccessTerminalReason,
    ArtifactIssuerId, QueueState, RequestDigest, ResolveArtifactAccessRequest, WorkUnitState,
};

use super::{MutationOperation, QueueService, ServiceError, mutation_request_digest};
use crate::store::{LeaseStatus, QueueStore};

/// Maximum lifetime granted to one artifact issuer request
pub const ARTIFACT_ACCESS_MAX_SECONDS: i64 = 15 * 60;

/// Pure authorization plan passed to the external artifact issuer
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactAccessAuthorizationPlan {
    /// Idempotency identity supplied by the worker
    pub mutation_id: cloudlease_queue::MutationId,
    /// Complete lease authority that was checked
    pub lease: ActiveLeaseIdentity,
    /// Administrator-configured issuer binding identity
    pub issuer_id: ArtifactIssuerId,
    /// Exact queue declaration that was checked
    pub spec: ArtifactAccessSpec,
    /// Latest permitted expiry for the issuer response
    pub expires_at_unix_seconds: i64,
    /// Digest binding the mutation identity to the full request
    pub request_digest: RequestDigest,
}

/// Result of the synchronous artifact access authorization transition
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactAccessAuthorization {
    /// The queue may call its configured issuer with this exact plan
    Authorized(ArtifactAccessAuthorizationPlan),
    /// The queue cannot authorize this request for its lease
    Terminal(ArtifactAccessTerminal),
}

impl<S: QueueStore + ?Sized> QueueService<'_, S> {
    /// Authorizes one exact artifact declaration without performing issuer I/O
    pub fn authorize_artifact_access(
        &mut self,
        request: &ResolveArtifactAccessRequest,
    ) -> Result<ArtifactAccessAuthorization, ServiceError> {
        let request_digest =
            mutation_request_digest(MutationOperation::ResolveArtifactAccess, request)?;
        // an authorized replay rechecks durable state and returns a fresh plan for an ephemeral
        // issuer URL. Only the content digest and outcome label are durable; the URL never is
        let _ = self.replay(
            &request.mutation_id,
            MutationOperation::ResolveArtifactAccess,
            &request_digest,
        )?;
        let queue = self.require_queue()?;

        if request.lease.queue_id != queue.queue_id {
            return self.terminal(
                request,
                request_digest,
                ArtifactAccessTerminalReason::LeaseLost,
            );
        }
        if queue.policy.deadline_unix_seconds <= self.now
            || queue.state == QueueState::DeadlineExceeded
        {
            return self.terminal(
                request,
                request_digest,
                ArtifactAccessTerminalReason::DeadlineExceeded,
            );
        }
        if queue.state != QueueState::Active {
            return self.terminal(
                request,
                request_digest,
                ArtifactAccessTerminalReason::Cancelled,
            );
        }

        let Some(lease) = self.store.lease(request.lease.lease_id)? else {
            return self.terminal(
                request,
                request_digest,
                ArtifactAccessTerminalReason::LeaseLost,
            );
        };
        if lease.status != LeaseStatus::Active
            || lease.expires_at <= self.now
            || lease.unit_id != request.lease.unit_id
            || lease.worker_id != request.lease.worker_id
        {
            return self.terminal(
                request,
                request_digest,
                ArtifactAccessTerminalReason::LeaseLost,
            );
        }
        let Some(unit) = self.store.unit(&request.lease.unit_id)? else {
            return self.terminal(
                request,
                request_digest,
                ArtifactAccessTerminalReason::LeaseLost,
            );
        };
        if unit.state != WorkUnitState::Leased
            || unit.active_lease_id != Some(request.lease.lease_id)
        {
            return self.terminal(
                request,
                request_digest,
                ArtifactAccessTerminalReason::LeaseLost,
            );
        }

        let Some(issuer_id) = queue.policy.protocol.artifact_access.issuer_id() else {
            return self.terminal(
                request,
                request_digest,
                ArtifactAccessTerminalReason::Undeclared,
            );
        };
        if !queue.policy.protocol.is_v3()
            || !unit
                .artifact_access_specs
                .iter()
                .any(|spec| spec == &request.spec)
        {
            return self.terminal(
                request,
                request_digest,
                ArtifactAccessTerminalReason::Undeclared,
            );
        }
        if request.spec.not_after_unix_seconds() <= self.now {
            return self.terminal(
                request,
                request_digest,
                ArtifactAccessTerminalReason::DeadlineExceeded,
            );
        }

        let expires_at_unix_seconds = self
            .now
            .saturating_add(ARTIFACT_ACCESS_MAX_SECONDS)
            .min(lease.expires_at)
            .min(request.spec.not_after_unix_seconds())
            .min(queue.policy.deadline_unix_seconds);
        if expires_at_unix_seconds <= self.now {
            return self.terminal(
                request,
                request_digest,
                ArtifactAccessTerminalReason::DeadlineExceeded,
            );
        }

        self.record_mutation(
            &request.mutation_id,
            MutationOperation::ResolveArtifactAccess,
            request_digest.clone(),
            "authorized",
        )?;
        Ok(ArtifactAccessAuthorization::Authorized(
            ArtifactAccessAuthorizationPlan {
                mutation_id: request.mutation_id.clone(),
                lease: request.lease.clone(),
                issuer_id: issuer_id.clone(),
                spec: request.spec.clone(),
                expires_at_unix_seconds,
                request_digest,
            },
        ))
    }

    fn terminal(
        &mut self,
        request: &ResolveArtifactAccessRequest,
        request_digest: RequestDigest,
        reason: ArtifactAccessTerminalReason,
    ) -> Result<ArtifactAccessAuthorization, ServiceError> {
        self.record_mutation(
            &request.mutation_id,
            MutationOperation::ResolveArtifactAccess,
            request_digest,
            reason_label(reason),
        )?;
        Ok(ArtifactAccessAuthorization::Terminal(
            ArtifactAccessTerminal {
                mutation_id: request.mutation_id.clone(),
                lease: request.lease.clone(),
                spec: request.spec.clone(),
                reason,
            },
        ))
    }
}

fn reason_label(reason: ArtifactAccessTerminalReason) -> &'static str {
    match reason {
        ArtifactAccessTerminalReason::LeaseLost => "lease_lost",
        ArtifactAccessTerminalReason::Cancelled => "cancelled",
        ArtifactAccessTerminalReason::Undeclared => "undeclared",
        ArtifactAccessTerminalReason::DeadlineExceeded => "deadline_exceeded",
        ArtifactAccessTerminalReason::ContentChanged => "content_changed",
    }
}

#[cfg(test)]
mod tests {
    use super::ARTIFACT_ACCESS_MAX_SECONDS;

    #[test]
    fn access_cap_is_fifteen_minutes() {
        assert_eq!(ARTIFACT_ACCESS_MAX_SECONDS, 900);
    }
}
