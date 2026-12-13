//! GitHub job coordination against real run handlers and simulated GCP Spot

use cloudlease_machines::{
    github::{
        auth::EncodedJitConfig,
        boot::{build_machine_request, build_run_request},
        config::GithubActionsConfig,
        jobs::{
            CLAIM_TTL, ClaimResult, GithubJobs, JobCompletionReason, JobPhase, ProvisionResult,
        },
        policy::{QueuedWebhookDecision, evaluate_queued_webhook},
        types::WorkflowJobId,
        webhook::{GithubWebhookEvent, parse_webhook},
    },
    ids::RunId,
    object::Body,
    wire::{
        ApiError, Caller, ErrorCode, LeaseView, ReleaseRunRequest, RunAction, RunCall,
        RunReleaseReason, RunState,
    },
};
use cloudlease_sim::github::Fleet;
use serde_json::json;
use std::{num::NonZeroU64, time::Duration};

const REPO: &str = "praveenperera/warpspec";
const OWNER: &str = "praveenperera";
const RETRY: Duration = Duration::from_secs(30);

fn id(n: u64) -> WorkflowJobId {
    WorkflowJobId(NonZeroU64::new(n).unwrap())
}

fn settings(fleet: &Fleet, limit: u16) -> GithubActionsConfig {
    let value = json!({
        "allowed_repos":[REPO],"allowed_actors":[OWNER],
        "max_concurrent_jobs":limit,"max_pending_jobs":16,"max_queue_wait_secs":7200,
        "runner_version":"2.339.0",
        "runner_sha256_x64":"f0838d46be1acab720e7d01fdb60ff7b3b5b6c763c3de9d045aadfcbbb4a1599",
        "labels":{"cloudlease-64c":{"class":"gcp-64c-n4d","fallback_classes":["gcp-60c"],
            "max_job_minutes":30,"spend_cap_cents":115}}
    });
    GithubActionsConfig::parse(&value.to_string(), fleet.config()).unwrap()
}

struct Driver<'a> {
    fleet: Fleet,
    config: &'a GithubActionsConfig,
    jobs: GithubJobs<'a>,
}

impl<'a> Driver<'a> {
    fn new(fleet: Fleet, config: &'a GithubActionsConfig) -> Self {
        Self {
            fleet,
            config,
            jobs: GithubJobs::new(config),
        }
    }

    fn check(&self) {
        let active = self
            .jobs
            .iter()
            .filter(|(_, phase)| {
                matches!(
                    phase,
                    JobPhase::Active { .. } | JobPhase::Provisioning { .. }
                )
            })
            .count();
        assert_eq!(active, self.jobs.active_count());
        assert!(active <= usize::from(self.config.max_concurrent_jobs.get()));
        let deferred = self
            .jobs
            .iter()
            .filter(|(_, phase)| matches!(phase, JobPhase::Deferred { .. }))
            .count();
        assert!(deferred <= usize::from(self.config.max_pending_jobs.get()));
    }

    fn queue(&mut self, job: WorkflowJobId) -> ClaimResult {
        let body = json!({"action":"queued","repository":{"full_name":REPO},
            "sender":{"login":OWNER},"installation":{"id":1},
            "workflow_job":{"id":job,"run_id":99,"name":"soundness_audit",
                "head_sha":"0123456789012345678901234567890123456789",
                "labels":["self-hosted","linux","cloudlease-64c"],"status":"queued"}});
        let GithubWebhookEvent::WorkflowJob(payload) = parse_webhook(
            Some("workflow_job"),
            Some("delivery"),
            body.to_string().as_bytes(),
        )
        .unwrap() else {
            panic!()
        };
        let QueuedWebhookDecision::VerifyRun(matched) =
            evaluate_queued_webhook(self.config, &payload, true)
        else {
            panic!()
        };
        let result = self.jobs.claim_or_defer(&matched, self.fleet.now());
        self.check();
        result
    }

    fn call(
        &self,
        run: &RunId,
        action: RunAction,
        schedule: Option<u64>,
    ) -> Result<Body, ApiError> {
        self.fleet.call(
            RunCall {
                caller: Caller::Client(self.config.app.clone()),
                run: run.clone(),
                action,
            },
            schedule,
        )
    }

