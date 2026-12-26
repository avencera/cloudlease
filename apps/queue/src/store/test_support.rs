//! An in-memory [`QueueStore`] that runs the transitions on the host
//!
//! Ordering and filtering here match the SQL in [`super::sqlite`] statement for
//! statement, so a transition test exercises the same selection rules the
//! Durable Object uses.

use std::{cmp::Reverse, collections::BTreeMap};

use cloudlease_queue::{
    LeaseId, MutationId, QueueClaimMode, QueueRequest, QueueState, RequestDigest, WorkUnitEvent,
    WorkUnitId, WorkUnitState, WorkerCredentialHash, WorkerId,
};

use super::{
    CompletedUnitResultHeader, CompletedUnitResultRow, LeaseRow, LeaseStatus,
    ManagedWorkerAdmissionRow, ManagedWorkerLeaseActivity, MutationOperation, MutationRow,
    NewUnitEvent, QueueControlRow, QueueRow, QueueStore, QueueWorkerSource, StoreError, UnitLease,
    UnitRow, UnitStats, UnitSummaryLeaseRow, UnitSummaryRow, WorkerAdmissionRow, WorkerLeaseStats,
    WorkerLogRow, WorkerRow, WorkerTelemetryRow,
};

/// Durable queue state held in memory for one queue
#[derive(Default)]
pub struct MemoryQueueStore {
    queue: Option<(QueueRow, QueueRequest)>,
    units: BTreeMap<WorkUnitId, UnitRow>,
    leases: BTreeMap<LeaseId, LeaseRow>,
    mutations: BTreeMap<MutationId, MutationRow>,
    workers: BTreeMap<WorkerId, WorkerRow>,
    worker_telemetry: BTreeMap<WorkerId, WorkerTelemetryRow>,
    worker_logs: Vec<WorkerLogRow>,
    worker_admissions: BTreeMap<WorkerId, WorkerAdmissionRow>,
    managed_worker_admissions: BTreeMap<WorkerId, ManagedWorkerAdmissionRow>,
    events: Vec<(WorkUnitId, WorkUnitEvent)>,
}

impl MemoryQueueStore {
    /// Creates an empty store, as an object holds before initialization
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the number of retained replay records
    #[must_use]
    pub fn mutation_count(&self) -> usize {
        self.mutations.len()
    }

    /// Returns every event kind recorded for one unit, in sequence order
    #[must_use]
    pub fn event_kinds(&self, unit_id: &WorkUnitId) -> Vec<String> {
        self.events
            .iter()
            .filter(|(unit, _)| unit == unit_id)
            .map(|(_, event)| event.kind.clone())
            .collect()
    }

    fn ordered_units(&self) -> Vec<UnitRow> {
        let mut units: Vec<_> = self.units.values().cloned().collect();
        units.sort_by_key(|unit| unit.ordinal);
        units
    }
}

impl QueueStore for MemoryQueueStore {
    fn queue(&self) -> Result<Option<QueueRow>, StoreError> {
        Ok(self.queue.as_ref().map(|(row, _)| row.clone()))
    }

    fn create_queue(
        &mut self,
        request: &QueueRequest,
        digest: RequestDigest,
        source: &QueueWorkerSource,
        now: i64,
    ) -> Result<(), StoreError> {
        let row = QueueRow {
            queue_id: request.queue_id.clone(),
            request_digest: digest,
            policy: request.into(),
            controls: QueueControlRow {
                max_active_leases: request.max_active_leases,
                claim_mode: QueueClaimMode::Open,
            },
            state: QueueState::Active,
            worker_source: source.clone(),
            created_at: now,
            updated_at: now,
        };
        self.queue = Some((row, request.clone()));
        Ok(())
    }

    fn queue_request(&self, queue: &QueueRow) -> Result<QueueRequest, StoreError> {
        self.queue
            .as_ref()
            .filter(|(row, _)| row.request_digest == queue.request_digest)
            .map(|(_, request)| request.clone())
            .ok_or(StoreError::Corrupt("missing queue request"))
    }

