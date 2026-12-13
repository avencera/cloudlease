//! Synchronous transitions for the serialized GitHub jobs coordinator
//!
//! Persist changed rows before starting external work. A stockout must release
//! its old run before advancing the claim to another class

use super::{
    config::GithubActionsConfig,
    policy::MatchedJob,
    types::{
        CommitSha, GithubLogin, InstallationId, RepoSlug, RunnerLabel, WorkflowJobId,
        WorkflowRunId, job_run_request_id,
    },
};
use crate::ids::{ClassName, MachineId, RunId};
use cloudlease_core::time::UnixMillis;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};

/// Replay protection after a terminal transition
pub const TOMBSTONE_TTL: Duration = Duration::from_secs(86400);
/// Maximum time for an interrupted provisioning call to hold capacity
pub const CLAIM_TTL: Duration = Duration::from_secs(300);

/// Signed identity and queue history shared by waiting and claimed jobs
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingJob {
    /// Repository that owns the workflow
    pub repo: RepoSlug,
    /// Workflow to recheck before draining
    pub workflow_run_id: WorkflowRunId,
    /// Signed revision
    pub head_sha: CommitSha,
    /// Label used to look up current policy
    pub matched_label: RunnerLabel,
    /// Current candidate
    pub class: ClassName,
    /// Installation for App auth
    pub installation_id: Option<InstallationId>,
    /// Original actor
    pub sender: GithubLogin,
    /// First arrival
    pub queued_at: UnixMillis,
    /// Original timeout, unchanged by retries
    pub expires_at: UnixMillis,
    /// Provisioning attempts started
    pub attempts: u16,
}
impl PendingJob {
    /// Reconstructs the job only while its original route and actor remain allowed
    pub fn matched(&self, id: WorkflowJobId, config: &GithubActionsConfig) -> Option<MatchedJob> {
        let route = config.labels.get(&self.matched_label)?;
        if !config.allowed_repos.contains(&self.repo)
            || !config.allowed_actors.contains(&self.sender)
            || !route.candidate_classes().any(|c| c == &self.class)
        {
            return None;
        }
        Some(MatchedJob {
            repo: self.repo.clone(),
            job_id: id,
            run_id: self.workflow_run_id,
            head_sha: self.head_sha.clone(),
            matched_label: self.matched_label.clone(),
            route: Box::new(route.clone()),
            installation_id: self.installation_id,
            sender: self.sender.clone(),
        })
    }
}

/// Terminal cause retained throughout the replay window
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobCompletionReason {
    /// GitHub reported completion
    WebhookCompleted,
    /// Authoritative verification refused the job
    PolicyRejected,
    /// Non-retryable provisioning error
    ProvisionFailed,
    /// The lease ended or was preempted
    LeaseEnded,
    /// The claim owner stopped making progress
    ClaimExpired,
    /// Queue deadline elapsed
    QueueExpired,
    /// No room to retry a transient failure
    QueueFull,
}

/// One durable row per job
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedJob {
    /// Unique delivery-independent key
    pub job_id: WorkflowJobId,
    /// Current lifecycle state
    pub phase: JobPhase,
}
/// Only provisioning and active rows consume concurrency
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum JobPhase {
    /// Waiting for a free slot or retry
    Deferred {
        /// Original queue data
        pending: PendingJob,
        /// Earliest eligible time
        next_retry_at: UnixMillis,
    },
    /// Owns a slot before network calls begin
    Provisioning {
        /// Original queue data
        pending: PendingJob,
        /// Slot reservation
        claimed_at: UnixMillis,
        /// Abandonment deadline
        claim_expires_at: UnixMillis,
        /// Current run to release on cancellation
        run_id: RunId,
    },
    /// Machine provisioned
    Active {
        /// Owning run
        run_id: RunId,
        /// Machine being reconciled
        lease_id: MachineId,
        /// Hard run deadline
        deadline_at: UnixMillis,
        /// Activation time
        activated_at: UnixMillis,
    },
    /// Tombstone blocks reordered deliveries
    Completed {
        /// First terminal transition
        completed_at: UnixMillis,
        /// Former run when known
        run_id: Option<RunId>,
        /// Terminal cause
        reason: JobCompletionReason,
    },
}

