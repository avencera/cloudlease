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
use std::{collections::BTreeMap, num::NonZeroU64, time::Duration};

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
    /// Queue deadline elapsed
    QueueExpired,
}

/// One durable row per job
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedJob {
    /// Unique delivery-independent key
    pub job_id: WorkflowJobId,
    /// Current lifecycle state
    pub phase: JobPhase,
}
/// An attempt can serve a different job from the one that requested it
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Runner {
    /// Queue deadline and attempt that produced this registration
    pub pending: PendingJob,
    /// Single-machine run that owns the VM
    pub run_id: RunId,
    /// GitHub registration
    pub jit_runner_id: NonZeroU64,
    /// Whether GitHub has started a job on the runner
    pub assigned: bool,
    /// Earliest retry after GitHub throttled a job status lookup
    pub recheck_at: UnixMillis,
}

/// Registration cleanup is scoped to one repository and installation
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    /// Repository that owns the registration
    pub repo: RepoSlug,
    /// App installation when required
    pub installation_id: Option<InstallationId>,
    /// Registration to delete
    pub id: NonZeroU64,
    /// Earliest retry after GitHub throttled a deletion
    pub retry_at: UnixMillis,
}

impl Registration {
    fn new(pending: &PendingJob, id: NonZeroU64) -> Self {
        Self {
            repo: pending.repo.clone(),
            installation_id: pending.installation_id,
            id,
            retry_at: UnixMillis::EPOCH,
        }
    }
}

/// Authoritative result of deleting a GitHub registration
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deletion {
    /// GitHub removed an idle registration
    Deleted,
    /// GitHub reports an executing job
    Busy,
    /// Registration was absent or inaccessible
    NotFound,
}

impl Deletion {
    /// Only a successful delete proves that a VM was idle
    pub fn from_status(status: u16) -> Option<Self> {
        match status {
            204 => Some(Self::Deleted),
            422 => Some(Self::Busy),
            404 => Some(Self::NotFound),
            _ => None,
        }
    }
}

/// Durable work retained until the corresponding external operation succeeds
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Cleanup {
    /// Release a run even if the registration is already gone
    Release(RunId),
    /// Remove a registration that never served a job
    Unregister(Registration),
    /// Release only after GitHub confirms the runner was idle
    CheckIdle(WorkflowJobId, RunId, Registration),
}

impl Cleanup {
    /// Earliest time to contact GitHub again, independent of other cleanup
    pub fn retry_at(&self) -> UnixMillis {
        match self {
            Self::Release(_) => UnixMillis::EPOCH,
            Self::Unregister(reg) | Self::CheckIdle(_, _, reg) => reg.retry_at,
        }
    }
}

/// Signed runner identity, independent of the job that GitHub assigned
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Assignment {
    /// No runner picked up this job
    Unassigned,
    /// A runner outside this coordinator
    External,
    /// A managed runner and optional GitHub registration number
    Managed(WorkflowJobId, u16, Option<NonZeroU64>),
}
impl Assignment {
    /// Distinguishes cancellations from jobs executed elsewhere
    pub fn parse(name: Option<&str>, id: Option<NonZeroU64>) -> Self {
        match name {
            None => Self::Unassigned,
            Some(name) => match super::types::parse_runner_name(name) {
                Some((owner, attempt)) => Self::Managed(owner, attempt, id),
                None => Self::External,
            },
        }
    }
}

/// A completed job can still own a runner serving another shard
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
        /// Persisted before creating a VM
        jit_runner_id: Option<NonZeroU64>,
        /// A delivery can race the machine create response
        assigned: bool,
    },
    /// Machine provisioned
    Active {
        /// Registered runner
        runner: Box<Runner>,
    },
    /// Tombstone blocks reordered deliveries
    Completed {
        /// First terminal transition
        completed_at: UnixMillis,
        /// Runner that may be serving another job
        runner: Option<Box<Runner>>,
        /// Terminal cause
        reason: JobCompletionReason,
    },
}