    fn put_queue(&mut self, queue: &QueueRow) -> Result<(), StoreError> {
        self.queue
            .as_mut()
            .ok_or(StoreError::Corrupt("missing queue"))?
            .0 = queue.clone();
        Ok(())
    }

    fn unit(&self, unit_id: &WorkUnitId) -> Result<Option<UnitRow>, StoreError> {
        Ok(self.units.get(unit_id).cloned())
    }

    fn units(&self) -> Result<Vec<UnitRow>, StoreError> {
        Ok(self.ordered_units())
    }

    fn unit_lease(&self, id: &WorkUnitId) -> Result<Option<UnitLease>, StoreError> {
        Ok(self.units.get(id).map(UnitLease::from))
    }

    fn cancel_unit(&mut self, id: &WorkUnitId, lease: LeaseId, now: i64) -> Result<(), StoreError> {
        if let Some(unit) = self
            .units
            .get_mut(id)
            .filter(|unit| unit.active_lease_id == Some(lease))
        {
            unit.state = WorkUnitState::Cancelled;
            unit.active_lease_id = None;
            unit.updated_at = now;
        }
        Ok(())
    }

    fn remaining_progress(&self) -> Result<u64, StoreError> {
        Ok(self
            .units
            .values()
            .map(|unit| {
                let total = unit.progress_total.map_or(0, |n| n.get());
                match unit.state {
                    WorkUnitState::Pending => total,
                    WorkUnitState::Leased => {
                        let completed = unit
                            .active_lease_id
                            .and_then(|id| self.leases.get(&id))
                            .filter(|lease| lease.status == LeaseStatus::Active)
                            .map_or(0, |lease| lease.progress_completed);
                        total.saturating_sub(completed)
                    }
                    _ => 0,
                }
            })
            .fold(0, u64::saturating_add))
    }

    fn unit_stats(&self) -> Result<Vec<UnitStats>, StoreError> {
        let mut groups = Vec::<UnitStats>::new();
        for unit in self.units.values() {
            let group = match groups.iter_mut().find(|group| group.state == unit.state) {
                Some(group) => group,
                None => {
                    groups.push(UnitStats {
                        state: unit.state,
                        count: 0,
                        attempt_count: 0,
                        reschedule_count: 0,
                    });
                    groups.last_mut().unwrap()
                }
            };
            group.count += 1;
            group.attempt_count += unit.attempt_count;
            group.reschedule_count += unit.attempt_count.saturating_sub(1);
        }
        Ok(groups)
    }

    fn unit_summary_page(
        &self,
        states: Option<&[WorkUnitState]>,
        after_ordinal: Option<u64>,
        limit: u16,
    ) -> Result<Vec<UnitSummaryRow>, StoreError> {
        self.ordered_units()
            .into_iter()
            .filter(|unit| after_ordinal.is_none_or(|after| unit.ordinal > after))
            .filter(|unit| states.is_none_or(|states| states.contains(&unit.state)))
            .take(usize::from(limit) + 1)
            .map(|unit| {
                let active_lease = unit
                    .active_lease_id
                    .and_then(|lease_id| self.leases.get(&lease_id))
                    .filter(|lease| lease.status == LeaseStatus::Active)
                    .map(|lease| UnitSummaryLeaseRow {
                        lease_id: lease.lease_id,
                        worker_id: lease.worker_id.clone(),
                        progress_completed: lease.progress_completed,
                        rate_per_second: lease.rate_per_second,
                    });

                Ok(UnitSummaryRow {
                    unit_id: unit.unit_id,
                    ordinal: unit.ordinal,
                    state: unit.state,
                    attempt_count: unit.attempt_count,
                    progress_total: unit.progress_total,
                    result_digest: unit.result_digest,
                    failure_category: unit.failure_category,
                    failure_reason: unit.failure_reason,
                    updated_at: unit.updated_at,
                    active_lease,
                })
            })
            .collect()
    }

