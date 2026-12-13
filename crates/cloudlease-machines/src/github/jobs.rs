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
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
    time::Duration,
};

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
    /// GitHub confirmed completion on a status read
    JobNoLongerQueued,
    /// Queue deadline elapsed
    QueueExpired,
}

/// Seed and registration attempt encoded in the runner name
pub type RunnerKey = (WorkflowJobId, u16);

/// Job demand independent of the lifetime of any machine
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum JobRecord {
    /// Requires one matching runner
    Waiting {
        /// Original signed delivery
        pending: PendingJob,
        /// Earliest authorization attempt
        next_retry_at: UnixMillis,
    },
    /// GitHub has assigned the job
    Running {
        /// A queued delivery may never have arrived
        pending: Option<PendingJob>,
        /// Managed executor when known
        runner: Option<RunnerKey>,
        /// Retention limit if the completion is lost
        expires_at: UnixMillis,
    },
    /// Replay tombstone
    Completed {
        /// Terminal transition
        completed_at: UnixMillis,
        /// Source of the transition
        reason: JobCompletionReason,
    },
}

/// Assignment while machine creation is outstanding
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pickup {
    /// Capacity still needed
    Available,
    /// Demand disappeared
    Canceled,
    /// GitHub started this job before create returned
    Assigned(WorkflowJobId),
}

/// GitHub controls whether an idle machine can be released
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdleCheck {
    /// Initial pickup deadline
    PickupBy(UnixMillis),
    /// Last deletion returned busy
    RetryAt(UnixMillis),
    /// Cleanup owns the check or GitHub refused access
    Suspended,
}

/// Machine lifecycle
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunnerState {
    /// Interrupted operations recover at claim expiry
    Provisioning {
        /// Candidate in the ordered route
        class_index: usize,
        /// Known after registration returns
        jit_runner_id: Option<NonZeroU64>,
        /// Recovery deadline
        claim_expires_at: UnixMillis,
        /// Current demand for this machine
        pickup: Pickup,
    },
    /// Waiting for GitHub assignment
    Idle {
        /// Confirmed registration
        jit_runner_id: NonZeroU64,
        /// Next registration check
        check: IdleCheck,
    },
    /// GitHub confirmed execution
    Busy {
        /// May be missing after a lost response
        jit_runner_id: Option<NonZeroU64>,
        /// Actual job
        job_id: WorkflowJobId,
    },
}

/// Independent ownership of a single use runner
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerRecord {
    /// Repository scope
    pub repo: RepoSlug,
    /// Pool selected by the original delivery
    pub label: RunnerLabel,
    /// App authorization scope
    pub installation_id: Option<InstallationId>,
    /// Billable run
    pub run_id: RunId,
    /// Order for surplus removal
    pub claimed_at: UnixMillis,
    /// Current machine state
    pub state: RunnerState,
}

impl RunnerRecord {
    fn available(&self) -> bool {
        matches!(
            self.state,
            RunnerState::Idle { .. }
                | RunnerState::Provisioning {
                    pickup: Pickup::Available,
                    ..
                }
        )
    }
    fn registration(&self, key: RunnerKey, id: Option<NonZeroU64>) -> Registration {
        Registration {
            repo: self.repo.clone(),
            installation_id: self.installation_id,
            key,
            id,
        }
    }
}

/// Exact durable registration identity even when the response was lost
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    /// Repository scope
    pub repo: RepoSlug,
    /// Installation for App auth
    pub installation_id: Option<InstallationId>,
    /// Deterministic name components
    pub key: RunnerKey,
    /// Server identifier when known
    pub id: Option<NonZeroU64>,
}

/// Work returned to the provisioning pipeline
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    /// Seed delivery
    pub job_id: WorkflowJobId,
    /// Immutable snapshot for this attempt
    pub pending: PendingJob,
    /// First candidate run
    pub run_id: RunId,
}

/// Maximum time to wait for pickup after VM creation
pub const IDLE_PICKUP_TIMEOUT: Duration = Duration::from_secs(600);

/// Outcome of a failed cleanup request
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupFailure {
    /// Minimum delay from the service
    Retry(Duration),
    /// Requires operator intervention
    Permanent,
}