/// Initial admission result
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Admission {
    /// Already pending or running
    Duplicate,
    /// Replay after completion
    AlreadyCompleted,
    /// Stored in the bounded queue
    Enqueued,
    /// No row inserted
    QueueFull,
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
    cleanup: Vec<Cleanup>,
}
impl<'a> GithubJobs<'a> {
    /// Starts an empty coordinator
    pub fn new(config: &'a GithubActionsConfig) -> Self {
        Self {
            config,
            rows: BTreeMap::new(),
            cleanup: Vec::new(),
        }
    }
    /// Loads rows keyed by the storage primary key
    pub fn restore(
        config: &'a GithubActionsConfig,
        rows: impl IntoIterator<Item = TrackedJob>,
        cleanup: Vec<Cleanup>,
    ) -> Self {
        Self {
            config,
            cleanup,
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
            .filter(|p| {
                matches!(
                    p,
                    JobPhase::Provisioning { .. }
                        | JobPhase::Active { .. }
                        | JobPhase::Completed {
                            runner: Some(_),
                            ..
                        }
                )
            })
            .count()
    }
    fn available(&self) -> bool {
        // keep the slot reserved when a release failed or its response was lost
        let releasing = self
            .cleanup
            .iter()
            .filter(|item| matches!(item, Cleanup::Release(_)))
            .count();
        self.active_count() + releasing < usize::from(self.config.max_concurrent_jobs.get())
    }
    fn full(&self) -> bool {
        self.rows
            .values()
            .filter(|p| matches!(p, JobPhase::Deferred { .. }))
            .count()
            >= usize::from(self.config.max_pending_jobs.get())
    }
    fn claim(&mut self, id: WorkflowJobId, mut pending: PendingJob, now: UnixMillis) {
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
                run_id,
                jit_runner_id: None,
                assigned: false,
            },
        );
    }
    /// Queues a delivery without starting external work
    pub fn enqueue(&mut self, job: &MatchedJob, now: UnixMillis) -> Admission {
        let id = job.job_id;
        if let Some(row) = self.get(id) {
            return if matches!(row, JobPhase::Completed { .. }) {
                Admission::AlreadyCompleted
            } else {
                Admission::Duplicate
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
        if self.full() {
            return Admission::QueueFull;
        }
        self.rows.insert(
            id,
            JobPhase::Deferred {
                pending,
                next_retry_at: now,
            },
        );
        Admission::Enqueued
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

    /// Work still awaiting acknowledgement
    pub fn cleanup(&self) -> &[Cleanup] {
        &self.cleanup
    }

    fn schedule(&mut self, item: Cleanup) {
        if !self.cleanup.contains(&item) {
            self.cleanup.push(item);
        }
    }

    /// Records a registration before the first create, or cleans up a late response
    pub fn register(&mut self, job: &MatchedJob, run: &RunId, id: NonZeroU64) -> bool {
        if let Some(JobPhase::Provisioning {
            run_id,
            jit_runner_id,
            ..
        }) = self.rows.get_mut(&job.job_id)
            && run_id == run
        {
            *jit_runner_id = Some(id);
            return true;
        }
        self.schedule(Cleanup::Unregister(Registration {
            repo: job.repo.clone(),
            installation_id: job.installation_id,
            id,
            retry_at: UnixMillis::EPOCH,
        }));
        false
    }

    /// Activates only the lease belonging to the reserved run
    pub fn mark_provisioned(&mut self, id: WorkflowJobId, lease_id: MachineId) -> bool {
        if let Some(JobPhase::Provisioning {
            run_id,
            pending,
            jit_runner_id: Some(jit),
            assigned,
            ..
        }) = self.get(id)
            && *run_id == lease_id.run
        {
            let runner = Box::new(Runner {
                pending: pending.clone(),
                run_id: lease_id.run,
                jit_runner_id: *jit,
                assigned: *assigned,
                recheck_at: UnixMillis::EPOCH,
            });
            self.rows.insert(id, JobPhase::Active { runner });
            return true;
        }
        if let Some(
            JobPhase::Active { runner }
            | JobPhase::Completed {
                runner: Some(runner),
                ..
            },
        ) = self.get(id)
            && runner.run_id == lease_id.run
        {
            return true;
        }
        self.schedule(Cleanup::Release(lease_id.run));
        false
    }

    /// Includes runners whose original job completed on another VM
    pub fn runners(&self) -> impl Iterator<Item = (WorkflowJobId, &Runner)> {
        self.iter().filter_map(|(id, phase)| match phase {
            JobPhase::Active { runner }
            | JobPhase::Completed {
                runner: Some(runner),
                ..
            } => Some((id, runner.as_ref())),
            _ => None,
        })
    }

    fn assign(
        &mut self,
        repo: &RepoSlug,
        assignment: &Assignment,
    ) -> Option<(WorkflowJobId, RunId)> {
        let Assignment::Managed(owner, attempt, github_id) = assignment else {
            return None;
        };
        let (pending, jit, assigned, run) = match self.rows.get_mut(owner)? {
            JobPhase::Active { runner }
            | JobPhase::Completed {
                runner: Some(runner),
                ..
            } => (
                &runner.pending,
                runner.jit_runner_id,
                &mut runner.assigned,
                &runner.run_id,
            ),
            JobPhase::Provisioning {
                pending,
                jit_runner_id: Some(jit),
                assigned,
                run_id,
                ..
            } => (&*pending, *jit, assigned, &*run_id),
            _ => return None,
        };
        if pending.attempts != *attempt
            || pending.repo != *repo
            || github_id.is_some_and(|id| id != jit)
        {
            return None;
        }
        *assigned = true;
        self.cleanup
            .retain(|c| !matches!(c, Cleanup::CheckIdle(_, r, _) if r == run));
        Some((*owner, run.clone()))
    }

    /// Records the actual assignment even if the requesting job already finished
    pub fn in_progress(&mut self, repo: &RepoSlug, assignment: &Assignment) {
        self.assign(repo, assignment);
    }

    fn terminal(&mut self, id: WorkflowJobId, now: UnixMillis, reason: JobCompletionReason) {
        self.rows.insert(
            id,
            JobPhase::Completed {
                completed_at: now,
                reason,
                runner: None,
            },
        );
    }

    /// Tombstones the delivered job while releasing only its actual executor
    pub fn mark_completed(
        &mut self,
        id: WorkflowJobId,
        repo: &RepoSlug,
        assignment: &Assignment,
        now: UnixMillis,
    ) {
        if let Some((owner, run)) = self.assign(repo, assignment) {
            self.schedule(Cleanup::Release(run));
            if let Some(JobPhase::Completed { runner, .. }) = self.rows.get_mut(&owner) {
                *runner = None;
            } else {
                self.terminal(owner, now, JobCompletionReason::LeaseEnded);
            }
        }
        let runner = match self.get(id) {
            Some(JobPhase::Completed {
                reason: JobCompletionReason::WebhookCompleted,
                ..
            }) => return,
            Some(JobPhase::Active { runner }) => Some(runner.clone()),
            // assignment may arrive while the run is still returning its lease
            Some(JobPhase::Provisioning {
                pending,
                run_id,
                jit_runner_id: Some(jit),
                assigned: true,
                ..
            }) => Some(Box::new(Runner {
                pending: pending.clone(),
                run_id: run_id.clone(),
                jit_runner_id: *jit,
                assigned: true,
                recheck_at: UnixMillis::EPOCH,
            })),
            Some(JobPhase::Provisioning { .. }) => {
                self.abandon(id);
                None
            }
            _ => None,
        };
        if let Some(r) = &runner
            && !r.assigned
            && matches!(assignment, Assignment::Unassigned)
        {
            self.schedule(Cleanup::CheckIdle(
                id,
                r.run_id.clone(),
                Registration::new(&r.pending, r.jit_runner_id),
            ));
        }
        self.rows.insert(
            id,
            JobPhase::Completed {
                completed_at: now,
                reason: JobCompletionReason::WebhookCompleted,
                runner,
            },
        );
    }

    /// Defers only the operation that received a retry delay
    pub fn defer_delete(&mut self, registration: &Registration, at: UnixMillis) {
        for item in &mut self.cleanup {
            if let Cleanup::Unregister(reg) | Cleanup::CheckIdle(_, _, reg) = item
                && reg == registration
            {
                reg.retry_at = at;
            }
        }
    }

    /// Keeps an ended attempt until GitHub can answer the queue check
    pub fn defer_recheck(&mut self, id: WorkflowJobId, run: &RunId, at: UnixMillis) {
        if let Some(JobPhase::Active { runner }) = self.rows.get_mut(&id)
            && &runner.run_id == run
        {
            runner.recheck_at = at.min(runner.pending.expires_at);
        }
    }

    /// Retires only the specific run whose release was confirmed
    pub fn confirm_release(&mut self, run: &RunId) {
        self.cleanup
            .retain(|item| !matches!(item, Cleanup::Release(id) if id == run));
    }

    /// A busy or missing runner provides no proof that it is safe to kill the VM
    pub fn confirm_delete(&mut self, registration: &Registration, result: Deletion) {
        let Some(i) = self.cleanup.iter().position(|item| match item {
            Cleanup::Unregister(reg) | Cleanup::CheckIdle(_, _, reg) => reg == registration,
            Cleanup::Release(_) => false,
        }) else {
            return;
        };
        if let Cleanup::CheckIdle(owner, run, _) = self.cleanup.remove(i)
            && let Some(JobPhase::Completed { runner, .. }) = self.rows.get_mut(&owner)
            && let Some(r) = runner
            && r.run_id == run
        {
            if result == Deletion::Deleted {
                *runner = None;
                self.schedule(Cleanup::Release(run));
            } else if result == Deletion::Busy {
                r.assigned = true;
            }
        }
    }

    fn abandon(&mut self, id: WorkflowJobId) {
        if let Some(JobPhase::Provisioning {
            pending,
            run_id,
            jit_runner_id,
            ..
        }) = self.get(id)
        {
            let run = run_id.clone();
            if let Some(jit) = jit_runner_id {
                self.schedule(Cleanup::Unregister(Registration::new(pending, *jit)));
            }
            self.schedule(Cleanup::Release(run));
        }
    }

    /// Ends a claim after failed policy verification
    pub fn mark_policy_rejected(&mut self, id: WorkflowJobId, now: UnixMillis) {
        if matches!(self.get(id), Some(JobPhase::Provisioning { .. })) {
            self.terminal(id, now, JobCompletionReason::PolicyRejected);
        }
    }

    /// Ends a claim after permanent failure
    pub fn mark_provision_failed(&mut self, id: WorkflowJobId, now: UnixMillis) {
        if let Some(JobPhase::Provisioning { jit_runner_id, .. }) = self.get(id) {
            if jit_runner_id.is_some() {
                self.abandon(id);
            }
            self.terminal(id, now, JobCompletionReason::ProvisionFailed);
        }
    }

    fn retry(
        &mut self,
        id: WorkflowJobId,
        mut pending: PendingJob,
        delay: Duration,
        now: UnixMillis,
    ) {
        if now >= pending.expires_at {
            self.terminal(id, now, JobCompletionReason::QueueExpired);
        } else if pending.attempts == u16::MAX {
            self.terminal(id, now, JobCompletionReason::ProvisionFailed);
        } else {
            if let Some(route) = self.config.labels.get(&pending.matched_label) {
                pending.class = route.class.clone();
            }
            self.rows.insert(
                id,
                JobPhase::Deferred {
                    pending,
                    next_retry_at: now.saturating_add(delay),
                },
            );
        }
    }

    /// Releases the slot without resetting the queue timeout
    pub fn mark_provision_deferred(&mut self, id: WorkflowJobId, delay: Duration, now: UnixMillis) {
        if let Some(JobPhase::Provisioning {
            pending,
            jit_runner_id,
            ..
        }) = self.get(id)
        {
            let pending = pending.clone();
            if jit_runner_id.is_some() {
                self.abandon(id);
            }
            self.retry(id, pending, delay, now);
        }
    }

    /// Requeues only an unassigned, ended attempt that GitHub still lists as queued
    pub fn reconcile_ended(
        &mut self,
        id: WorkflowJobId,
        run: &RunId,
        queued: bool,
        now: UnixMillis,
    ) {
        let Some(phase) = self.get(id) else { return };
        let (runner, completed) = match phase {
            JobPhase::Active { runner } => (runner, None),
            JobPhase::Completed {
                runner: Some(runner),
                completed_at,
                ..
            } => (runner, Some(*completed_at)),
            _ => return,
        };
        if &runner.run_id != run {
            return;
        }
        let runner = runner.clone();
        self.cleanup
            .retain(|c| !matches!(c, Cleanup::CheckIdle(_, r, _) if r == run));
        if !runner.assigned {
            self.schedule(Cleanup::Unregister(Registration::new(
                &runner.pending,
                runner.jit_runner_id,
            )));
        }
        if let Some(at) = completed {
            self.terminal(id, at, JobCompletionReason::WebhookCompleted);
        } else if !runner.assigned && queued && now < runner.pending.expires_at {
            self.retry(id, runner.pending, Duration::from_secs(15), now);
        } else {
            self.terminal(id, now, JobCompletionReason::LeaseEnded);
        }
    }

    /// Expires abandoned claims and queue entries and prunes old tombstones
    pub fn expire_stale(&mut self, now: UnixMillis) -> ExpiredJobs {
        let mut expired = ExpiredJobs::default();
        for (id, phase) in self.iter() {
            match phase {
                JobPhase::Provisioning {
                    claim_expires_at,
                    run_id,
                    ..
                } if *claim_expires_at <= now => expired.provisioning.push((id, run_id.clone())),
                JobPhase::Deferred { pending, .. } if pending.expires_at <= now => {
                    expired.deferred.push(id)
                }
                JobPhase::Completed {
                    runner: None,
                    completed_at,
                    ..
                } if completed_at.saturating_add(TOMBSTONE_TTL) <= now => expired.pruned.push(id),
                _ => {}
            }
        }
        for &(id, ref run) in &expired.provisioning {
            self.schedule(Cleanup::Release(run.clone()));
            self.mark_provision_deferred(id, Duration::from_secs(15), now);
        }
        for &id in &expired.deferred {
            self.terminal(id, now, JobCompletionReason::QueueExpired);
        }
        for id in &expired.pruned {
            self.rows.remove(id);
        }
        expired
    }

    /// Poll live leases even when no other deliveries arrive
    pub fn next_alarm(&self, now: UnixMillis) -> Option<UnixMillis> {
        let available = self.available();
        self.rows
            .values()
            .map(|phase| match phase {
                JobPhase::Provisioning {
                    claim_expires_at, ..
                } => *claim_expires_at,
                JobPhase::Active { runner } if runner.recheck_at > now => runner.recheck_at,
                JobPhase::Active { .. }
                | JobPhase::Completed {
                    runner: Some(_), ..
                } => now.saturating_add(Duration::from_secs(30)),
                JobPhase::Deferred {
                    pending,
                    next_retry_at,
                } if available => pending.expires_at.min(*next_retry_at),
                JobPhase::Deferred { pending, .. } => pending.expires_at,
                JobPhase::Completed { completed_at, .. } => {
                    completed_at.saturating_add(TOMBSTONE_TTL)
                }
            })
            .chain(self.cleanup.iter().map(|item| {
                if item.retry_at() > now {
                    item.retry_at()
                } else {
                    now.saturating_add(Duration::from_secs(10))
                }
            }))
            .min()
            .map(|t| t.max(now))
    }
}