    fn completed_unit_result_headers(
        &self,
        after_ordinal: Option<u64>,
        limit: u16,
    ) -> Result<Vec<CompletedUnitResultHeader>, StoreError> {
        self.ordered_units()
            .into_iter()
            .filter(|unit| unit.state == WorkUnitState::Completed)
            .filter(|unit| after_ordinal.is_none_or(|after| unit.ordinal > after))
            .take(usize::from(limit) + 1)
            .map(|unit| {
                Ok(CompletedUnitResultHeader {
                    unit_id: unit.unit_id,
                    ordinal: unit.ordinal,
                    result_digest: unit
                        .result_digest
                        .ok_or(StoreError::Corrupt("completed unit has no result digest"))?,
                    result_length: unit.result.as_ref().map(|result| result.len() as u64),
                })
            })
            .collect()
    }

    fn completed_unit_results(
        &self,
        after_ordinal: Option<u64>,
        through_ordinal: u64,
    ) -> Result<Vec<CompletedUnitResultRow>, StoreError> {
        self.ordered_units()
            .into_iter()
            .filter(|unit| unit.state == WorkUnitState::Completed)
            .filter(|unit| after_ordinal.is_none_or(|after| unit.ordinal > after))
            .filter(|unit| unit.ordinal <= through_ordinal)
            .map(|unit| {
                Ok(CompletedUnitResultRow {
                    unit_id: unit.unit_id,
                    ordinal: unit.ordinal,
                    result_digest: unit
                        .result_digest
                        .ok_or(StoreError::Corrupt("completed unit has no result digest"))?,
                    result: unit.result,
                })
            })
            .collect()
    }

    fn units_in_state(&self, state: WorkUnitState) -> Result<Vec<UnitRow>, StoreError> {
        Ok(self
            .ordered_units()
            .into_iter()
            .filter(|unit| unit.state == state)
            .collect())
    }

    fn next_claimable_unit(&self) -> Result<Option<UnitRow>, StoreError> {
        let mut pending: Vec<_> = self
            .units
            .values()
            .filter(|unit| unit.state == WorkUnitState::Pending)
            .collect();
        pending.sort_by_key(|unit| (Reverse(unit.attempt_count), unit.ordinal));
        Ok(pending.first().map(|unit| (*unit).clone()))
    }

    fn put_unit(&mut self, unit: &UnitRow) -> Result<(), StoreError> {
        self.units.insert(unit.unit_id.clone(), unit.clone());
        Ok(())
    }

    fn lease(&self, lease_id: LeaseId) -> Result<Option<LeaseRow>, StoreError> {
        Ok(self.leases.get(&lease_id).cloned())
    }

    fn lease_by_claim(
        &self,
        worker_id: &WorkerId,
        mutation_id: &MutationId,
    ) -> Result<Option<LeaseRow>, StoreError> {
        Ok(self
            .leases
            .values()
            .find(|lease| lease.worker_id == *worker_id && lease.claim_mutation_id == *mutation_id)
            .cloned())
    }

    fn active_leases(&self) -> Result<Vec<LeaseRow>, StoreError> {
        Ok(self
            .leases
            .values()
            .filter(|lease| lease.status == LeaseStatus::Active)
            .cloned()
            .collect())
    }

    fn active_lease_count(&self) -> Result<u64, StoreError> {
        Ok(self
            .leases
            .values()
            .filter(|lease| lease.status == LeaseStatus::Active)
            .count() as u64)
    }

    fn expired_active_leases(&self, now: i64) -> Result<Vec<LeaseRow>, StoreError> {
        Ok(self
            .leases
            .values()
            .filter(|lease| lease.status == LeaseStatus::Active && lease.expires_at <= now)
            .cloned()
            .collect())
    }

    fn earliest_active_lease_expiry(&self) -> Result<Option<i64>, StoreError> {
        Ok(self
            .leases
            .values()
            .filter(|lease| lease.status == LeaseStatus::Active)
            .map(|lease| lease.expires_at)
            .min())
    }

    fn put_lease(&mut self, lease: &LeaseRow) -> Result<(), StoreError> {
        self.leases.insert(lease.lease_id, lease.clone());
        Ok(())
    }

    fn mutation(&self, mutation_id: &MutationId) -> Result<Option<MutationRow>, StoreError> {
        Ok(self.mutations.get(mutation_id).cloned())
    }