    fn create(&self, job: WorkflowJobId, stock: Stock) -> Result<LeaseView, ApiError> {
        let Some(JobPhase::Provisioning {
            pending, run_id, ..
        }) = self.jobs.get(job)
        else {
            panic!()
        };
        let matched = pending.matched(job, self.config).unwrap();
        let run = build_run_request(
            self.config,
            &matched,
            &pending.class,
            pending.attempts,
            self.fleet.now(),
        );
        assert_eq!(RunId::derive(&self.config.app, run.request_id), *run_id);
        assert!(matches!(
            self.call(run_id, RunAction::Create(run), Some(1))?,
            Body::Run(_)
        ));
        let provider = &self
            .fleet
            .config()
            .class_for(&self.config.app, &pending.class)
            .unwrap()
            .provider;
        let jit = EncodedJitConfig::try_from("dGVzdA==".to_owned()).unwrap();
        let request = build_machine_request(self.config, &matched, jit, provider).unwrap();
        let Body::Lease(lease) = self.call(
            run_id,
            RunAction::CreateMachine(request),
            Some(stock.seed()),
        )?
        else {
            panic!()
        };
        Ok(lease)
    }

    fn release(&self, run: &RunId) {
        let action = RunAction::Release(ReleaseRunRequest {
            reason: RunReleaseReason::Requested,
        });
        let call = RunCall {
            caller: Caller::Client(self.config.app.clone()),
            run: run.clone(),
            action,
        };
        // completion may precede the first call to the claimed object
        match self.fleet.call(call, None) {
            Ok(Body::Run(view)) => assert_ne!(view.state, RunState::Open),
            Err(error) => assert_eq!(error.code, ErrorCode::RunNotFound),
            _ => panic!(),
        }
    }

    fn complete(&mut self, job: WorkflowJobId) {
        if let Some(run) = self.jobs.mark_completed(job, self.fleet.now()) {
            self.release(&run);
        }
        self.check();
    }
}

// replay just the machine call so the provider really refuses the insert,
// independently of the number of webhook retries and sweeps before it
#[derive(Clone, Copy)]
enum Stock {
    Available,
    Empty,
}
impl Stock {
    fn seed(self) -> u64 {
        match self {
            Self::Available => 0,
            Self::Empty => 1,
        }
    }
}

impl Driver<'_> {
    fn provision(&mut self, job: WorkflowJobId, stock: Stock) {
        let before = self.fleet.counts().2;
        let lease = self.create(job, stock).unwrap();
        match stock {
            Stock::Available => {
                assert!(lease.release.is_none());
                assert_eq!(self.fleet.counts().2, before + 1);
                assert_eq!(
                    self.jobs.mark_provisioned(
                        job,
                        lease.lease_id,
                        lease.hard_deadline_at.0,
                        self.fleet.now()
                    ),
                    ProvisionResult::Active
                );
            }
            Stock::Empty => {
                assert!(lease.release.unwrap().out_of_stock);
                self.release(&lease.run_id);
                assert_eq!(self.fleet.counts().2, before);
                if self.jobs.next_candidate(job).is_none() {
                    self.jobs
                        .mark_provision_deferred(job, RETRY, self.fleet.now());
                }
            }
        }
        self.check();
    }

    fn next(&mut self) -> Option<WorkflowJobId> {
        let claim = self.jobs.next_deferred_to_claim(self.fleet.now());
        self.check();
        claim.map(|row| row.job_id)
    }

    fn reconcile(&mut self) {
        let active: Vec<_> = self
            .jobs
            .iter()
            .filter_map(|(job, phase)| match phase {
                JobPhase::Active { lease_id, .. } => Some((job, lease_id.clone())),
                _ => None,
            })
            .collect();
        for (job, lease) in active {
            let Body::Lease(view) = self
                .call(&lease.run, RunAction::ReadLease(lease.generation), None)
                .unwrap()
            else {
                panic!()
            };
            self.jobs
                .reconcile_active(job, view.release.is_some(), self.fleet.now());
            self.check();
        }
    }

    fn expire(&mut self) {
        for (_, run) in self.jobs.expire_stale(self.fleet.now()).provisioning {
            self.release(&run);
        }
        self.check();
    }

    fn drain(&mut self) {
        for _ in 0..12 {
            self.fleet.advance(Duration::from_secs(300));
            self.fleet.sweep();
            self.expire();
            self.reconcile();
            while let Some(job) = self.next() {
                self.provision(job, Stock::Available);
            }
            if self
                .jobs
                .iter()
                .all(|(_, phase)| matches!(phase, JobPhase::Completed { .. }))
                && self.fleet.counts().2 == 0
            {
                break;
            }
        }
        assert_eq!(self.jobs.active_count(), 0);
        assert!(
            self.jobs
                .iter()
                .all(|(_, phase)| matches!(phase, JobPhase::Completed { .. }))
        );
        self.fleet.assert_drained();
    }
}

