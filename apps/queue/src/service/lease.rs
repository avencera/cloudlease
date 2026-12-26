//! Active-lease renewal, completion, and failure
//!
//! Every mutation here is fenced by the full lease identity: queue, unit,
//! worker, and the unguessable 128-bit lease id. A worker that lost its lease
//! cannot change the unit that another worker now owns.

use cloudlease_queue::{
    ActiveLeaseIdentity, CompleteLeaseRequest, CompletionOutcome, FailLeaseRequest, FailureOutcome,
    QueueState, RenewLeaseRequest, RenewalOutcome, ResultPolicy, WorkPayloadDigest, WorkResult,
    WorkResultBody, WorkUnitState,
};

use super::{
    MAX_SAFE_COUNT, MutationOperation, QueueService, ServiceError, decode_outcome,
    decode_result_digest, failure_category_label, mutation_request_digest, parse_unit_state,
    unit_state_label,
};
use crate::store::{
    LeaseRow, LeaseStatus, NewUnitEvent, QueueStore, UnitEventKind, UnitLease, UnitRow,
};

impl<S: QueueStore + ?Sized> QueueService<'_, S> {
    /// Extends one active lease and replaces its latest monotonic progress
    pub(super) fn renew(
        &mut self,
        request: &RenewLeaseRequest,
    ) -> Result<WorkResult, ServiceError> {
        let mut lease = self.owned_lease(&request.lease)?;
        let mut queue = self.require_queue()?;
        if queue.state != QueueState::Active {
            self.cancel_active_lease(&mut lease, "queue cancelled")?;
            self.refresh_queue_state(&mut queue)?;
            return Ok(WorkResult::Renewed(RenewalOutcome {
                mutation_id: request.mutation_id.clone(),
                expires_at_unix_seconds: 0,
                queue_cancelled: true,
            }));
        }

        let digest = mutation_request_digest(
            MutationOperation::Renew,
            &(
                request.lease.lease_id,
                &request.lease.worker_id,
                &request.lease.unit_id,
                request.progress,
            ),
        )?;
        if let Some(outcome) =
            self.replay(&request.mutation_id, MutationOperation::Renew, &digest)?
        {
            return Ok(WorkResult::Renewed(RenewalOutcome {
                mutation_id: request.mutation_id.clone(),
                expires_at_unix_seconds: decode_outcome(
                    &outcome,
                    "stored renewal outcome is not a timestamp",
                )?,
                queue_cancelled: false,
            }));
        }

        self.require_live_lease(&lease)?;
        let unit = self.require_unit_lease(&lease)?;
        check_ownership(&unit, &lease)?;
        let (progress_completed, rate) = match request.progress {
            Some(progress) => {
                if progress.completed_units() > MAX_SAFE_COUNT {
                    return Err(ServiceError::InvalidRequest(
                        "completed units exceeds the safe integer range",
                    ));
                }
                if progress.total_units() != unit.progress_total
                    || progress.completed_units() < lease.progress_completed
                {
                    return Err(ServiceError::ProgressConflict);
                }
                (
                    progress.completed_units(),
                    progress
                        .rate()
                        .map(cloudlease_queue::WorkRate::units_per_second),
                )
            }
            None => (lease.progress_completed, lease.rate_per_second),
        };

        let expires_at = self.lease_expiry(&queue.policy)?;
        lease.expires_at = expires_at;
        lease.last_observed_at = self.now;
        lease.progress_completed = progress_completed;
        lease.rate_per_second = rate;
        lease.last_mutation_id = Some(request.mutation_id.clone());
        self.store.put_lease(&lease)?;
        self.touch_worker(&request.lease.worker_id, &request.mutation_id)?;
        self.record_mutation(
            &request.mutation_id,
            MutationOperation::Renew,
            digest,
            expires_at.to_string(),
        )?;

        Ok(WorkResult::Renewed(RenewalOutcome {
            mutation_id: request.mutation_id.clone(),
            expires_at_unix_seconds: expires_at,
            queue_cancelled: false,
        }))
    }

    /// Accepts the one immutable result for a leased unit
    pub(super) fn complete(
        &mut self,
        request: &CompleteLeaseRequest,
    ) -> Result<WorkResult, ServiceError> {
        let mut lease = self.owned_lease(&request.lease)?;
        let digest = mutation_request_digest(
            MutationOperation::Complete,
            &(
                request.lease.lease_id,
                &request.lease.worker_id,
                &request.lease.unit_id,
                &request.result_digest,
            ),
        )?;
        if let Some(outcome) =
            self.replay(&request.mutation_id, MutationOperation::Complete, &digest)?
        {
            return Ok(accepted_completion(
                request,
                decode_result_digest(&outcome)?,
                true,
            ));
        }
        if lease.status == LeaseStatus::Completed {
            if lease.result_digest.as_ref() != Some(&request.result_digest) {
                return Err(ServiceError::ResultConflict);
            }
            return Ok(accepted_completion(
                request,
                request.result_digest.clone(),
                true,
            ));
        }
        self.require_live_lease(&lease)?;

        let mut queue = self.require_queue()?;
        if queue.state != QueueState::Active {
            return Err(ServiceError::QueueClosed);
        }
        let retained = retained_result(
            queue.policy.result_policy,
            request.result.as_ref(),
            &request.result_digest,
        )?;
        let mut unit = self.require_leased_unit(&lease)?;

        unit.state = WorkUnitState::Completed;
        unit.active_lease_id = None;
        unit.result_digest = Some(request.result_digest.clone());
        unit.result = retained;
        unit.failure_category = None;
        unit.failure_reason = None;
        unit.updated_at = self.now;
        self.store.put_unit(&unit)?;

        lease.status = LeaseStatus::Completed;
        lease.result_digest = Some(request.result_digest.clone());
        lease.last_mutation_id = Some(request.mutation_id.clone());
        lease.finished_at = Some(self.now);
        self.store.put_lease(&lease)?;

        self.append_event(NewUnitEvent {
            unit_id: &unit.unit_id,
            lease_id: Some(lease.lease_id),
            kind: UnitEventKind::Completed,
            observed_at: self.now,
            detail: Some(request.result_digest.to_string()),
        })?;
        self.touch_worker(&request.lease.worker_id, &request.mutation_id)?;
        self.record_mutation(
            &request.mutation_id,
            MutationOperation::Complete,
            digest,
            request.result_digest.to_string(),
        )?;
        self.refresh_queue_state(&mut queue)?;

        Ok(accepted_completion(
            request,
            request.result_digest.clone(),
            false,
        ))
    }

    /// Records one typed worker failure and applies the immutable retry policy
    pub(super) fn fail(&mut self, request: &FailLeaseRequest) -> Result<WorkResult, ServiceError> {
        let mut lease = self.owned_lease(&request.lease)?;
        let digest = mutation_request_digest(
            MutationOperation::Fail,
            &(
                request.lease.lease_id,
                &request.lease.worker_id,
                &request.lease.unit_id,
                request.category,
                &request.reason,
            ),
        )?;
        if let Some(outcome) =
            self.replay(&request.mutation_id, MutationOperation::Fail, &digest)?
        {
            return Ok(WorkResult::Failed(FailureOutcome {
                mutation_id: request.mutation_id.clone(),
                unit_state: parse_unit_state(&outcome)?,
            }));
        }
        if matches!(
            lease.status,
            LeaseStatus::Failed | LeaseStatus::RetryableFailed
        ) {
            return self.replay_failed_lease(request, &lease);
        }
        self.require_live_lease(&lease)?;

        let mut queue = self.require_queue()?;
        if matches!(queue.state, QueueState::Cancelling | QueueState::Cancelled) {
            self.cancel_active_lease(&mut lease, "queue cancelled")?;
            self.refresh_queue_state(&mut queue)?;
            return Ok(WorkResult::Failed(FailureOutcome {
                mutation_id: request.mutation_id.clone(),
                unit_state: WorkUnitState::Cancelled,
            }));
        }
        let mut unit = self.require_leased_unit(&lease)?;

        let retry = queue.state == QueueState::Active
            && queue.policy.retry_policy.retries(request.category)
            && lease.attempt < u64::from(queue.policy.retry_policy.max_attempts())
            && queue.policy.deadline_unix_seconds > self.now;
        let unit_state = if retry {
            WorkUnitState::Pending
        } else {
            WorkUnitState::Failed
        };

        unit.state = unit_state;
        unit.active_lease_id = None;
        unit.failure_category = Some(request.category);
        unit.failure_reason = Some(request.reason.as_str().to_owned());
        unit.updated_at = self.now;
        self.store.put_unit(&unit)?;

        lease.status = if retry {
            LeaseStatus::RetryableFailed
        } else {
            LeaseStatus::Failed
        };
        lease.failure_category = Some(request.category);
        lease.failure_reason = Some(request.reason.as_str().to_owned());
        lease.last_mutation_id = Some(request.mutation_id.clone());
        lease.finished_at = Some(self.now);
        self.store.put_lease(&lease)?;

        self.append_event(NewUnitEvent {
            unit_id: &unit.unit_id,
            lease_id: Some(lease.lease_id),
            kind: if retry {
                UnitEventKind::FailedRetryable
            } else {
                UnitEventKind::FailedTerminal
            },
            observed_at: self.now,
            detail: Some(format!(
                "{}: {}",
                failure_category_label(request.category),
                request.reason
            )),
        })?;
        self.touch_worker(&request.lease.worker_id, &request.mutation_id)?;
        self.record_mutation(
            &request.mutation_id,
            MutationOperation::Fail,
            digest,
            unit_state_label(unit_state),
        )?;
        self.refresh_queue_state(&mut queue)?;

        Ok(WorkResult::Failed(FailureOutcome {
            mutation_id: request.mutation_id.clone(),
            unit_state,
        }))
    }

    /// Returns the lease named by a request, once its full identity matches
    fn owned_lease(&self, identity: &ActiveLeaseIdentity) -> Result<LeaseRow, ServiceError> {
        let lease = self.require_lease(identity.lease_id)?;
        if lease.worker_id != identity.worker_id {
            return Err(ServiceError::LeaseMismatch);
        }
        if lease.unit_id != identity.unit_id {
            return Err(ServiceError::LeaseMismatch);
        }
        Ok(lease)
    }

    fn require_live_lease(&self, lease: &LeaseRow) -> Result<(), ServiceError> {
        if lease.status != LeaseStatus::Active || lease.expires_at <= self.now {
            return Err(ServiceError::LeaseExpired);
        }
        Ok(())
    }

    /// Returns the unit a lease still owns
    fn require_leased_unit(&self, lease: &LeaseRow) -> Result<UnitRow, ServiceError> {
        let unit = self.require_owned_unit(&lease.unit_id)?;
        check_ownership(&UnitLease::from(&unit), lease)?;
        Ok(unit)
    }

    /// Answers a repeated failure delivery from the stored lease outcome
    fn replay_failed_lease(
        &self,
        request: &FailLeaseRequest,
        lease: &LeaseRow,
    ) -> Result<WorkResult, ServiceError> {
        let same = lease.failure_category == Some(request.category)
            && lease.failure_reason.as_deref() == Some(request.reason.as_str());
        if !same {
            return Err(ServiceError::MutationConflict);
        }
        Ok(WorkResult::Failed(FailureOutcome {
            mutation_id: request.mutation_id.clone(),
            unit_state: if lease.status == LeaseStatus::RetryableFailed {
                WorkUnitState::Pending
            } else {
                WorkUnitState::Failed
            },
        }))
    }
}

