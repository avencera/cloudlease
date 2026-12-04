//! Operator cancellation, requeue, and the read-only queue views

use cloudlease_queue::protocol::SetQueueClaimModeRequest;
use cloudlease_queue::{
    CancelQueueRequest, CompletedUnitResult, MAX_UNIT_RESULT_PAGE_BYTES, MaxActiveLeasesSetOutcome,
    MaximumActiveLeases, MutationReceipt, QueueClaimControl, QueueClaimMode,
    QueueClaimModeSetOutcome, QueueControls, QueueOverviewStatus, QueueRequeueEligibility,
    QueueState, QueueSummary, RequeueClosedReason, RequeueEligibility, RequeueOutcome,
    RequeueWorkUnitsRequest, SetMaxActiveLeasesRequest, UnitInspectionRequest, UnitResultPage,
    UnitResultsRequest, UnitSummariesRequest, UnitSummaryPage, WorkProgress, WorkRate, WorkResult,
    WorkUnitFailure, WorkUnitInspection, WorkUnitState, WorkUnitSummary, WorkUnitSummaryStatus,
    WorkerState, WorkerSummary,
};

use super::{
    MAX_SAFE_COUNT, MutationOperation, QueueService, ServiceError, claim_mode_label,
    decode_outcome, mutation_request_digest, parse_claim_mode, queue_state_label,
};
use crate::store::{NewUnitEvent, QueueRow, QueueStore, QueueWorkerSource, UnitEventKind};

/// Decides whether a requeue may reopen work in one queue at `now`
///
/// The requeue mutation and the eligibility route both answer from here, so the
/// dashboard offers requeue exactly when the mutation would accept it.
fn requeue_eligibility(queue: &QueueRow, now: i64) -> RequeueEligibility {
    // a cancelled queue never reopens
    if matches!(queue.state, QueueState::Cancelling | QueueState::Cancelled) {
        return RequeueEligibility::Closed {
            reason: RequeueClosedReason::Cancelled,
        };
    }
    // reactivating a queue whose deadline has passed only lets the next alarm fail
    // every requeued unit again, overwriting the failure reasons the operator is triaging
    if queue.request.deadline_unix_seconds <= now {
        return RequeueEligibility::Closed {
            reason: RequeueClosedReason::DeadlinePassed,
        };
    }
    // a managed pool drains for good once its queue is terminal, and the queue admits
    // only that pool's workers, so reopening it would leave units no worker can claim
    if queue.state.is_terminal() && matches!(queue.worker_source, QueueWorkerSource::Managed { .. })
    {
        return RequeueEligibility::Closed {
            reason: RequeueClosedReason::ManagedPoolDrained,
        };
    }
    RequeueEligibility::Open
}