#[test]
fn soundness_audit_retries_share_one_run_per_shard_and_drain_in_order() {
    for limit in [4, 10] {
        let fleet = Fleet::new(42);
        let config = settings(&fleet, limit);
        let mut d = Driver::new(fleet, &config);
        let mut waiting = Vec::new();
        let mut batch = Vec::new();
        for n in (1..=18).rev() {
            if n == 5 {
                d.fleet.advance(Duration::from_secs(1));
            }
            let job = id(n);
            let at = d.fleet.now();
            if batch.len() < usize::from(limit) {
                assert!(matches!(d.queue(job), ClaimResult::Claimed { .. }));
                batch.push(job);
            } else {
                assert_eq!(d.queue(job), ClaimResult::Deferred);
                waiting.push((at, job));
            }
            assert_eq!(d.queue(job), ClaimResult::Duplicate);
        }
        waiting.sort_unstable();
        let mut waiting = waiting.into_iter();
        let mut finished = 0;
        while !batch.is_empty() {
            for &job in &batch {
                d.provision(job, Stock::Available);
                assert_eq!(d.queue(job), ClaimResult::Duplicate);
            }
            assert_eq!(
                d.fleet.counts(),
                (finished + batch.len(), batch.len(), batch.len())
            );
            assert_eq!(d.next(), None);
            for job in batch.drain(..) {
                d.complete(job);
                assert_eq!(d.queue(job), ClaimResult::AlreadyCompleted);
                finished += 1;
            }
            // deletion is asynchronous and still counts toward the hourly limit
            d.fleet.advance(Duration::from_secs(600));
            assert_eq!(d.fleet.counts().2, 0);
            while let Some(job) = d.next() {
                assert_eq!(job, waiting.next().unwrap().1);
                batch.push(job);
            }
        }
        assert_eq!(finished, 18);
        assert_eq!(d.fleet.counts(), (18, 0, 0));
        d.drain();
    }
}

#[test]
fn completion_before_queue_never_opens_a_run() {
    let fleet = Fleet::new(1);
    let config = settings(&fleet, 1);
    let mut d = Driver::new(fleet, &config);
    d.complete(id(1));
    assert_eq!(d.queue(id(1)), ClaimResult::AlreadyCompleted);
    assert_eq!(d.fleet.counts(), (0, 0, 0));
    d.drain();
}

#[test]
fn late_create_releases_the_cancelled_run() {
    let fleet = Fleet::new(2);
    let config = settings(&fleet, 1);
    let mut d = Driver::new(fleet, &config);
    d.queue(id(1));
    let lease = d.create(id(1), Stock::Available).unwrap();
    assert_eq!(d.fleet.counts(), (1, 1, 1));
    assert_eq!(
        d.jobs.mark_completed(id(1), d.fleet.now()),
        Some(lease.run_id.clone())
    );
    let ProvisionResult::CompletedDuringProvisioning { run_id } = d.jobs.mark_provisioned(
        id(1),
        lease.lease_id,
        lease.hard_deadline_at.0,
        d.fleet.now(),
    ) else {
        panic!()
    };
    assert_eq!(run_id, lease.run_id);
    d.release(&run_id);
    d.drain();
}

#[test]
fn stockout_returns_the_permit_before_fallback_or_retry() {
    for all_empty in [false, true] {
        let fleet = Fleet::new(3);
        let config = settings(&fleet, 1);
        let mut d = Driver::new(fleet, &config);
        let job = id(1);
        let ClaimResult::Claimed { run_id: first, .. } = d.queue(job) else {
            panic!()
        };
        d.provision(job, Stock::Empty);
        assert_eq!(d.fleet.counts(), (1, 0, 0));
        assert!(
            matches!(d.jobs.get(job), Some(JobPhase::Provisioning { pending, .. }) if pending.class.as_str() == "gcp-60c")
        );
        if all_empty {
            d.provision(job, Stock::Empty);
            assert_eq!(d.fleet.counts(), (2, 0, 0));
            assert_eq!(d.next(), None);
            d.fleet.advance(RETRY);
            assert_eq!(d.next(), Some(job));
            assert!(
                matches!(d.jobs.get(job), Some(JobPhase::Provisioning { run_id, pending, .. })
                    if *run_id != first && pending.class.as_str() == "gcp-64c-n4d" && pending.attempts == 2)
            );
        }
        d.provision(job, Stock::Available);
        assert_eq!(d.fleet.counts(), (if all_empty { 3 } else { 2 }, 1, 1));
        d.complete(job);
        d.drain();
    }
}