    fn put_mutation(&mut self, mutation: &MutationRow) -> Result<(), StoreError> {
        self.mutations
            .insert(mutation.mutation_id.clone(), mutation.clone());
        Ok(())
    }

    fn prune_renew_mutations(&mut self, before: i64) -> Result<(), StoreError> {
        self.mutations
            .retain(|_, row| row.operation != MutationOperation::Renew || row.created_at >= before);
        Ok(())
    }

    fn worker(&self, worker_id: &WorkerId) -> Result<Option<WorkerRow>, StoreError> {
        Ok(self.workers.get(worker_id).cloned())
    }

    fn workers(&self) -> Result<Vec<WorkerRow>, StoreError> {
        Ok(self.workers.values().cloned().collect())
    }

    fn put_worker(&mut self, worker: &WorkerRow) -> Result<(), StoreError> {
        self.workers
            .insert(worker.worker_id.clone(), worker.clone());
        Ok(())
    }

    fn put_worker_telemetry(&mut self, row: &WorkerTelemetryRow) -> Result<(), StoreError> {
        self.worker_telemetry
            .insert(row.worker_id.clone(), row.clone());
        Ok(())
    }

    fn worker_telemetry(&self) -> Result<Vec<WorkerTelemetryRow>, StoreError> {
        Ok(self.worker_telemetry.values().cloned().collect())
    }

    fn append_worker_logs(&mut self, lines: &[WorkerLogRow]) -> Result<(), StoreError> {
        for line in lines {
            let exists = self
                .worker_logs
                .iter()
                .any(|row| row.worker_id == line.worker_id && row.sequence == line.sequence);
            if !exists {
                self.worker_logs.push(line.clone());
            }
        }
        Ok(())
    }

    fn prune_worker_logs(
        &mut self,
        worker_id: &WorkerId,
        keep_rows: u64,
    ) -> Result<(), StoreError> {
        let mut sequences: Vec<u64> = self
            .worker_logs
            .iter()
            .filter(|row| row.worker_id == *worker_id)
            .map(|row| row.sequence)
            .collect();
        let Some(keep_rows) = usize::try_from(keep_rows)
            .ok()
            .filter(|keep_rows| sequences.len() > *keep_rows)
        else {
            return Ok(());
        };
        sequences.sort_unstable();
        let oldest_kept = sequences[sequences.len() - keep_rows];
        self.worker_logs
            .retain(|row| row.worker_id != *worker_id || row.sequence >= oldest_kept);
        Ok(())
    }

    fn worker_logs(
        &self,
        worker_id: &WorkerId,
        after_sequence: u64,
        limit: u16,
    ) -> Result<Vec<WorkerLogRow>, StoreError> {
        let mut lines: Vec<WorkerLogRow> = self
            .worker_logs
            .iter()
            .filter(|row| row.worker_id == *worker_id && row.sequence > after_sequence)
            .cloned()
            .collect();
        lines.sort_by_key(|row| row.sequence);
        lines.truncate(usize::from(limit));
        Ok(lines)
    }

    fn has_worker_observability(&self) -> Result<bool, StoreError> {
        Ok(!self.worker_telemetry.is_empty() || !self.worker_logs.is_empty())
    }

    fn clear_worker_observability(&mut self) -> Result<(), StoreError> {
        self.worker_telemetry.clear();
        self.worker_logs.clear();
        Ok(())
    }

    fn worker_lease_stats(&self) -> Result<Vec<WorkerLeaseStats>, StoreError> {
        let mut stats: Vec<WorkerLeaseStats> = Vec::new();
        for lease in self.leases.values() {
            let entry = match stats
                .iter_mut()
                .find(|entry| entry.worker_id == lease.worker_id)
            {
                Some(entry) => entry,
                None => {
                    stats.push(WorkerLeaseStats {
                        worker_id: lease.worker_id.clone(),
                        failed: 0,
                        retryable_failed: 0,
                        expired: 0,
                    });
                    stats.last_mut().expect("row was just pushed")
                }
            };
            match lease.status {
                LeaseStatus::Failed => entry.failed += 1,
                LeaseStatus::RetryableFailed => entry.retryable_failed += 1,
                LeaseStatus::Expired => entry.expired += 1,
                LeaseStatus::Active | LeaseStatus::Completed | LeaseStatus::Cancelled => {}
            }
        }
        Ok(stats)
    }

