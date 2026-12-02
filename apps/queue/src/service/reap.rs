//! Lease expiry, queue deadline enforcement, and alarm scheduling
//!
//! Reaping is driven by durable conditions rather than by the caller, so
//! running it twice for the same instant changes nothing. That makes it safe
//! for the at-least-once Durable Object alarm and for the claim path, which
//! reaps before it looks for eligible work.

use cloudlease_queue::{QueueRequest, QueueState, WorkFailureCategory, WorkUnitState};

use super::{
    MUTATION_RETENTION_SECONDS, QueueService, RETAINED_OBSERVABILITY_SECONDS, ServiceError,
};
use crate::store::{LeaseStatus, NewUnitEvent, QueueRow, QueueStore, UnitEventKind};

/// Category recorded when a lease outlives its expiry
const EXPIRY_CATEGORY: WorkFailureCategory = WorkFailureCategory::WorkerUnavailable;
const EXPIRY_REASON: &str = "lease expired";
const DEADLINE_CATEGORY: WorkFailureCategory = WorkFailureCategory::DeadlineExceeded;
const DEADLINE_REASON: &str = "queue deadline elapsed";

impl<S: QueueStore + ?Sized> QueueService<'_, S> {
    /// Applies expiry and deadline policy, then reports the reaped lease count
    pub fn reap_expired(&mut self) -> Result<u64, ServiceError> {
        let mut queue = self.require_queue()?;
        let reaped = self.reap_with_queue(&mut queue)?;
        let retention = mutation_retention_seconds(&queue.request);
        self.store
            .prune_renew_mutations(self.now.saturating_sub(retention))?;
        if queue.request.required_capability.is_some() {
            self.store.prune_expired_worker_admissions(self.now)?;
        }
        self.purge_stale_observability(&queue)?;
        Ok(reaped)
    }

    /// Drops worker telemetry and logs once a terminal queue outlives its window
    ///
    /// Nothing else deletes these rows, so without this a finished queue would
    /// hold its observability for the whole life of the Durable Object.
    fn purge_stale_observability(&mut self, queue: &QueueRow) -> Result<(), ServiceError> {
        if !queue.state.is_terminal()
            || self.now < observability_purge_at(queue)
            || !self.store.has_worker_observability()?
        {
            return Ok(());
        }
        self.store.clear_worker_observability()?;
        Ok(())
    }

    /// Reaps using a queue row the caller continues to observe
    pub(super) fn reap_with_queue(&mut self, queue: &mut QueueRow) -> Result<u64, ServiceError> {
        let deadline_elapsed = queue.request.deadline_unix_seconds <= self.now;
        if deadline_elapsed {
            self.fail_pending_units_at_deadline()?;
        }
        let reaped = self.expire_leases(queue, deadline_elapsed)?;

        if deadline_elapsed && !queue.state.is_terminal() {
            queue.state = QueueState::DeadlineExceeded;
            queue.updated_at = self.now;
            self.store.put_queue(queue)?;
        } else {
            self.refresh_queue_state(queue)?;
        }
        Ok(reaped)
    }

    fn fail_pending_units_at_deadline(&mut self) -> Result<(), ServiceError> {
        for mut unit in self.store.units_in_state(WorkUnitState::Pending)? {
            unit.state = WorkUnitState::Failed;
            unit.failure_category = Some(DEADLINE_CATEGORY);
            unit.failure_reason = Some(DEADLINE_REASON.to_owned());
            unit.updated_at = self.now;
            self.store.put_unit(&unit)?;
            self.append_event(NewUnitEvent {
                unit_id: &unit.unit_id,
                lease_id: None,
                kind: UnitEventKind::DeadlineFailed,
                observed_at: self.now,
                detail: None,
            })?;
        }
        Ok(())
    }

    /// Ends every lease that is due, or every active lease past the deadline
    fn expire_leases(
        &mut self,
        queue: &QueueRow,
        deadline_elapsed: bool,
    ) -> Result<u64, ServiceError> {
        let due = if deadline_elapsed {
            self.store.active_leases()?
        } else {
            self.store.expired_active_leases(self.now)?
        };
        let cancelling = queue.state == QueueState::Cancelling;
        let max_attempts = u64::from(queue.request.retry_policy.max_attempts());

        let mut reaped = 0;
        for mut lease in due {
            let mut unit = self.require_owned_unit(&lease.unit_id)?;
            if unit.active_lease_id != Some(lease.lease_id) {
                // the unit already moved on, so the lease row is stale history;
                // close it rather than leave an active row that would keep
                // counting against the claim ceiling and holding the alarm open
                lease.status = LeaseStatus::Expired;
                lease.finished_at = Some(self.now);
                self.store.put_lease(&lease)?;
                continue;
            }
            let retry = !deadline_elapsed && !cancelling && lease.attempt < max_attempts;
            let category = if deadline_elapsed {
                DEADLINE_CATEGORY
            } else {
                EXPIRY_CATEGORY
            };
            let reason = if deadline_elapsed {
                DEADLINE_REASON
            } else {
                EXPIRY_REASON
            };

            unit.state = match (cancelling, retry) {
                (true, _) => WorkUnitState::Cancelled,
                (false, true) => WorkUnitState::Pending,
                (false, false) => WorkUnitState::Failed,
            };
            unit.active_lease_id = None;
            unit.failure_category = (unit.state != WorkUnitState::Cancelled).then_some(category);
            unit.failure_reason =
                (unit.state != WorkUnitState::Cancelled).then(|| reason.to_owned());
            unit.updated_at = self.now;
            self.store.put_unit(&unit)?;

            lease.status = if cancelling {
                LeaseStatus::Cancelled
            } else {
                LeaseStatus::Expired
            };
            lease.failure_category = Some(category);
            lease.failure_reason = Some(reason.to_owned());
            lease.finished_at = Some(self.now);
            self.store.put_lease(&lease)?;

            self.append_event(NewUnitEvent {
                unit_id: &lease.unit_id,
                lease_id: Some(lease.lease_id),
                kind: if retry {
                    UnitEventKind::LeaseExpiredRequeued
                } else {
                    UnitEventKind::LeaseExpiredTerminal
                },
                observed_at: self.now,
                detail: None,
            })?;
            reaped += 1;
        }
        Ok(reaped)
    }

    /// Returns the instant at which durable state next needs attention
    ///
    /// The queue deadline, active leases, worker admissions, and the retention
    /// window of a terminal queue's observability are the only durable values
    /// that become due without a request
    pub fn alarm_target(&self) -> Result<Option<i64>, ServiceError> {
        let Some(queue) = self.store.queue()? else {
            return Ok(None);
        };
        let queue_target = if queue.state.is_terminal() {
            None
        } else {
            Some(
                self.store
                    .earliest_active_lease_expiry()?
                    .map_or(queue.request.deadline_unix_seconds, |expiry| {
                        expiry.min(queue.request.deadline_unix_seconds)
                    }),
            )
        };
        let admission_target = if queue.request.required_capability.is_some() {
            self.store.earliest_worker_admission_expiry()?
        } else {
            None
        };
        // once the purge runs there is nothing left to schedule, so a terminal
        // object goes quiet instead of rearming forever
        let observability_target = (queue.state.is_terminal()
            && self.store.has_worker_observability()?)
        .then(|| observability_purge_at(&queue));

        Ok([queue_target, admission_target, observability_target]
            .into_iter()
            .flatten()
            .min())
    }
}

/// Returns when a terminal queue's telemetry and logs stop being retained
fn observability_purge_at(queue: &QueueRow) -> i64 {
    queue
        .updated_at
        .saturating_add(RETAINED_OBSERVABILITY_SECONDS)
}

/// Returns how long renewal replay records must outlive the renewals they answer
///
/// A renewal can be redelivered at any point in the lease it renewed, and a
/// lease may run far longer than the flat retention floor, so the window scales
/// with the queue's lease duration. Two lease durations covers the renewal and
/// the delivery that follows it.
fn mutation_retention_seconds(request: &QueueRequest) -> i64 {
    let leases = i64::from(request.lease_duration_seconds.get()).saturating_mul(2);
    MUTATION_RETENTION_SECONDS.max(leases)
}