#[test]
fn lost_runner_frees_the_slot_without_a_release_webhook() {
    let fleet = Fleet::new(4);
    let config = settings(&fleet, 1);
    let mut d = Driver::new(fleet, &config);
    let ClaimResult::Claimed { run_id, .. } = d.queue(id(1)) else {
        panic!()
    };
    d.provision(id(1), Stock::Available);
    assert_eq!(d.queue(id(2)), ClaimResult::Deferred);
    d.reconcile();
    assert_eq!(d.next(), None);
    let Some(JobPhase::Active { lease_id, .. }) = d.jobs.get(id(1)) else {
        panic!()
    };
    d.fleet.heartbeat(lease_id);
    assert!(d.fleet.preempt(&run_id));
    assert_eq!(d.fleet.counts(), (1, 0, 1));
    d.fleet.advance(Duration::from_secs(900));
    d.fleet.sweep();
    assert_eq!(d.fleet.counts(), (1, 0, 0));
    d.reconcile();
    assert!(matches!(
        d.jobs.get(id(1)),
        Some(JobPhase::Completed {
            reason: JobCompletionReason::LeaseEnded,
            ..
        })
    ));
    assert_eq!(d.next(), Some(id(2)));
    d.provision(id(2), Stock::Available);
    d.complete(id(2));
    d.drain();
}

#[test]
fn abandoned_claim_expires_and_releases_its_orphan() {
    let fleet = Fleet::new(5);
    let config = settings(&fleet, 1);
    let mut d = Driver::new(fleet, &config);
    d.queue(id(1));
    let lease = d.create(id(1), Stock::Available).unwrap();
    assert_eq!(d.queue(id(2)), ClaimResult::Deferred);
    d.expire();
    assert_eq!(d.next(), None);
    d.fleet.advance(CLAIM_TTL);
    let expired = d.jobs.expire_stale(d.fleet.now());
    assert_eq!(expired.provisioning, vec![(id(1), lease.run_id.clone())]);
    d.release(&lease.run_id);
    assert_eq!(d.next(), Some(id(2)));
    d.provision(id(2), Stock::Available);
    d.complete(id(2));
    d.drain();
}

#[test]
fn mixed_deliveries_stockouts_preemptions_and_alarms() {
    for seed in 0..32 {
        eprintln!("GitHub fault seed {seed}");
        let fleet = Fleet::new(seed);
        let mut config = settings(&fleet, 4);
        config.max_pending_jobs = 4.try_into().unwrap();
        let mut d = Driver::new(fleet, &config);
        for _ in 0..80 {
            let job = id(d.fleet.choose(1, 18));
            match d.fleet.choose(0, 9) {
                0..=2 => {
                    d.queue(job);
                }
                3 => d.complete(job),
                4 => {
                    if let Some(JobPhase::Active { run_id, .. }) = d.jobs.get(job) {
                        d.fleet.preempt(run_id);
                    }
                }
                5 => {
                    let secs = d.fleet.choose(1, 300);
                    d.fleet.advance(Duration::from_secs(secs));
                }
                6 => d.fleet.sweep(),
                7 => {
                    d.expire();
                    d.reconcile();
                    d.next();
                }
                _ => {
                    let claim = d.jobs.iter().find_map(|(job, phase)| {
                        matches!(phase, JobPhase::Provisioning { .. }).then_some(job)
                    });
                    if let Some(job) = claim {
                        let stock = if d.fleet.choose(0, 2) == 0 {
                            Stock::Empty
                        } else {
                            Stock::Available
                        };
                        d.provision(job, stock);
                    }
                }
            }
            d.check();
        }
        assert!(d.fleet.counts().0 > 0);
        d.drain();
    }
}

#[test]
fn hourly_cap_refuses_an_eleventh_runner_even_with_a_free_job_slot() {
    let fleet = Fleet::new(6);
    let config = settings(&fleet, 18);
    let mut d = Driver::new(fleet, &config);
    for n in 1..=10 {
        d.queue(id(n));
        d.provision(id(n), Stock::Available);
    }
    assert!(matches!(d.queue(id(11)), ClaimResult::Claimed { .. }));
    let error = d.create(id(11), Stock::Available).unwrap_err();
    assert_eq!(error.code, ErrorCode::SpendCapReached);
    assert_eq!(d.fleet.counts(), (11, 10, 10));
    for n in 1..=11 {
        d.complete(id(n));
    }
    d.drain();
}