/// Persisted retry state for one independent cleanup operation
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupItem {
    /// Operation to retry
    pub action: Cleanup,
    /// Consecutive failures
    pub attempts: u16,
    /// Earliest next attempt
    pub retry_at: UnixMillis,
    /// Permanent failure already reported
    pub alerted: bool,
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
    /// Maps registration responses to cleanup outcomes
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
    CheckIdle(Registration),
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
    jobs: BTreeMap<WorkflowJobId, JobRecord>,
    runners: BTreeMap<RunnerKey, RunnerRecord>,
    cleanup: Vec<CleanupItem>,
}

impl<'a> GithubJobs<'a> {
    /// Empty coordinator
    pub fn new(config: &'a GithubActionsConfig) -> Self {
        Self::restore(config, BTreeMap::new(), BTreeMap::new(), vec![])
    }
    /// Restores a transaction snapshot
    pub fn restore(
        config: &'a GithubActionsConfig,
        jobs: BTreeMap<WorkflowJobId, JobRecord>,
        runners: BTreeMap<RunnerKey, RunnerRecord>,
        cleanup: Vec<CleanupItem>,
    ) -> Self {
        Self {
            config,
            jobs,
            runners,
            cleanup,
        }
    }
    /// Job lifecycle by delivered ID
    pub fn get(&self, id: WorkflowJobId) -> Option<&JobRecord> {
        self.jobs.get(&id)
    }
    /// All durable jobs
    pub fn iter(&self) -> impl Iterator<Item = (WorkflowJobId, &JobRecord)> {
        self.jobs.iter().map(|(&id, r)| (id, r))
    }
    /// All reservations and machines
    pub fn runners(&self) -> impl Iterator<Item = (RunnerKey, &RunnerRecord)> {
        self.runners.iter().map(|(&k, r)| (k, r))
    }
    /// Reservations and machines still tracked
    pub fn active_count(&self) -> usize {
        self.runners.len()
    }
    /// Outstanding external work
    pub fn cleanup(&self) -> &[CleanupItem] {
        &self.cleanup
    }
    fn available(&self) -> bool {
        self.runners.len()
            + self
                .cleanup
                .iter()
                .filter(|i| matches!(i.action, Cleanup::Release(_)))
                .count()
            < usize::from(self.config.max_concurrent_jobs.get())
    }
    fn waiting(&self) -> impl Iterator<Item = (WorkflowJobId, &PendingJob, UnixMillis)> {
        self.iter().filter_map(|(id, r)| match r {
            JobRecord::Waiting {
                pending,
                next_retry_at,
            } => Some((id, pending, *next_retry_at)),
            _ => None,
        })
    }
    fn balance(&self, repo: &RepoSlug, label: &RunnerLabel) -> (usize, usize) {
        (
            self.waiting()
                .filter(|(_, p, _)| &p.repo == repo && &p.matched_label == label)
                .count(),
            self.runners
                .values()
                .filter(|r| &r.repo == repo && &r.label == label && r.available())
                .count(),
        )
    }
    fn full(&self) -> bool {
        let pools = self
            .waiting()
            .map(|(_, p, _)| (&p.repo, &p.matched_label))
            .collect::<BTreeSet<_>>();
        pools
            .into_iter()
            .map(|(repo, label)| {
                let (jobs, free) = self.balance(repo, label);
                jobs.saturating_sub(free)
            })
            .sum::<usize>()
            >= usize::from(self.config.max_pending_jobs.get())
    }
    /// Queues a delivery without starting external work
    pub fn enqueue(&mut self, job: &MatchedJob, now: UnixMillis) -> Admission {
        let id = job.job_id;
        // a new queue delivery after lease loss still needs the live GitHub check
        if let Some(JobRecord::Running {
            pending: Some(pending),
            runner: None,
            ..
        }) = self.get(id)
            && pending.repo == job.repo
            && pending.expires_at > now
        {
            self.jobs.insert(
                id,
                JobRecord::Waiting {
                    pending: pending.clone(),
                    next_retry_at: now,
                },
            );
            return Admission::Enqueued;
        }
        if let Some(row) = self.get(id) {
            return if matches!(row, JobRecord::Completed { .. }) {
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
        self.jobs.insert(
            id,
            JobRecord::Waiting {
                pending,
                next_retry_at: now,
            },
        );
        Admission::Enqueued
    }
    fn eligible(&self, id: WorkflowJobId, p: &PendingJob) -> bool {
        let (jobs, free) = self.balance(&p.repo, &p.matched_label);
        jobs > free
            && p.attempts < u16::MAX
            && !self
                .runners()
                .any(|((seed, _), r)| seed == id && r.available())
    }
    /// Reserves one missing runner while retaining demand until actual pickup
    pub fn claim(&mut self, now: UnixMillis) -> Option<Claim> {
        if !self.available() {
            return None;
        }
        let id = self
            .waiting()
            .filter(|(id, p, t)| *t <= now && now < p.expires_at && self.eligible(*id, p))
            .min_by_key(|(id, p, _)| (p.queued_at, *id))?
            .0;
        let JobRecord::Waiting { pending, .. } = self.jobs.get_mut(&id)? else {
            return None;
        };
        pending.attempts += 1;
        let run_id = RunId::derive(
            &self.config.app,
            job_run_request_id(&pending.repo, id, &pending.class, pending.attempts),
        );
        self.runners.insert(
            (id, pending.attempts),
            RunnerRecord {
                repo: pending.repo.clone(),
                label: pending.matched_label.clone(),
                installation_id: pending.installation_id,
                run_id: run_id.clone(),
                claimed_at: now,
                state: RunnerState::Provisioning {
                    class_index: 0,
                    jit_runner_id: None,
                    claim_expires_at: now.saturating_add(CLAIM_TTL),
                    pickup: Pickup::Available,
                },
            },
        );
        Some(Claim {
            job_id: id,
            pending: pending.clone(),
            run_id,
        })
    }
    /// Advances a released stockout to the next class
    pub fn next_candidate(&mut self, key: RunnerKey) -> Option<(ClassName, RunId)> {
        let r = self.runners.get_mut(&key)?;
        let RunnerState::Provisioning {
            class_index,
            pickup: Pickup::Available,
            ..
        } = &mut r.state
        else {
            return None;
        };
        let class = self
            .config
            .labels
            .get(&r.label)?
            .candidate_classes()
            .nth(*class_index + 1)?
            .clone();
        *class_index += 1;
        r.run_id = RunId::derive(
            &self.config.app,
            job_run_request_id(&r.repo, key.0, &class, key.1),
        );
        Some((class, r.run_id.clone()))
    }
    fn schedule(&mut self, action: Cleanup) {
        if !self.cleanup.iter().any(|i| i.action == action) {
            self.cleanup.push(CleanupItem {
                action,
                attempts: 0,
                retry_at: UnixMillis::EPOCH,
                alerted: false,
            });
        }
    }
    /// Saves the registration before creating a VM
    pub fn register(&mut self, job: &MatchedJob, attempt: u16, id: NonZeroU64) -> bool {
        let key = (job.job_id, attempt);
        if let Some(r) = self.runners.get_mut(&key)
            && let RunnerState::Provisioning {
                jit_runner_id,
                pickup,
                ..
            } = &mut r.state
        {
            *jit_runner_id = Some(id);
            if *pickup != Pickup::Canceled {
                return true;
            }
            self.runners.remove(&key);
        }
        self.schedule(Cleanup::Unregister(Registration {
            repo: job.repo.clone(),
            installation_id: job.installation_id,
            key,
            id: Some(id),
        }));
        false
    }
    /// Commits VM ownership or releases a late result
    pub fn mark_provisioned(&mut self, key: RunnerKey, lease: MachineId, now: UnixMillis) -> bool {
        if let Some(r) = self.runners.get_mut(&key)
            && r.run_id == lease.run
        {
            match r.state {
                RunnerState::Provisioning {
                    pickup: Pickup::Canceled,
                    ..
                } => self.abandon(key),
                RunnerState::Provisioning {
                    pickup: Pickup::Available,
                    jit_runner_id: Some(id),
                    ..
                } => {
                    r.state = RunnerState::Idle {
                        jit_runner_id: id,
                        check: IdleCheck::PickupBy(now.saturating_add(IDLE_PICKUP_TIMEOUT)),
                    };
                    return true;
                }
                RunnerState::Provisioning {
                    pickup: Pickup::Assigned(job_id),
                    jit_runner_id,
                    ..
                } => {
                    r.state = RunnerState::Busy {
                        job_id,
                        jit_runner_id,
                    };
                    return true;
                }
                RunnerState::Idle { .. } | RunnerState::Busy { .. } => return true,
                _ => {}
            }
        }
        self.schedule(Cleanup::Release(lease.run));
        false
    }
    fn assign(
        &mut self,
        id: WorkflowJobId,
        repo: &RepoSlug,
        assignment: &Assignment,
    ) -> Option<RunnerKey> {
        let Assignment::Managed(seed, attempt, gh) = *assignment else {
            return None;
        };
        let key = (seed, attempt);
        let r = self.runners.get_mut(&key)?;
        if &r.repo != repo {
            return None;
        }
        let compatible = |jit: Option<NonZeroU64>| gh.is_none() || jit.is_none() || jit == gh;
        match &mut r.state {
            RunnerState::Provisioning {
                pickup,
                jit_runner_id,
                ..
            } if compatible(*jit_runner_id)
                && !matches!(*pickup, Pickup::Assigned(other) if other != id) =>
            {
                *pickup = Pickup::Assigned(id);
                *jit_runner_id = jit_runner_id.or(gh);
            }
            RunnerState::Idle { jit_runner_id, .. } if compatible(Some(*jit_runner_id)) => {
                r.state = RunnerState::Busy {
                    job_id: id,
                    jit_runner_id: Some(*jit_runner_id),
                };
            }
            RunnerState::Busy {
                job_id,
                jit_runner_id,
            } if *job_id == id && compatible(*jit_runner_id) => {}
            _ => return None,
        }
        self.cancel_check(key);
        Some(key)
    }
    fn cancel_check(&mut self, key: RunnerKey) {
        self.cleanup
            .retain(|i| !matches!(&i.action,Cleanup::CheckIdle(reg) if reg.key==key));
    }
    /// Records the actual executing job even if its queue delivery was lost
    pub fn in_progress(
        &mut self,
        id: WorkflowJobId,
        repo: &RepoSlug,
        assignment: &Assignment,
        now: UnixMillis,
    ) {
        if matches!(self.get(id), Some(JobRecord::Completed { .. })) {
            return;
        }
        let runner = self.assign(id, repo, assignment);
        let (pending, runner, expires_at) = match self.jobs.remove(&id) {
            Some(JobRecord::Waiting { pending, .. }) => {
                (Some(pending), runner, now.saturating_add(TOMBSTONE_TTL))
            }
            Some(JobRecord::Running {
                pending,
                runner: old,
                expires_at,
            }) => (pending, runner.or(old), expires_at),
            _ => (None, runner, now.saturating_add(TOMBSTONE_TTL)),
        };
        self.jobs.insert(
            id,
            JobRecord::Running {
                pending,
                runner,
                expires_at,
            },
        );
        self.surplus();
    }
    /// Completes only the delivered job and releases its executor
    pub fn mark_completed(
        &mut self,
        id: WorkflowJobId,
        repo: &RepoSlug,
        assignment: &Assignment,
        now: UnixMillis,
    ) {
        self.complete(
            id,
            repo,
            assignment,
            now,
            JobCompletionReason::WebhookCompleted,
        );
    }
    /// Applies authoritative completion from the job API or webhook
    pub fn complete(
        &mut self,
        id: WorkflowJobId,
        repo: &RepoSlug,
        assignment: &Assignment,
        now: UnixMillis,
        reason: JobCompletionReason,
    ) {
        let key = self
            .assign(id, repo, assignment)
            .or_else(|| match self.get(id)? {
                JobRecord::Running { runner, .. } => *runner,
                _ => None,
            });
        if let Some(key) = key
            && let Some(r) = self.runners.remove(&key)
        {
            self.schedule(Cleanup::Release(r.run_id))
        }
        if !matches!(self.get(id), Some(JobRecord::Completed { .. })) {
            self.jobs.insert(
                id,
                JobRecord::Completed {
                    completed_at: now,
                    reason,
                },
            );
        }
        self.surplus()
    }
    fn check_idle(&mut self, key: RunnerKey) {
        if let Some(r) = self.runners.get_mut(&key)
            && let RunnerState::Idle {
                jit_runner_id,
                check,
            } = &mut r.state
        {
            *check = IdleCheck::Suspended;
            let id = *jit_runner_id;
            let reg = r.registration(key, Some(id));
            self.schedule(Cleanup::CheckIdle(reg));
        }
    }
    fn surplus(&mut self) {
        let mut pools = BTreeMap::new();
        for (key, r) in self.runners().filter(|(_, r)| r.available()) {
            pools
                .entry((r.repo.clone(), r.label.clone()))
                .or_insert_with(Vec::new)
                .push((r.claimed_at, key));
        }
        for ((repo, label), mut keys) in pools {
            let (waiting, free) = self.balance(&repo, &label);
            keys.sort_unstable();
            for (_, key) in keys.into_iter().take(free.saturating_sub(waiting)) {
                match &mut self.runners.get_mut(&key).expect("pool member").state {
                    RunnerState::Provisioning { pickup, .. } => *pickup = Pickup::Canceled,
                    RunnerState::Idle {
                        check: IdleCheck::PickupBy(_),
                        ..
                    } => self.check_idle(key),
                    _ => {}
                }
            }
        }
    }
    fn abandon(&mut self, key: RunnerKey) {
        if let Some(r) = self.runners.remove(&key) {
            if let RunnerState::Provisioning { jit_runner_id, .. } = r.state {
                self.schedule(Cleanup::Unregister(r.registration(key, jit_runner_id)));
            }
            self.schedule(Cleanup::Release(r.run_id));
        }
    }
    /// Removes a reservation before registration starts
    pub fn discard(&mut self, key: RunnerKey) {
        if matches!(
            self.runners.get(&key).map(|r| &r.state),
            Some(RunnerState::Provisioning {
                pickup: Pickup::Available | Pickup::Canceled,
                jit_runner_id: None,
                ..
            })
        ) {
            self.runners.remove(&key);
        }
    }
    /// Rejects a queued job before starting a machine
    pub fn reject(&mut self, key: RunnerKey, now: UnixMillis) {
        self.discard(key);
        if matches!(self.get(key.0), Some(JobRecord::Waiting { .. })) {
            self.jobs.insert(
                key.0,
                JobRecord::Completed {
                    completed_at: now,
                    reason: JobCompletionReason::PolicyRejected,
                },
            );
            self.surplus();
        }
    }
    /// Defers demand after a failed attempt, recovering uncertain registrations
    pub fn defer(&mut self, key: RunnerKey, delay: Duration, now: UnixMillis) {
        if matches!(
            self.runners.get(&key).map(|r| &r.state),
            Some(RunnerState::Provisioning {
                pickup: Pickup::Available | Pickup::Canceled,
                ..
            })
        ) {
            self.abandon(key);
        }
        if let Some(JobRecord::Waiting {
            pending,
            next_retry_at,
        }) = self.jobs.get_mut(&key.0)
            && pending.attempts == key.1
        {
            *next_retry_at = now.saturating_add(delay);
        }
    }
    /// Removes an ended machine without completing its seed
    pub fn reconcile_ended(&mut self, key: RunnerKey, now: UnixMillis) {
        let Some(r) = self.runners.remove(&key) else {
            return;
        };
        self.cancel_check(key);
        match r.state {
            RunnerState::Idle { jit_runner_id, .. } => {
                self.schedule(Cleanup::Unregister(
                    r.registration(key, Some(jit_runner_id)),
                ));
                self.defer(key, Duration::from_secs(15), now);
            }
            RunnerState::Busy { job_id, .. } => {
                if let Some(JobRecord::Running { runner, .. }) = self.jobs.get_mut(&job_id) {
                    *runner = None
                }
            }
            RunnerState::Provisioning { .. } => {
                self.runners.insert(key, r);
            }
        }
    }
    /// Acknowledges release independently of GitHub cleanup
    pub fn confirm_release(&mut self, run: &RunId) {
        self.cleanup
            .retain(|i| !matches!(&i.action,Cleanup::Release(r) if r==run));
    }
    /// A busy registration protects the machine until the next check
    pub fn confirm_delete(&mut self, reg: &Registration, result: Deletion, now: UnixMillis) {
        let Some(index) = self.cleanup.iter().position(
            |i| matches!(&i.action,Cleanup::CheckIdle(r)|Cleanup::Unregister(r) if r==reg),
        ) else {
            return;
        };
        if matches!(self.cleanup.remove(index).action, Cleanup::CheckIdle(_))
            && let Some(r) = self.runners.get_mut(&reg.key)
            && let RunnerState::Idle { check, .. } = &mut r.state
        {
            if result == Deletion::Busy {
                *check = IdleCheck::RetryAt(now.saturating_add(Duration::from_secs(120)));
            } else if let Some(r) = self.runners.remove(&reg.key) {
                self.schedule(Cleanup::Release(r.run_id))
            }
        }
    }
    /// Persists backoff and returns whether a permanent error needs its first alert
    pub fn cleanup_failed(
        &mut self,
        item: &CleanupItem,
        failure: CleanupFailure,
        now: UnixMillis,
    ) -> bool {
        let Some(index) = self.cleanup.iter().position(|i| i == item) else {
            return false;
        };
        let work = &mut self.cleanup[index];
        work.attempts = work.attempts.saturating_add(1);
        let backoff = Duration::from_secs((10 << ((work.attempts - 1).min(7))).min(900));
        if let CleanupFailure::Retry(delay) = failure {
            work.retry_at = now.saturating_add(delay.max(backoff));
            return false;
        }
        work.alerted = true;
        if matches!(work.action, Cleanup::Release(_)) {
            work.retry_at = now.saturating_add(Duration::from_secs(3600));
        } else {
            self.cleanup.remove(index);
        }
        !item.alerted
    }
    /// Recovers interrupted claims, expires demand and checks overdue idle machines
    pub fn expire_stale(&mut self, now: UnixMillis) -> ExpiredJobs {
        let mut expired = ExpiredJobs::default();
        for (id, job) in self.iter() {
            match job {
                JobRecord::Waiting { pending, .. } if pending.expires_at <= now => {
                    expired.deferred.push(id)
                }
                JobRecord::Running {
                    expires_at,
                    runner: None,
                    ..
                } if *expires_at <= now => expired.pruned.push(id),
                JobRecord::Completed { completed_at, .. }
                    if completed_at.saturating_add(TOMBSTONE_TTL) <= now =>
                {
                    expired.pruned.push(id)
                }
                _ => {}
            }
        }
        for &id in &expired.deferred {
            self.jobs.insert(
                id,
                JobRecord::Completed {
                    completed_at: now,
                    reason: JobCompletionReason::QueueExpired,
                },
            );
        }
        for id in &expired.pruned {
            self.jobs.remove(id);
        }
        for key in self.runners.keys().copied().collect::<Vec<_>>() {
            let r = self.runners.get_mut(&key).expect("existing runner");
            match r.state {
                RunnerState::Provisioning {
                    claim_expires_at,
                    pickup,
                    jit_runner_id,
                    ..
                } if claim_expires_at <= now => {
                    if let Pickup::Assigned(job_id) = pickup {
                        r.state = RunnerState::Busy {
                            job_id,
                            jit_runner_id,
                        }
                    } else {
                        expired.provisioning.push((key.0, r.run_id.clone()));
                        self.defer(key, Duration::from_secs(15), now)
                    }
                }
                RunnerState::Idle {
                    check: IdleCheck::PickupBy(t) | IdleCheck::RetryAt(t),
                    ..
                } if t <= now => self.check_idle(key),
                _ => {}
            }
        }
        if !expired.deferred.is_empty() {
            self.surplus()
        }
        expired
    }
    /// Earliest meaningful transition across all three tables
    pub fn next_alarm(&self, now: UnixMillis) -> Option<UnixMillis> {
        let available = self.available();
        let recheck = now.saturating_add(Duration::from_secs(30));
        self.iter()
            .filter_map(|(id, job)| match job {
                JobRecord::Waiting {
                    pending,
                    next_retry_at,
                } if available && self.eligible(id, pending) => {
                    Some(pending.expires_at.min(*next_retry_at))
                }
                JobRecord::Waiting { pending, .. } => Some(pending.expires_at),
                JobRecord::Running {
                    runner: None,
                    expires_at,
                    ..
                } => Some(*expires_at),
                JobRecord::Running { .. } => None,
                JobRecord::Completed { completed_at, .. } => {
                    Some(completed_at.saturating_add(TOMBSTONE_TTL))
                }
            })
            .chain(self.runners.values().map(|r| match r.state {
                RunnerState::Provisioning {
                    claim_expires_at, ..
                } => claim_expires_at,
                RunnerState::Idle {
                    check: IdleCheck::PickupBy(t) | IdleCheck::RetryAt(t),
                    ..
                } => t.min(recheck),
                _ => recheck,
            }))
            .chain(self.cleanup.iter().map(|i| {
                if i.retry_at > now {
                    i.retry_at
                } else {
                    now.saturating_add(Duration::from_secs(10))
                }
            }))
            .min()
            .map(|t| t.max(now))
    }
}
