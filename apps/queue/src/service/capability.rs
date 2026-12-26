//! Worker capability negotiation and durable admission

use cloudlease_queue::{
    AcceptedCapability, ResultPolicy, WorkAction, WorkHandshakeRequest, WorkerCredentialHash,
    WorkerId, capability_digest,
};

use super::{QueueService, ServiceError, action_worker_id};
use crate::store::{QueueRow, QueueStore, WorkerAdmissionRow};

/// Shortest worker admission lifetime
const MIN_ADMISSION_TTL_SECONDS: i64 = 60;

impl<S: QueueStore + ?Sized> QueueService<'_, S> {
    /// Verifies a worker capability document and records admission when required
    pub fn handshake(
        &mut self,
        request: &WorkHandshakeRequest,
        credential_hash: WorkerCredentialHash,
    ) -> Result<AcceptedCapability, ServiceError> {
        let queue = self.require_queue()?;
        if request.queue_id != queue.queue_id {
            return Err(ServiceError::QueueNotFound);
        }
        if request.version != queue.policy.protocol.version {
            return Err(ServiceError::ProtocolVersionMismatch {
                expected: queue.policy.protocol.version,
                actual: request.version,
            });
        }

        let accepted = match accept_capabilities(&queue, request) {
            Ok(accepted) => accepted,
            Err(error) => {
                self.store.delete_worker_admission(&request.worker_id)?;
                return Err(error);
            }
        };
        if accepted.capability_bound {
            self.store.put_worker_admission(&WorkerAdmissionRow {
                worker_id: request.worker_id.clone(),
                capability_digest: accepted.capability_digest.clone(),
                credential_hash,
                expires_at: self.admission_expiry(&queue),
            })?;
        }
        Ok(accepted)
    }

    /// Enforces admission before an action can create or acquire work
    pub(super) fn prepare_worker_action(
        &mut self,
        action: &WorkAction,
        credential_hash: WorkerCredentialHash,
    ) -> Result<(), ServiceError> {
        let queue = self.require_queue()?;
        if queue.policy.required_capability.is_none() {
            return Ok(());
        }
        let Some(worker_id) = action_worker_id(action) else {
            return Ok(());
        };
        let admitted = self.live_admission(&queue, worker_id, credential_hash)?;
        if matches!(action, WorkAction::Register(_) | WorkAction::Claim(_)) && !admitted {
            return Err(ServiceError::Forbidden);
        }
        Ok(())
    }

    /// Extends a live admission after successful authenticated worker activity
    pub(super) fn refresh_worker_admission(
        &mut self,
        worker_id: &WorkerId,
        credential_hash: WorkerCredentialHash,
    ) -> Result<(), ServiceError> {
        let queue = self.require_queue()?;
        if queue.policy.required_capability.is_none()
            || !self.live_admission(&queue, worker_id, credential_hash)?
        {
            return Ok(());
        }
        let Some(mut admission) = self.store.worker_admission(worker_id)? else {
            return Ok(());
        };
        admission.expires_at = self.admission_expiry(&queue);
        self.store.put_worker_admission(&admission)?;
        Ok(())
    }

    fn live_admission(
        &mut self,
        queue: &QueueRow,
        worker_id: &WorkerId,
        credential_hash: WorkerCredentialHash,
    ) -> Result<bool, ServiceError> {
        let Some(admission) = self.store.worker_admission(worker_id)? else {
            return Ok(false);
        };
        let required_digest = queue
            .policy
            .required_capability
            .as_ref()
            .map(|required| &required.capability_digest);
        let live = admission.expires_at > self.now
            && admission.credential_hash == credential_hash
            && required_digest == Some(&admission.capability_digest);
        if !live {
            self.store.delete_worker_admission(worker_id)?;
        }
        Ok(live)
    }

    fn admission_expiry(&self, queue: &QueueRow) -> i64 {
        let lease_seconds = i64::from(queue.policy.lease_duration_seconds.get());
        let ttl = lease_seconds
            .saturating_mul(2)
            .max(MIN_ADMISSION_TTL_SECONDS);
        self.now.saturating_add(ttl)
    }
}

fn accept_capabilities(
    queue: &QueueRow,
    request: &WorkHandshakeRequest,
) -> Result<AcceptedCapability, ServiceError> {
    let digest = capability_digest(&request.capabilities);
    let identity = match &queue.policy.required_capability {
        Some(required) => {
            required.verify(&digest, &request.capabilities)?;
            required.identity.clone()
        }
        None => request
            .capabilities
            .negotiate_version(queue.policy.protocol.version)?,
    };
    let retained_result_bytes = match queue.policy.result_policy {
        ResultPolicy::RetainJson { max_bytes } => max_bytes.get(),
        ResultPolicy::DigestOnly => 0,
    };
    request
        .capabilities
        .accepts_sizes(queue.policy.max_payload_bytes.get(), retained_result_bytes)?;
    Ok(AcceptedCapability::new(
        identity,
        digest,
        queue.policy.required_capability.is_some(),
    ))
}