fn check_ownership(unit: &UnitLease, lease: &LeaseRow) -> Result<(), ServiceError> {
    if unit.state != WorkUnitState::Leased || unit.active_lease_id != Some(lease.lease_id) {
        return Err(ServiceError::LeaseExpired);
    }
    Ok(())
}

fn accepted_completion(
    request: &CompleteLeaseRequest,
    result_digest: WorkPayloadDigest,
    already_accepted: bool,
) -> WorkResult {
    WorkResult::Completed(CompletionOutcome {
        mutation_id: request.mutation_id.clone(),
        result_digest,
        already_accepted,
    })
}

/// Validates an optional result body against the queue policy
///
/// The exact wire JSON is retained because its bytes, including whitespace and
/// key order, are what the accepted digest identifies.
fn retained_result(
    policy: ResultPolicy,
    result: Option<&WorkResultBody>,
    digest: &WorkPayloadDigest,
) -> Result<Option<String>, ServiceError> {
    let Some(result) = result else {
        return Ok(None);
    };
    let ResultPolicy::RetainJson { max_bytes } = policy else {
        return Err(ServiceError::ResultRejected(
            "queue retains result digests only",
        ));
    };
    let json = result.raw_json();
    if json.len() > max_bytes.get() as usize {
        return Err(ServiceError::ResultRejected("retained result is too large"));
    }
    if WorkPayloadDigest::digest(json) != *digest {
        return Err(ServiceError::ResultRejected(
            "retained result does not match its digest",
        ));
    }
    Ok(Some(json.to_owned()))
}