/// Initial admission result
#[derive(Debug, PartialEq, Eq)]
pub enum ClaimResult {
    /// Already pending or running
    Duplicate,
    /// Replay after completion
    AlreadyCompleted,
    /// Capacity reserved
    Claimed {
        /// Run owned by this claim
        run_id: RunId,
        /// Provisioning attempt counter starting at 1
        attempts: u16,
    },
    /// Stored in the bounded queue
    Deferred,
    /// No row inserted
    QueueFull,
}
/// Result of a machine create callback
#[derive(Debug, PartialEq, Eq)]
pub enum ProvisionResult {
    /// Machine now consumes the slot
    Active,
    /// Release the late run immediately
    CompletedDuringProvisioning {
        /// Run that finished after cancellation
        run_id: RunId,
    },
    /// Callback does not own this claim
    Unmatched,
}
/// Changes made by a timer pass
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExpiredJobs {
    /// Abandoned claims and runs to release
    pub provisioning: Vec<(WorkflowJobId, RunId)>,
    /// Jobs whose queue time ran out
    pub deferred: Vec<WorkflowJobId>,
    /// Tombstones to remove from storage
    pub pruned: Vec<WorkflowJobId>,
}

/// In-memory projection of the coordinator rows for one transaction
pub struct GithubJobs<'a> {
    config: &'a GithubActionsConfig,
    rows: BTreeMap<WorkflowJobId, JobPhase>,
}
impl<'a> GithubJobs<'a> {
    /// Starts an empty coordinator
    pub fn new(config: &'a GithubActionsConfig) -> Self {
        Self {
            config,
            rows: BTreeMap::new(),
        }
    }
    /// Loads rows keyed by the storage primary key
    pub fn restore(
        config: &'a GithubActionsConfig,
        rows: impl IntoIterator<Item = TrackedJob>,
    ) -> Self {
        Self {
            config,
            rows: rows
                .into_iter()
                .map(|row| (row.job_id, row.phase))
                .collect(),
        }
    }
    /// Returns a row for persistence or reconciliation
    pub fn get(&self, id: WorkflowJobId) -> Option<&JobPhase> {
        self.rows.get(&id)
    }
    /// Iterates all persisted phases
    pub fn iter(&self) -> impl Iterator<Item = (WorkflowJobId, &JobPhase)> {
        self.rows.iter().map(|(&id, p)| (id, p))
    }
    /// Slots in use, including unfinished calls
    pub fn active_count(&self) -> usize {
        self.rows
            .values()
            .filter(|p| matches!(p, JobPhase::Provisioning { .. } | JobPhase::Active { .. }))
            .count()
    }
    fn available(&self) -> bool {
        self.active_count() < usize::from(self.config.max_concurrent_jobs.get())
    }
    fn full(&self) -> bool {
        self.rows
            .values()
            .filter(|p| matches!(p, JobPhase::Deferred { .. }))
            .count()
            >= usize::from(self.config.max_pending_jobs.get())
    }
    fn claim(
        &mut self,
        id: WorkflowJobId,
        mut pending: PendingJob,
        now: UnixMillis,
    ) -> (RunId, u16) {
        pending.attempts = pending.attempts.saturating_add(1);
        let attempts = pending.attempts;
        let run_id = RunId::derive(
            &self.config.app,
            job_run_request_id(&pending.repo, id, &pending.class, attempts),
        );
        self.rows.insert(
            id,
            JobPhase::Provisioning {
                pending,
                claimed_at: now,
                claim_expires_at: now.saturating_add(CLAIM_TTL),
                run_id: run_id.clone(),
            },
        );
        (run_id, attempts)
    }
    /// Admits once, reserving capacity before starting any external call
    pub fn claim_or_defer(&mut self, job: &MatchedJob, now: UnixMillis) -> ClaimResult {
        let id = job.job_id;
        if let Some(row) = self.get(id) {
            return if matches!(row, JobPhase::Completed { .. }) {
                ClaimResult::AlreadyCompleted
            } else {
                ClaimResult::Duplicate
            };
        }
        let pending = PendingJob {
            repo: job.repo.clone(),
            workflow_run_id: job.run_id,
            head_sha: job.head_sha.clone(),
            matched_label: job.matched_label.clone(),
            class: job.route.class.clone(),
            installation_id: job.installation_id,
            sender: job.sender.clone(),
            queued_at: now,
            expires_at: now
                .saturating_add(Duration::from_secs(self.config.max_queue_wait_secs.get())),
            attempts: 0,
        };
        if self.available() {
            let (run_id, attempts) = self.claim(id, pending, now);
            return ClaimResult::Claimed { run_id, attempts };
        }
        if self.full() {
            return ClaimResult::QueueFull;
        }
        self.rows.insert(
            id,
            JobPhase::Deferred {
                pending,
                next_retry_at: now,
            },
        );
        ClaimResult::Deferred
    }
    /// Advances a stockout to the next configured class after releasing the old run
    pub fn next_candidate(&mut self, id: WorkflowJobId) -> Option<(ClassName, RunId)> {
        let JobPhase::Provisioning {
            pending, run_id, ..
        } = self.rows.get_mut(&id)?
        else {
            return None;
        };
        let mut candidates = self
            .config
            .labels
            .get(&pending.matched_label)?
            .candidate_classes();
        candidates.find(|&name| name == &pending.class)?;
        pending.class = candidates.next()?.clone();
        *run_id = RunId::derive(
            &self.config.app,
            job_run_request_id(&pending.repo, id, &pending.class, pending.attempts),
        );
        Some((pending.class.clone(), run_id.clone()))
    }
    /// Claims the oldest eligible job, breaking ties by job number
    pub fn next_deferred_to_claim(&mut self, now: UnixMillis) -> Option<TrackedJob> {
        if !self.available() {
            return None;
        }
        let (id, pending) = self
            .iter()
            .filter_map(|(id, phase)| match phase {
                JobPhase::Deferred {
                    pending,
                    next_retry_at,
                } if *next_retry_at <= now && now < pending.expires_at => Some((id, pending)),
                _ => None,
            })
            .min_by_key(|(id, p)| (p.queued_at, *id))?;
        self.claim(id, pending.clone(), now);
        Some(TrackedJob {
            job_id: id,
            phase: self.rows[&id].clone(),
        })
    }
    /// Activates only the lease belonging to the reserved run
    pub fn mark_provisioned(
        &mut self,
        id: WorkflowJobId,
        lease_id: MachineId,
        deadline_at: UnixMillis,
        now: UnixMillis,
    ) -> ProvisionResult {
        match self.get(id) {
            Some(JobPhase::Provisioning { run_id, .. }) if *run_id == lease_id.run => {
                self.rows.insert(
                    id,
                    JobPhase::Active {
                        run_id: lease_id.run.clone(),
                        lease_id,
                        deadline_at,
                        activated_at: now,
                    },
                );
                ProvisionResult::Active
            }
            Some(JobPhase::Completed {
                run_id: Some(run_id),
                ..
            }) if *run_id == lease_id.run => ProvisionResult::CompletedDuringProvisioning {
                run_id: run_id.clone(),
            },
            _ => ProvisionResult::Unmatched,
        }
    }
    fn complete(
        &mut self,
        id: WorkflowJobId,
        now: UnixMillis,
        reason: JobCompletionReason,
    ) -> Option<RunId> {
        let run_id = match self.get(id) {
            Some(JobPhase::Completed { .. }) => return None,
            Some(JobPhase::Provisioning { run_id, .. } | JobPhase::Active { run_id, .. }) => {
                Some(run_id.clone())
            }
            _ => None,
        };
        self.rows.insert(
            id,
            JobPhase::Completed {
                completed_at: now,
                run_id: run_id.clone(),
                reason,
            },
        );
        run_id
    }
    /// Records even an unseen completion and returns the run to release
    pub fn mark_completed(&mut self, id: WorkflowJobId, now: UnixMillis) -> Option<RunId> {
        self.complete(id, now, JobCompletionReason::WebhookCompleted)
    }
    /// Ends a claim after failed policy verification
    pub fn mark_policy_rejected(&mut self, id: WorkflowJobId, now: UnixMillis) {
        if matches!(self.get(id), Some(JobPhase::Provisioning { .. })) {
            self.complete(id, now, JobCompletionReason::PolicyRejected);
        }
    }
    /// Ends a claim after permanent failure
    pub fn mark_provision_failed(&mut self, id: WorkflowJobId, now: UnixMillis) {
        if matches!(self.get(id), Some(JobPhase::Provisioning { .. })) {
            self.complete(id, now, JobCompletionReason::ProvisionFailed);
        }
    }
    /// Releases the slot without resetting the queue timeout
    pub fn mark_provision_deferred(
        &mut self,
        id: WorkflowJobId,
        retry_after: Duration,
        now: UnixMillis,
    ) {
        let Some(JobPhase::Provisioning { pending, .. }) = self.get(id) else {
            return;
        };
        if now >= pending.expires_at {
            self.complete(id, now, JobCompletionReason::QueueExpired);
        } else if pending.attempts == u16::MAX {
            self.complete(id, now, JobCompletionReason::ProvisionFailed);
        } else if self.full() {
            self.complete(id, now, JobCompletionReason::QueueFull);
        } else {
            let mut next = pending.clone();
            if let Some(route) = self.config.labels.get(&next.matched_label) {
                next.class = route.class.clone();
            }
            self.rows.insert(
                id,
                JobPhase::Deferred {
                    pending: next,
                    next_retry_at: now.saturating_add(retry_after),
                },
            );
        }
    }
    /// Frees a slot once the lease is confirmed ended
    pub fn reconcile_active(&mut self, id: WorkflowJobId, lease_ended: bool, now: UnixMillis) {
        if lease_ended && matches!(self.get(id), Some(JobPhase::Active { .. })) {
            self.complete(id, now, JobCompletionReason::LeaseEnded);
        }
    }
    /// Expires claims and queue entries and prunes old tombstones
    pub fn expire_stale(&mut self, now: UnixMillis) -> ExpiredJobs {
        let mut expired = ExpiredJobs::default();
        self.rows.retain(|&id, phase| {
            let (reason, run_id) = match phase {
                JobPhase::Provisioning {
                    claim_expires_at,
                    run_id,
                    ..
                } if *claim_expires_at <= now => {
                    expired.provisioning.push((id, run_id.clone()));
                    (JobCompletionReason::ClaimExpired, Some(run_id.clone()))
                }
                JobPhase::Deferred { pending, .. } if pending.expires_at <= now => {
                    expired.deferred.push(id);
                    (JobCompletionReason::QueueExpired, None)
                }
                JobPhase::Completed { completed_at, .. }
                    if completed_at.saturating_add(TOMBSTONE_TTL) <= now =>
                {
                    expired.pruned.push(id);
                    return false;
                }
                _ => return true,
            };
            *phase = JobPhase::Completed {
                completed_at: now,
                run_id,
                reason,
            };
            true
        });
        expired
    }
    /// Earliest actionable alarm, skipping retry wakeups while all slots are held
    pub fn next_alarm(&self, now: UnixMillis) -> Option<UnixMillis> {
        let available = self.available();
        self.rows
            .values()
            .map(|phase| match phase {
                JobPhase::Provisioning {
                    claim_expires_at, ..
                } => *claim_expires_at,
                JobPhase::Active { deadline_at, .. } => *deadline_at,
                JobPhase::Deferred {
                    pending,
                    next_retry_at,
                } if available => pending.expires_at.min(*next_retry_at),
                JobPhase::Deferred { pending, .. } => pending.expires_at,
                JobPhase::Completed { completed_at, .. } => {
                    completed_at.saturating_add(TOMBSTONE_TTL)
                }
            })
            .min()
            .map(|at| at.max(now))
    }
}