    fn worker_admission(
        &self,
        worker_id: &WorkerId,
    ) -> Result<Option<WorkerAdmissionRow>, StoreError> {
        Ok(self.worker_admissions.get(worker_id).cloned())
    }

    fn put_worker_admission(&mut self, admission: &WorkerAdmissionRow) -> Result<(), StoreError> {
        self.worker_admissions
            .insert(admission.worker_id.clone(), admission.clone());
        Ok(())
    }

    fn delete_worker_admission(&mut self, worker_id: &WorkerId) -> Result<(), StoreError> {
        self.worker_admissions.remove(worker_id);
        Ok(())
    }

    fn prune_expired_worker_admissions(&mut self, now: i64) -> Result<(), StoreError> {
        self.worker_admissions
            .retain(|_, admission| admission.expires_at > now);
        Ok(())
    }

    fn earliest_worker_admission_expiry(&self) -> Result<Option<i64>, StoreError> {
        Ok(self
            .worker_admissions
            .values()
            .map(|admission| admission.expires_at)
            .min())
    }

    fn managed_worker_admission(
        &self,
        worker_id: &WorkerId,
    ) -> Result<Option<ManagedWorkerAdmissionRow>, StoreError> {
        Ok(self.managed_worker_admissions.get(worker_id).cloned())
    }

    fn managed_worker_admissions(&self) -> Result<Vec<ManagedWorkerAdmissionRow>, StoreError> {
        Ok(self.managed_worker_admissions.values().cloned().collect())
    }

    fn managed_worker_admission_by_credential(
        &self,
        credential_hash: WorkerCredentialHash,
    ) -> Result<Option<ManagedWorkerAdmissionRow>, StoreError> {
        Ok(self
            .managed_worker_admissions
            .values()
            .find(|admission| admission.state.credential_hash() == Some(credential_hash))
            .cloned())
    }

    fn put_managed_worker_admission(
        &mut self,
        admission: &ManagedWorkerAdmissionRow,
    ) -> Result<(), StoreError> {
        self.managed_worker_admissions
            .insert(admission.claims.worker_id.clone(), admission.clone());
        Ok(())
    }

    fn managed_worker_lease_activity(
        &self,
        worker_id: &WorkerId,
    ) -> Result<ManagedWorkerLeaseActivity, StoreError> {
        if self
            .leases
            .values()
            .any(|lease| lease.worker_id == *worker_id && lease.status == LeaseStatus::Active)
        {
            return Ok(ManagedWorkerLeaseActivity::Leased);
        }
        let latest_finished_at = self
            .leases
            .values()
            .filter(|lease| lease.worker_id == *worker_id)
            .filter_map(|lease| lease.finished_at)
            .max();
        Ok(ManagedWorkerLeaseActivity::Idle { latest_finished_at })
    }

    fn delete_managed_worker_admission(&mut self, worker_id: &WorkerId) -> Result<(), StoreError> {
        self.managed_worker_admissions.remove(worker_id);
        Ok(())
    }

    fn append_unit_event(&mut self, event: NewUnitEvent<'_>) -> Result<u64, StoreError> {
        let sequence = self.events.len() as u64 + 1;
        self.events.push((
            event.unit_id.clone(),
            WorkUnitEvent {
                sequence,
                lease_id: event.lease_id,
                kind: event.kind.as_str().to_owned(),
                observed_at_unix_seconds: event.observed_at,
                detail: event.detail,
            },
        ));
        Ok(sequence)
    }

    fn unit_events(
        &self,
        unit_id: &WorkUnitId,
        after_sequence: u64,
        limit: u16,
    ) -> Result<Vec<WorkUnitEvent>, StoreError> {
        Ok(self
            .events
            .iter()
            .filter(|(unit, event)| unit == unit_id && event.sequence > after_sequence)
            .map(|(_, event)| event.clone())
            .take(usize::from(limit))
            .collect())
    }
}
