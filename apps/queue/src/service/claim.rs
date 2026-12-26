//! Deterministic claim selection and claim replay

use cloudlease_queue::{
    ClaimOutcome, MutationId, QueueClaimMode, QueueState, WorkResult, WorkUnitState, WorkerId,
};

use super::{QueueService, ServiceError};
use crate::store::{LeaseRow, LeaseStatus, NewUnitEvent, QueueStore, UnitEventKind};

impl<S: QueueStore + ?Sized> QueueService<'_, S> {
    /// Issues a lease for the next eligible unit, or reports that none exists
    ///
    /// An empty queue and a terminal queue both answer `claimed` with no
    /// assignment. Protocol v2 gives a worker no way to tell them apart, and
    /// changing that needs a protocol version change.
    pub(super) fn claim(
        &mut self,
        worker_id: &WorkerId,
        mutation_id: &MutationId,
    ) -> Result<WorkResult, ServiceError> {
        let mut queue = self.require_queue()?;
        self.reap_with_queue(&mut queue)?;
        self.touch_worker(worker_id, mutation_id)?;

        if let Some(lease) = self.store.lease_by_claim(worker_id, mutation_id)? {
            return self.replay_claim(&queue, &lease, mutation_id);
        }
        if self
            .store
            .managed_worker_admission(worker_id)?
            .is_some_and(|admission| !admission.state.claims_are_open())
        {
            return Ok(empty_claim(mutation_id));
        }
        if queue.state != QueueState::Active
            || queue.controls.claim_mode == QueueClaimMode::Paused
            || queue.policy.deadline_unix_seconds <= self.now
            || self.store.active_lease_count()? >= u64::from(queue.controls.max_active_leases.get())
        {
            return Ok(empty_claim(mutation_id));
        }
        let Some(mut unit) = self.store.next_claimable_unit()? else {
            return Ok(empty_claim(mutation_id));
        };

        // read the definition before committing any changes to the unit
        let request = self.store.queue_request(&queue)?;
        let lease = LeaseRow {
            lease_id: cloudlease_queue::LeaseId::new()?,
            unit_id: unit.unit_id.clone(),
            worker_id: worker_id.clone(),
            claim_mutation_id: mutation_id.clone(),
            issued_at: self.now,
            last_observed_at: self.now,
            expires_at: self.lease_expiry(&queue.policy)?,
            attempt: unit
                .attempt_count
                .checked_add(1)
                .ok_or(ServiceError::Corrupt("unit attempt count overflowed"))?,
            progress_completed: 0,
            rate_per_second: None,
            last_mutation_id: None,
            status: LeaseStatus::Active,
            result_digest: None,
            failure_category: None,
            failure_reason: None,
            finished_at: None,
        };

        unit.state = WorkUnitState::Leased;
        unit.attempt_count = lease.attempt;
        unit.active_lease_id = Some(lease.lease_id);
        unit.updated_at = self.now;
        self.store.put_unit(&unit)?;
        self.store.put_lease(&lease)?;
        self.append_event(NewUnitEvent {
            unit_id: &unit.unit_id,
            lease_id: Some(lease.lease_id),
            kind: UnitEventKind::Assigned,
            observed_at: self.now,
            detail: Some(format!(
                "worker={} attempt={}",
                worker_id.as_str(),
                lease.attempt
            )),
        })?;

        Ok(WorkResult::Claimed(ClaimOutcome {
            mutation_id: mutation_id.clone(),
            assignment: Some(self.assignment(&queue.queue_id, &request, &unit, &lease)?),
        }))
    }

    /// Returns the still-active lease that an earlier delivery of this claim won
    fn replay_claim(
        &self,
        queue: &crate::store::QueueRow,
        lease: &LeaseRow,
        mutation_id: &MutationId,
    ) -> Result<WorkResult, ServiceError> {
        if lease.status != LeaseStatus::Active || lease.expires_at <= self.now {
            return Err(ServiceError::LeaseExpired);
        }
        let unit = self.require_owned_unit(&lease.unit_id)?;
        Ok(WorkResult::Claimed(ClaimOutcome {
            mutation_id: mutation_id.clone(),
            assignment: Some(self.assignment(
                &queue.queue_id,
                &self.store.queue_request(queue)?,
                &unit,
                lease,
            )?),
        }))
    }
}

fn empty_claim(mutation_id: &MutationId) -> WorkResult {
    WorkResult::Claimed(ClaimOutcome {
        mutation_id: mutation_id.clone(),
        assignment: None,
    })
}