impl<S: QueueStore + ?Sized> QueueService<'_, S> {
    /// Returns the compact operator status used by the queue overview page
    pub fn queue_overview_status(&self) -> Result<QueueOverviewStatus, ServiceError> {
        let summary = self.queue_summary()?;
        let queue = self.require_queue()?;

        Ok(QueueOverviewStatus {
            summary,
            max_active_leases: queue.controls.max_active_leases,
            claim_mode: queue.controls.claim_mode,
        })
    }

    /// Returns the mutable controls that govern new queue work
    pub fn queue_controls(&self) -> Result<QueueControls, ServiceError> {
        let queue = self.require_queue()?;

        Ok(QueueControls {
            queue_id: queue.queue_id,
            max_active_leases: queue.controls.max_active_leases,
        })
    }

    /// Returns whether new claims may create leases for one queue
    pub fn queue_claim_control(&self) -> Result<QueueClaimControl, ServiceError> {
        let queue = self.require_queue()?;

        Ok(QueueClaimControl {
            queue_id: queue.queue_id,
            claim_mode: queue.controls.claim_mode,
        })
    }

    /// Sets whether new claims may create leases without changing active leases
    pub(super) fn set_queue_claim_mode(
        &mut self,
        request: &SetQueueClaimModeRequest,
    ) -> Result<WorkResult, ServiceError> {
        let mut queue = self.require_queue()?;
        let digest =
            mutation_request_digest(MutationOperation::SetQueueClaimMode, &request.claim_mode)?;
        if let Some(outcome) = self.replay(
            &request.mutation_id,
            MutationOperation::SetQueueClaimMode,
            &digest,
        )? {
            let claim_mode = parse_claim_mode(&outcome).map_err(ServiceError::Store)?;

            return Ok(claim_mode_outcome(request, claim_mode));
        }
        if !matches!(queue.state, QueueState::Active | QueueState::Failed) {
            return Err(ServiceError::QueueClosed);
        }

        queue.controls.claim_mode = request.claim_mode;
        queue.updated_at = self.now;
        self.store.put_queue(&queue)?;
        self.record_mutation(
            &request.mutation_id,
            MutationOperation::SetQueueClaimMode,
            digest,
            claim_mode_label(request.claim_mode),
        )?;

        Ok(claim_mode_outcome(request, request.claim_mode))
    }

    /// Sets the active-lease limit without changing leases already in progress
    pub(super) fn set_max_active_leases(
        &mut self,
        request: &SetMaxActiveLeasesRequest,
    ) -> Result<WorkResult, ServiceError> {
        let mut queue = self.require_queue()?;
        let digest = mutation_request_digest(
            MutationOperation::SetMaxActiveLeases,
            &request.max_active_leases,
        )?;
        if let Some(outcome) = self.replay(
            &request.mutation_id,
            MutationOperation::SetMaxActiveLeases,
            &digest,
        )? {
            let value = decode_outcome(&outcome, "stored active lease limit is not a count")?;
            let max_active_leases = MaximumActiveLeases::new(value)
                .map_err(|_| ServiceError::Corrupt("stored active lease limit is not valid"))?;

            return Ok(lease_limit_outcome(request, max_active_leases));
        }
        if !matches!(queue.state, QueueState::Active | QueueState::Failed) {
            return Err(ServiceError::QueueClosed);
        }

        queue.controls.max_active_leases = request.max_active_leases;
        queue.updated_at = self.now;
        self.store.put_queue(&queue)?;
        self.record_mutation(
            &request.mutation_id,
            MutationOperation::SetMaxActiveLeases,
            digest,
            request.max_active_leases.get().to_string(),
        )?;

        Ok(lease_limit_outcome(request, request.max_active_leases))
    }

    /// Records monotonic cancellation intent and stops new claims immediately
    ///
    /// Pending units end at once while active leases keep draining, so a worker
    /// that is mid-unit learns about cancellation from its next renewal.
    pub(super) fn cancel(
        &mut self,
        request: &CancelQueueRequest,
    ) -> Result<WorkResult, ServiceError> {
        let mut queue = self.require_queue()?;
        let digest = mutation_request_digest(MutationOperation::Cancel, &queue.queue_id)?;
        if self
            .replay(&request.mutation_id, MutationOperation::Cancel, &digest)?
            .is_some()
        {
            return Ok(cancellation_receipt(request));
        }
        if queue.state.is_terminal() {
            self.record_mutation(
                &request.mutation_id,
                MutationOperation::Cancel,
                digest,
                queue_state_label(queue.state),
            )?;
            return Ok(cancellation_receipt(request));
        }

        for mut unit in self.store.units_in_state(WorkUnitState::Pending)? {
            unit.state = WorkUnitState::Cancelled;
            unit.updated_at = self.now;
            self.store.put_unit(&unit)?;
            self.append_event(NewUnitEvent {
                unit_id: &unit.unit_id,
                lease_id: None,
                kind: UnitEventKind::Cancelled,
                observed_at: self.now,
                detail: None,
            })?;
        }
        queue.state = QueueState::Cancelling;
        queue.updated_at = self.now;
        self.store.put_queue(&queue)?;
        self.refresh_queue_state(&mut queue)?;
        self.record_mutation(
            &request.mutation_id,
            MutationOperation::Cancel,
            digest,
            queue_state_label(queue.state),
        )?;
        Ok(cancellation_receipt(request))
    }

    /// Returns selected terminal failures to pending through operator authority
    pub(super) fn requeue(
        &mut self,
        request: &RequeueWorkUnitsRequest,
    ) -> Result<WorkResult, ServiceError> {
        request.validate().map_err(|_| {
            ServiceError::InvalidRequest("requeue selection is empty, too large, or repeats a unit")
        })?;
        let mut queue = self.require_queue()?;
        // hashing stays order-sensitive in protocol v2 even though unit ids are
        // a set; changing it would break replay for existing clients
        let digest = mutation_request_digest(MutationOperation::Requeue, &request.unit_ids)?;
        if let Some(outcome) =
            self.replay(&request.mutation_id, MutationOperation::Requeue, &digest)?
        {
            return Ok(WorkResult::Requeued(RequeueOutcome {
                mutation_id: request.mutation_id.clone(),
                requeued_units: decode_outcome(&outcome, "stored requeue outcome is not a count")?,
            }));
        }
        if let RequeueEligibility::Closed { .. } = requeue_eligibility(&queue, self.now) {
            return Err(ServiceError::QueueClosed);
        }

        let mut selected = Vec::with_capacity(request.unit_ids.len());
        for unit_id in &request.unit_ids {
            let unit = self.require_unit(unit_id)?;
            if !matches!(unit.state, WorkUnitState::Failed | WorkUnitState::Pending) {
                return Err(ServiceError::UnitNotRequeueable);
            }
            selected.push(unit);
        }

        let mut requeued = 0_u32;
        for mut unit in selected {
            if unit.state == WorkUnitState::Pending {
                continue;
            }
            unit.state = WorkUnitState::Pending;
            unit.failure_category = None;
            unit.failure_reason = None;
            unit.updated_at = self.now;
            self.store.put_unit(&unit)?;
            self.append_event(NewUnitEvent {
                unit_id: &unit.unit_id,
                lease_id: None,
                kind: UnitEventKind::OperatorRequeued,
                observed_at: self.now,
                detail: None,
            })?;
            requeued += 1;
        }
        if requeued > 0 && queue.state.is_terminal() {
            queue.state = QueueState::Active;
            queue.updated_at = self.now;
            self.store.put_queue(&queue)?;
        }
        self.record_mutation(
            &request.mutation_id,
            MutationOperation::Requeue,
            digest,
            requeued.to_string(),
        )?;

        Ok(WorkResult::Requeued(RequeueOutcome {
            mutation_id: request.mutation_id.clone(),
            requeued_units: requeued,
        }))
    }

    /// Returns whether a requeue would pass the queue-level checks right now
    pub fn queue_requeue_eligibility(&self) -> Result<QueueRequeueEligibility, ServiceError> {
        let queue = self.require_queue()?;
        let requeue = requeue_eligibility(&queue, self.now);

        Ok(QueueRequeueEligibility {
            queue_id: queue.queue_id,
            requeue,
        })
    }

    /// Returns aggregate progress, using only fresh lease rates for the estimate
    pub fn queue_summary(&self) -> Result<QueueSummary, ServiceError> {
        let queue = self.require_queue()?;
        let units = self.store.unit_stats()?;
        let workers = self.store.workers()?;
        let leases = self.store.active_leases()?;
        let freshness = Self::freshness_window(&queue.request);

        let active_workers = workers
            .iter()
            .filter(|worker| self.now.saturating_sub(worker.last_seen_at) <= freshness)
            .count();
        let rate_total: f64 = leases
            .iter()
            .filter(|lease| {
                self.now.saturating_sub(lease.last_observed_at) <= freshness
                    && lease.expires_at > self.now
            })
            .filter_map(|lease| lease.rate_per_second)
            .sum();
        // the rates are caller-supplied, so enough of them sum to infinity;
        // clamping keeps status answerable instead of failing every call
        let rate_total = if rate_total.is_finite() {
            rate_total
        } else {
            f64::MAX
        };
        let aggregate_rate = (rate_total > 0.0)
            .then(|| WorkRate::new(rate_total))
            .transpose()
            .map_err(|_| ServiceError::Corrupt("stored progress rate is not finite"))?;

        let remaining: u64 = units
            .iter()
            .map(|unit| match (unit.state, unit.progress_total) {
                (
                    WorkUnitState::Completed | WorkUnitState::Failed | WorkUnitState::Cancelled,
                    _,
                )
                | (_, None) => 0,
                (WorkUnitState::Leased, Some(total)) => {
                    let completed = leases
                        .iter()
                        .find(|lease| Some(lease.lease_id) == unit.active_lease_id)
                        .map_or(0, |lease| lease.progress_completed);
                    total.get().saturating_sub(completed)
                }
                (_, Some(total)) => total.get(),
            })
            .fold(0_u64, u64::saturating_add);
        // a clamped or very small rate can divide to something unrepresentable,
        // which is no estimate at all rather than an enormous one
        let eta_seconds = aggregate_rate
            .filter(|_| queue.request.progress_unit.is_some() && remaining > 0)
            .map(|rate| remaining as f64 / rate.units_per_second())
            .filter(|seconds| seconds.is_finite())
            .map(|seconds| seconds.ceil() as u64);

        let count = |state| units.iter().filter(|unit| unit.state == state).count() as u64;
        Ok(QueueSummary {
            queue_id: queue.queue_id.clone(),
            state: queue.state,
            total_units: units.len() as u64,
            pending_units: count(WorkUnitState::Pending),
            leased_units: count(WorkUnitState::Leased),
            completed_units: count(WorkUnitState::Completed),
            failed_units: count(WorkUnitState::Failed),
            cancelled_units: count(WorkUnitState::Cancelled),
            reschedule_count: units
                .iter()
                .map(|unit| unit.attempt_count.saturating_sub(1))
                .fold(0_u64, u64::saturating_add),
            attempt_count: units
                .iter()
                .map(|unit| unit.attempt_count)
                .fold(0_u64, u64::saturating_add),
            active_workers: u32::try_from(active_workers).unwrap_or(u32::MAX),
            stale_workers: u32::try_from(workers.len().saturating_sub(active_workers))
                .unwrap_or(u32::MAX),
            aggregate_rate,
            eta_seconds,
        })
    }

    /// Returns the latest bounded observation for each registered worker
    pub fn worker_summaries(&self) -> Result<Vec<WorkerSummary>, ServiceError> {
        let queue = self.require_queue()?;
        let freshness = Self::freshness_window(&queue.request);
        let leases = self.store.active_leases()?;
        let telemetry = self.store.worker_telemetry()?;
        let lease_stats = self.store.worker_lease_stats()?;
        let mut summaries = Vec::new();

        for worker in self.store.workers()? {
            // a worker can hold several leases at once, so the view names the
            // most recently issued one rather than whichever the store returned
            // first, which would make the same state render differently
            let lease = leases
                .iter()
                .filter(|lease| lease.worker_id == worker.worker_id)
                .max_by_key(|lease| (lease.issued_at, lease.lease_id));
            let unit = lease
                .map(|lease| self.require_owned_unit(&lease.unit_id))
                .transpose()?;
            let progress = match (lease, &unit) {
                (Some(lease), Some(unit)) => Some(
                    WorkProgress::new(
                        lease.progress_completed,
                        unit.progress_total,
                        lease
                            .rate_per_second
                            .map(WorkRate::new)
                            .transpose()
                            .map_err(|_| {
                                ServiceError::Corrupt("stored progress rate is not finite")
                            })?,
                    )
                    .map_err(|_| ServiceError::Corrupt("stored progress exceeds its total"))?,
                ),
                _ => None,
            };
            let sample = telemetry
                .iter()
                .find(|row| row.worker_id == worker.worker_id)
                .map(|row| row.sample.clone());
            let stats = lease_stats
                .iter()
                .find(|row| row.worker_id == worker.worker_id);
            summaries.push(WorkerSummary {
                state: if self.now.saturating_sub(worker.last_seen_at) <= freshness {
                    WorkerState::Active
                } else {
                    WorkerState::Stale
                },
                last_seen_unix_seconds: worker.last_seen_at,
                active_unit_id: unit.map(|unit| unit.unit_id),
                active_lease_id: lease.map(|lease| lease.lease_id),
                progress,
                telemetry: sample,
                failed_attempts: stats.map_or(0, |stats| stats.failed),
                retryable_failed_attempts: stats.map_or(0, |stats| stats.retryable_failed),
                expired_attempts: stats.map_or(0, |stats| stats.expired),
                worker_id: worker.worker_id,
            });
        }
        summaries.sort_by(|left, right| left.worker_id.cmp(&right.worker_id));
        Ok(summaries)
    }

    /// Returns one bounded filtered page of lean work-unit summaries
    pub fn unit_summaries(
        &self,
        request: &UnitSummariesRequest,
    ) -> Result<UnitSummaryPage, ServiceError> {
        request.validate().map_err(|_| {
            ServiceError::InvalidRequest("unit summary page or state filter is invalid")
        })?;
        if request
            .after_ordinal
            .is_some_and(|value| value > MAX_SAFE_COUNT)
        {
            return Err(ServiceError::InvalidRequest(
                "unit summary cursor exceeds the safe integer range",
            ));
        }
        let queue = self.require_queue()?;
        let mut rows = self.store.unit_summary_page(
            request.states.as_deref(),
            request.after_ordinal,
            request.limit,
        )?;
        let has_more = rows.len() > usize::from(request.limit);
        if has_more {
            rows.pop();
        }
        let next_after_ordinal = has_more.then(|| {
            rows.last()
                .expect("an overfull page retains at least one row")
                .ordinal
        });
        let units = rows
            .into_iter()
            .map(unit_summary)
            .collect::<Result<_, _>>()?;

        Ok(UnitSummaryPage {
            queue_id: queue.queue_id,
            units,
            next_after_ordinal,
        })
    }

    /// Returns a count- and byte-bounded page of completed unit results
    pub fn unit_results(
        &self,
        request: &UnitResultsRequest,
    ) -> Result<UnitResultPage, ServiceError> {
        request.validate().map_err(|_| {
            ServiceError::InvalidRequest("unit result page limit is outside its bounds")
        })?;
        if request
            .after_ordinal
            .is_some_and(|value| value > MAX_SAFE_COUNT)
        {
            return Err(ServiceError::InvalidRequest(
                "unit result cursor exceeds the safe integer range",
            ));
        }
        let queue = self.require_queue()?;
        let headers = self
            .store
            .completed_unit_result_headers(request.after_ordinal, request.limit)?;
        let mut selected = 0_usize;
        let mut encoded_bytes = 0_usize;
        for header in &headers {
            let result_bytes = usize::try_from(header.result_length.unwrap_or(0))
                .map_err(|_| ServiceError::Corrupt("stored result length is out of range"))?;
            let row_bytes = result_bytes
                .saturating_add(header.unit_id.as_str().len())
                .saturating_add(512);
            if selected > 0 && encoded_bytes.saturating_add(row_bytes) > MAX_UNIT_RESULT_PAGE_BYTES
            {
                break;
            }
            encoded_bytes = encoded_bytes.saturating_add(row_bytes);
            selected += 1;
            if selected == usize::from(request.limit) {
                break;
            }
        }
        let Some(through_ordinal) = headers
            .get(selected.saturating_sub(1))
            .map(|header| header.ordinal)
        else {
            return Ok(UnitResultPage {
                queue_id: queue.queue_id,
                units: Vec::new(),
                next_after_ordinal: None,
            });
        };
        let has_more = selected < headers.len();
        let rows = self
            .store
            .completed_unit_results(request.after_ordinal, through_ordinal)?;
        if rows.len() != selected {
            return Err(ServiceError::Corrupt(
                "completed result page changed during one transition",
            ));
        }
        let units = rows
            .into_iter()
            .map(|row| -> Result<CompletedUnitResult, ServiceError> {
                Ok(CompletedUnitResult {
                    unit_id: row.unit_id,
                    ordinal: row.ordinal,
                    result_digest: row.result_digest,
                    result: row
                        .result
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()
                        .map_err(|_| ServiceError::Corrupt("retained result is not JSON"))?,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(UnitResultPage {
            queue_id: queue.queue_id,
            units,
            next_after_ordinal: has_more.then_some(through_ordinal),
        })
    }

    /// Returns one unit, its retained result, and a bounded page of its events
    pub fn inspect_unit(
        &self,
        request: &UnitInspectionRequest,
    ) -> Result<WorkUnitInspection, ServiceError> {
        request
            .validate()
            .map_err(|_| ServiceError::InvalidRequest("event limit is outside its bounds"))?;
        // the store binds the cursor through a JavaScript number, so a larger one
        // would answer as unusable durable state instead of as a bad request
        if request.after_event_sequence > MAX_SAFE_COUNT {
            return Err(ServiceError::InvalidRequest(
                "event cursor exceeds the safe integer range",
            ));
        }
        let queue = self.require_queue()?;
        let unit = self.require_unit(&request.unit_id)?;
        let events = self.store.unit_events(
            &request.unit_id,
            request.after_event_sequence,
            request.event_limit,
        )?;
        let next_event_sequence = events
            .last()
            .map_or(request.after_event_sequence, |event| event.sequence);

        Ok(WorkUnitInspection {
            queue_id: queue.queue_id,
            unit_id: unit.unit_id,
            state: unit.state,
            attempt_count: u16::try_from(unit.attempt_count)
                .map_err(|_| ServiceError::Corrupt("unit attempt count is out of range"))?,
            result_digest: unit.result_digest,
            result: unit
                .result
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|_| ServiceError::Corrupt("retained result is not JSON"))?,
            failure_category: unit.failure_category,
            failure_reason: unit.failure_reason,
            events,
            next_event_sequence,
        })
    }

    /// Returns the stored aggregate lifecycle without recomputing it
    pub fn queue_state(&self) -> Result<QueueState, ServiceError> {
        Ok(self.require_queue()?.state)
    }
}

fn lease_limit_outcome(
    request: &SetMaxActiveLeasesRequest,
    max_active_leases: MaximumActiveLeases,
) -> WorkResult {
    WorkResult::MaxActiveLeasesSet(MaxActiveLeasesSetOutcome {
        mutation_id: request.mutation_id.clone(),
        max_active_leases,
    })
}

fn claim_mode_outcome(
    request: &SetQueueClaimModeRequest,
    claim_mode: QueueClaimMode,
) -> WorkResult {
    WorkResult::QueueClaimModeSet(QueueClaimModeSetOutcome {
        mutation_id: request.mutation_id.clone(),
        claim_mode,
    })
}

fn unit_summary(row: crate::store::UnitSummaryRow) -> Result<WorkUnitSummary, ServiceError> {
    let failure = match (row.failure_category, row.failure_reason) {
        (Some(category), Some(reason)) => Some(WorkUnitFailure { category, reason }),
        (None, None) => None,
        _ => return Err(ServiceError::Corrupt("stored unit failure is incomplete")),
    };
    let status = match row.state {
        WorkUnitState::Pending => WorkUnitSummaryStatus::Pending {
            last_failure: failure,
        },
        WorkUnitState::Leased => {
            let lease = row.active_lease.ok_or(ServiceError::Corrupt(
                "leased unit summary has no active lease",
            ))?;
            if failure.is_some() || row.result_digest.is_some() {
                return Err(ServiceError::Corrupt(
                    "leased unit summary has terminal data",
                ));
            }
            let rate = lease
                .rate_per_second
                .map(WorkRate::new)
                .transpose()
                .map_err(|_| ServiceError::Corrupt("stored progress rate is not finite"))?;
            let progress = WorkProgress::new(lease.progress_completed, row.progress_total, rate)
                .map_err(|_| ServiceError::Corrupt("stored progress exceeds its total"))?;

            WorkUnitSummaryStatus::Leased {
                worker_id: lease.worker_id,
                lease_id: lease.lease_id,
                progress,
            }
        }
        WorkUnitState::Completed => WorkUnitSummaryStatus::Completed {
            result_digest: row.result_digest.ok_or(ServiceError::Corrupt(
                "completed unit summary has no result digest",
            ))?,
        },
        WorkUnitState::Failed => WorkUnitSummaryStatus::Failed {
            failure: failure.ok_or(ServiceError::Corrupt("failed unit summary has no failure"))?,
        },
        WorkUnitState::Cancelled => WorkUnitSummaryStatus::Cancelled {
            last_failure: failure,
        },
    };

    Ok(WorkUnitSummary {
        unit_id: row.unit_id,
        ordinal: row.ordinal,
        attempt_count: row.attempt_count,
        updated_at_unix_seconds: row.updated_at,
        status,
    })
}

fn cancellation_receipt(request: &CancelQueueRequest) -> WorkResult {
    WorkResult::Cancelled(MutationReceipt {
        mutation_id: request.mutation_id.clone(),
    })
}
