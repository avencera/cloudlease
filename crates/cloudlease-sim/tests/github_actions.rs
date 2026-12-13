//! GitHub job coordination against real run handlers and simulated GCP Spot

use cloudlease_machines::{
    github::{
        auth::{EncodedJitConfig, retry_delay},
        boot::{build_machine_request, build_run_request},
        config::GithubActionsConfig,
        jobs::{
            Admission, Assignment, CLAIM_TTL, Cleanup, CleanupItem, Deletion, GithubJobs,
            JobCompletionReason, JobRecord, LeaseOutcome, Pickup, RunnerKey, RunnerState,
        },
        policy::{QueuedWebhookDecision, evaluate_queued_webhook},
        types::{RepoSlug, WorkflowJobId, runner_name},
        webhook::{GithubWebhookEvent, WebhookSecret, authenticated_settings, parse_webhook},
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

fn repo() -> RepoSlug {
    RepoSlug::parse(REPO).unwrap()
}

fn id(n: u64) -> WorkflowJobId {
    WorkflowJobId(NonZeroU64::new(n).unwrap())
}

fn settings(fleet: &Fleet, limit: u16) -> GithubActionsConfig {
    let value = json!({
        "allowed_push_refs":["refs/tags/v*"],"allowed_repos":[REPO],"allowed_actors":[OWNER],
        "max_concurrent_jobs":limit,"max_pending_jobs":16,"max_queue_wait_secs":7200,
        "runner_version":"2.339.0",
        "runner_sha256_x64":"f0838d46be1acab720e7d01fdb60ff7b3b5b6c763c3de9d045aadfcbbb4a1599",
        "labels":{"cloudlease-32c":{"class":"gcp-64c-n4d","fallback_classes":["gcp-60c"],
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
        let active = self.jobs.runners().count();
        assert_eq!(active, self.jobs.active_count());
        let releasing = self
            .jobs
            .cleanup()
            .iter()
            .filter(|item| matches!(item.action, Cleanup::Release(_)))
            .count();
        assert!(active + releasing <= usize::from(self.config.max_concurrent_jobs.get()));
        let waiting = self
            .jobs
            .iter()
            .filter(|(_, phase)| matches!(phase, JobRecord::Waiting { .. }))
            .count();
        assert!(
            waiting
                <= usize::from(self.config.max_pending_jobs.get())
                    + usize::from(self.config.max_concurrent_jobs.get())
        );
    }

    fn queue(&mut self, job: WorkflowJobId) -> Admission {
        let body = json!({"action":"queued","repository":{"full_name":REPO},
            "sender":{"login":OWNER},"installation":{"id":1},
            "workflow_job":{"id":job,"run_id":99,"name":"soundness_audit",
                "head_sha":"0123456789012345678901234567890123456789",
                "labels":["self-hosted","linux","cloudlease-32c"],"status":"queued"}});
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
        let result = self.jobs.enqueue(&matched, self.fleet.now());
        self.check();
        result
    }

    fn claim(&mut self, job: WorkflowJobId) -> RunId {
        assert_eq!(self.queue(job), Admission::Enqueued);
        assert_eq!(self.next(), Some(job));
        self.jobs
            .runners()
            .find(|((seed, _), _)| *seed == job)
            .unwrap()
            .1
            .run_id
            .clone()
    }
    fn key(&self, job: WorkflowJobId) -> RunnerKey {
        self.jobs
            .runners()
            .find(|((seed, _), r)| {
                *seed == job && matches!(r.state, RunnerState::Provisioning { .. })
            })
            .unwrap()
            .0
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
        let key = self.key(job);
        let runner = self.jobs.runners().find(|(k, _)| *k == key).unwrap().1;
        let RunnerState::Provisioning { class_index, .. } = runner.state else {
            panic!()
        };
        let run_id = &runner.run_id;
        let Some(JobRecord::Waiting { pending, .. }) = self.jobs.get(job) else {
            panic!()
        };
        let mut pending = pending.clone();
        pending.class = self.config.labels[&runner.label]
            .candidate_classes()
            .nth(class_index)
            .unwrap()
            .clone();
        let matched = pending.matched(job, self.config).unwrap();
        let run = build_run_request(
            self.config,
            &matched,
            &pending.class,
            key.1,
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
        let assignment = self
            .jobs
            .runners()
            .find(|((seed, _), _)| *seed == job)
            .map_or(Assignment::Unassigned, |((_, attempt), _)| {
                Assignment::Managed(job, attempt, None)
            });
        self.jobs
            .mark_completed(job, &repo(), &assignment, self.fleet.now());
        self.cleanup();
        self.check();
    }

    fn cleanup(&mut self) {
        while let Some(work) = self.jobs.cleanup().first().cloned() {
            match work.action {
                Cleanup::Release(run) => {
                    self.release(&run);
                    self.jobs.confirm_release(&run);
                }
                Cleanup::Unregister(reg) | Cleanup::CheckIdle(reg) => {
                    self.jobs.confirm_delete(&reg, Deletion::Deleted)
                }
            }
        }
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
        let key = self.key(job);
        let before = self.fleet.counts().2;
        let lease = self.create(job, stock).unwrap();
        match stock {
            Stock::Available => {
                assert!(lease.release.is_none());
                assert_eq!(self.fleet.counts().2, before + 1);
                assert!(self.jobs.mark_provisioned(key, lease.lease_id));
            }
            Stock::Empty => {
                assert!(lease.release.unwrap().out_of_stock);
                self.release(&lease.run_id);
                assert_eq!(self.fleet.counts().2, before);
                if self.jobs.next_candidate(key).is_none() {
                    self.jobs.defer(key, RETRY, self.fleet.now());
                    self.cleanup();
                }
            }
        }
        self.check();
    }

    fn next(&mut self) -> Option<WorkflowJobId> {
        let claim = self.jobs.claim(self.fleet.now());
        if let Some(row) = &claim {
            let matched = row.pending.matched(row.job_id, self.config).unwrap();
            assert!(
                self.jobs
                    .register(&matched, row.pending.attempts, row.job_id.0)
            );
        }
        self.check();
        claim.map(|row| row.job_id)
    }

    fn reconcile(&mut self) {
        let active: Vec<_> = self
            .jobs
            .runners()
            .filter(|(_, r)| !matches!(r.state, RunnerState::Provisioning { .. }))
            .map(|(key, r)| (key, r.run_id.clone()))
            .collect();
        for (job, run) in active {
            let Body::Run(view) = self.call(&run, RunAction::Read, None).unwrap() else {
                panic!()
            };
            if view.machines[0].release.is_some() {
                self.jobs
                    .reconcile_ended(job, LeaseOutcome::Ended, self.fleet.now());
            }
            self.check();
        }
    }

    fn expire(&mut self) {
        self.jobs.expire_stale(self.fleet.now());
        self.cleanup();
        self.check();
    }

    fn drain(&mut self) {
        for _ in 0..28 {
            self.fleet.advance(Duration::from_secs(300));
            self.fleet.sweep();
            self.expire();
            self.reconcile();
            while let Some(job) = self.next() {
                self.provision(job, Stock::Available);
                self.complete(job);
            }
            if self
                .jobs
                .iter()
                .all(|(_, phase)| matches!(phase, JobRecord::Completed { .. }))
                && self.fleet.counts().2 == 0
            {
                break;
            }
        }
        assert_eq!(self.jobs.active_count(), 0);
        assert!(
            self.jobs
                .iter()
                .all(|(_, phase)| matches!(phase, JobRecord::Completed { .. }))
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
                d.claim(job);
                batch.push(job);
            } else {
                assert_eq!(d.queue(job), Admission::Enqueued);
                waiting.push((at, job));
            }
            assert_eq!(d.queue(job), Admission::Duplicate);
        }
        waiting.sort_unstable();
        let mut waiting = waiting.into_iter();
        let mut finished = 0;
        while !batch.is_empty() {
            for &job in &batch {
                d.provision(job, Stock::Available);
                assert_eq!(d.queue(job), Admission::Duplicate);
            }
            assert_eq!(
                d.fleet.counts(),
                (finished + batch.len(), batch.len(), batch.len())
            );
            assert_eq!(d.next(), None);
            for job in batch.drain(..) {
                d.complete(job);
                assert_eq!(d.queue(job), Admission::AlreadyCompleted);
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
    assert_eq!(d.queue(id(1)), Admission::AlreadyCompleted);
    assert_eq!(d.fleet.counts(), (0, 0, 0));
    d.drain();
}

#[test]
fn late_create_releases_the_cancelled_run() {
    let fleet = Fleet::new(2);
    let config = settings(&fleet, 1);
    let mut d = Driver::new(fleet, &config);
    d.claim(id(1));
    let lease = d.create(id(1), Stock::Available).unwrap();
    assert_eq!(d.fleet.counts(), (1, 1, 1));
    d.jobs
        .mark_completed(id(1), &repo(), &Assignment::Unassigned, d.fleet.now());
    assert!(!d.jobs.mark_provisioned((id(1), 1), lease.lease_id));
    assert!(
        d.jobs
            .cleanup()
            .iter()
            .any(|i| matches!(&i.action,Cleanup::CheckIdle(reg) if reg.key==(id(1),1)))
    );
    d.cleanup();
    d.drain();
}

#[test]
fn stockout_returns_the_permit_before_fallback_or_retry() {
    for all_empty in [false, true] {
        let fleet = Fleet::new(3);
        let config = settings(&fleet, 1);
        let mut d = Driver::new(fleet, &config);
        let job = id(1);
        let first = d.claim(job);
        d.provision(job, Stock::Empty);
        assert_eq!(d.fleet.counts(), (1, 0, 0));
        assert!(matches!(
            d.jobs.runners().next().unwrap().1.state,
            RunnerState::Provisioning { class_index: 1, .. }
        ));
        if all_empty {
            d.provision(job, Stock::Empty);
            assert_eq!(d.fleet.counts(), (2, 0, 0));
            assert_eq!(d.next(), None);
            d.fleet.advance(RETRY);
            assert_eq!(d.next(), Some(job));
            assert!(d.jobs.runners().any(|(key, r)| key == (job, 2)
                && r.run_id != first
                && matches!(r.state, RunnerState::Provisioning { class_index: 0, .. })));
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
    let run_id = d.claim(id(1));
    d.provision(id(1), Stock::Available);
    assert_eq!(d.queue(id(2)), Admission::Enqueued);
    d.reconcile();
    assert_eq!(d.next(), None);
    let Body::Run(view) = d.call(&run_id, RunAction::Read, None).unwrap() else {
        panic!()
    };
    d.fleet.heartbeat(&view.machines[0].lease_id);
    d.jobs.in_progress(
        id(1),
        &repo(),
        &Assignment::Managed(id(1), 1, None),
        d.fleet.now(),
    );
    assert!(d.fleet.preempt(&run_id));
    assert_eq!(d.fleet.counts(), (1, 0, 1));
    d.fleet.advance(Duration::from_secs(900));
    d.fleet.sweep();
    assert_eq!(d.fleet.counts(), (1, 0, 0));
    d.reconcile();
    assert!(matches!(
        d.jobs.get(id(1)),
        Some(JobRecord::Completed {
            reason: JobCompletionReason::LeaseEnded,
            ..
        })
    ));
    d.complete(id(1));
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
    d.claim(id(1));
    let lease = d.create(id(1), Stock::Available).unwrap();
    assert_eq!(d.queue(id(2)), Admission::Enqueued);
    d.expire();
    assert_eq!(d.next(), None);
    d.fleet.advance(CLAIM_TTL);
    let expired = d.jobs.expire_stale(d.fleet.now());
    assert_eq!(expired.provisioning, vec![(id(1), lease.run_id.clone())]);
    assert!(matches!(d.jobs.get(id(1)), Some(JobRecord::Waiting { .. })));
    d.cleanup();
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
                    d.next();
                }
                3 => d.complete(job),
                4 => {
                    if let Some((_, runner)) = d.jobs.runners().find(|((seed, _), _)| *seed == job)
                    {
                        d.fleet.preempt(&runner.run_id);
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
                    let claim = d.jobs.runners().find_map(|((job, _), r)| {
                        (matches!(
                            r.state,
                            RunnerState::Provisioning {
                                pickup: Pickup::Available,
                                ..
                            }
                        ) && matches!(d.jobs.get(job), Some(JobRecord::Waiting { .. })))
                        .then_some(job)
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
        d.claim(id(n));
        d.provision(id(n), Stock::Available);
    }
    d.claim(id(11));
    let error = d.create(id(11), Stock::Available).unwrap_err();
    assert_eq!(error.code, ErrorCode::SpendCapReached);
    assert_eq!(d.fleet.counts(), (11, 10, 10));
    for n in 1..=11 {
        d.complete(id(n));
    }
    d.drain();
}

#[test]
fn crossed_matrix_jobs_release_only_their_executors() {
    let fleet = Fleet::new(31);
    let config = settings(&fleet, 2);
    let mut d = Driver::new(fleet, &config);
    let a = d.claim(id(1));
    d.provision(id(1), Stock::Available);
    let b = d.claim(id(2));
    d.provision(id(2), Stock::Available);
    let first = Assignment::parse(Some("cloudlease-gha-1-a1"), Some(id(1).0));
    let second = Assignment::parse(Some("cloudlease-gha-2-a1"), Some(id(2).0));
    d.jobs.in_progress(id(1), &repo(), &second, d.fleet.now());
    d.jobs.in_progress(id(2), &repo(), &first, d.fleet.now());
    d.jobs
        .mark_completed(id(1), &repo(), &second, d.fleet.now());
    assert_eq!(
        d.jobs
            .cleanup()
            .iter()
            .map(|i| i.action.clone())
            .collect::<Vec<_>>(),
        [Cleanup::Release(b)]
    );
    d.cleanup();
    assert!(
        matches!(d.call(&a,RunAction::Read,None),Ok(Body::Run(view)) if view.state==RunState::Open)
    );
    assert_eq!(d.jobs.active_count(), 1);
    assert_eq!(d.queue(id(1)), Admission::AlreadyCompleted);
    d.jobs.mark_completed(id(2), &repo(), &first, d.fleet.now());
    assert_eq!(
        d.jobs
            .cleanup()
            .iter()
            .map(|i| i.action.clone())
            .collect::<Vec<_>>(),
        [Cleanup::Release(a)]
    );
    d.cleanup();
    d.drain();
}

#[test]
fn busy_registration_survives_queue_cancellation() {
    let fleet = Fleet::new(32);
    let config = settings(&fleet, 1);
    let mut d = Driver::new(fleet, &config);
    let run = d.claim(id(1));
    d.provision(id(1), Stock::Available);
    d.jobs
        .mark_completed(id(1), &repo(), &Assignment::Unassigned, d.fleet.now());
    let work = d.jobs.cleanup()[0].action.clone();
    assert!(matches!(&work,Cleanup::CheckIdle(reg) if reg.key==(id(1),1)&&reg.id==Some(id(1).0)));
    let Cleanup::CheckIdle(reg) = work else {
        panic!()
    };
    d.jobs
        .confirm_delete(&reg, Deletion::from_status(422).unwrap());
    assert!(d.jobs.cleanup().is_empty());
    assert!(
        matches!(d.call(&run,RunAction::Read,None),Ok(Body::Run(view)) if view.state==RunState::Open)
    );
    assert_eq!(d.jobs.active_count(), 1);
    d.jobs.mark_completed(
        id(2),
        &repo(),
        &Assignment::Managed(id(1), 1, None),
        d.fleet.now(),
    );
    assert_eq!(
        d.jobs
            .cleanup()
            .iter()
            .map(|i| i.action.clone())
            .collect::<Vec<_>>(),
        [Cleanup::Release(run)]
    );
    d.cleanup();
    d.drain();
}

#[test]
fn unassigned_spot_loss_retries_a_still_queued_job() {
    let fleet = Fleet::new(33);
    let config = settings(&fleet, 1);
    let mut d = Driver::new(fleet, &config);
    let run = d.claim(id(1));
    d.provision(id(1), Stock::Available);
    assert!(d.fleet.preempt(&run));
    d.fleet.advance(Duration::from_secs(900));
    d.fleet.sweep();
    assert_eq!(d.fleet.counts(), (1, 0, 0));
    d.jobs
        .reconcile_ended((id(1), 1), LeaseOutcome::Ended, d.fleet.now());
    assert!(
        matches!(d.jobs.cleanup(),[CleanupItem{action:Cleanup::Unregister(reg),..}] if reg.id==Some(id(1).0))
    );
    d.cleanup();
    assert_eq!(d.next(), None);
    d.fleet.advance(Duration::from_secs(15));
    assert_eq!(d.next(), Some(id(1)));
    d.provision(id(1), Stock::Available);
    let ((_, attempt), runner) = d.jobs.runners().next().unwrap();
    assert_eq!(runner_name(id(1), attempt), "cloudlease-gha-1-a2");
    assert_ne!(runner.run_id, run);
    d.jobs.mark_completed(
        id(2),
        &repo(),
        &Assignment::Managed(id(1), 1, None),
        d.fleet.now(),
    );
    assert!(d.jobs.cleanup().is_empty());
    d.complete(id(1));
    d.drain();
}

#[test]
fn webhook_admission_does_no_compute_before_the_alarm() {
    let fleet = Fleet::new(34);
    let config = settings(&fleet, 1);
    let mut d = Driver::new(fleet, &config);
    assert_eq!(d.queue(id(1)), Admission::Enqueued);
    assert_eq!(d.fleet.counts(), (0, 0, 0));
    assert_eq!(d.jobs.next_alarm(d.fleet.now()), Some(d.fleet.now()));
    assert_eq!(d.next(), Some(id(1)));
    d.provision(id(1), Stock::Available);
    assert_eq!(d.fleet.counts(), (1, 1, 1));
    d.complete(id(1));
    d.drain();
}

#[test]
fn bad_hmac_stops_before_app_key_parsing() {
    use cloudlease_machines::github::auth::GithubAppPrivateKey;
    let secret = WebhookSecret::parse("test").unwrap();
    let mut parsed = false;
    let result = authenticated_settings(
        &secret,
        Some(&format!("sha256={}", "0".repeat(64))),
        b"{}",
        || {
            parsed = true;
            GithubAppPrivateKey::parse("malformed")
        },
    );
    assert!(result.is_err());
    assert!(!parsed);
}

#[test]
fn rate_limited_and_forbidden_jobs_have_different_outcomes() {
    let fleet = Fleet::new(35);
    let config = settings(&fleet, 1);
    let mut d = Driver::new(fleet, &config);
    d.claim(id(1));
    let now = d.fleet.now();
    let reset = (now.as_millis() / 1000 + 55).to_string();
    let delay = retry_delay(403, None, Some("0"), Some(&reset), now).unwrap();
    assert_eq!(delay, Duration::from_secs(55));
    d.jobs.defer((id(1), 1), delay, now);
    d.cleanup();
    d.fleet.advance(Duration::from_secs(54));
    assert_eq!(d.next(), None);
    d.fleet.advance(Duration::from_secs(1));
    assert_eq!(d.next(), Some(id(1)));
    assert_eq!(
        retry_delay(403, None, Some("10"), None, d.fleet.now()),
        None
    );
    d.jobs.defer((id(1), 2), RETRY, d.fleet.now());
    d.complete(id(1));
    assert_eq!(d.queue(id(1)), Admission::AlreadyCompleted);
    d.cleanup();
    d.drain();
}

#[test]
fn unconfirmed_release_survives_restart_and_retries() {
    let fleet = Fleet::new(36);
    let config = settings(&fleet, 1);
    let mut d = Driver::new(fleet, &config);
    let run = d.claim(id(1));
    d.provision(id(1), Stock::Available);
    let now = d.fleet.now();
    d.jobs
        .mark_completed(id(1), &repo(), &Assignment::Managed(id(1), 1, None), now);
    // lose the first release before it reaches the run object
    let persisted = serde_json::to_vec(&(
        d.jobs.iter().collect::<Vec<_>>(),
        d.jobs.runners().collect::<Vec<_>>(),
        d.jobs.cleanup(),
    ))
    .unwrap();
    let (rows, runners, cleanup): (Vec<_>, Vec<_>, Vec<CleanupItem>) =
        serde_json::from_slice(&persisted).unwrap();
    d.jobs = GithubJobs::restore(
        &config,
        rows.into_iter().collect(),
        runners.into_iter().collect(),
        cleanup,
    );
    assert_eq!(
        d.jobs
            .cleanup()
            .iter()
            .map(|i| i.action.clone())
            .collect::<Vec<_>>(),
        [Cleanup::Release(run.clone())]
    );
    assert_eq!(
        d.jobs.next_alarm(now),
        Some(now.saturating_add(Duration::from_secs(10)))
    );
    d.fleet.advance(Duration::from_secs(10));
    d.cleanup();
    assert!(d.jobs.cleanup().is_empty());
    assert!(
        matches!(d.call(&run,RunAction::Read,None),Ok(Body::Run(view)) if view.state!=RunState::Open)
    );
    d.drain();
}

#[test]
fn crossed_pickup_after_boot_loss_or_capacity_limit_finishes_both_jobs() {
    for spot in [false, true] {
        let fleet = Fleet::new(37);
        let config = settings(&fleet, if spot { 2 } else { 1 });
        let mut d = Driver::new(fleet, &config);
        let first = d.claim(id(3));
        d.provision(id(3), Stock::Available);
        if spot {
            d.claim(id(4));
            d.provision(id(4), Stock::Available);
            assert!(d.fleet.preempt(&first));
        } else {
            assert_eq!(d.queue(id(4)), Admission::Enqueued);
            assert_eq!(d.next(), None);
        }
        let (seed, actual) = if spot { (id(4), id(3)) } else { (id(3), id(4)) };
        let assignment = Assignment::Managed(seed, 1, None);
        d.jobs
            .in_progress(actual, &repo(), &assignment, d.fleet.now());
        if spot {
            d.fleet.advance(Duration::from_secs(900));
            d.fleet.sweep();
            d.reconcile();
        }
        d.jobs
            .mark_completed(actual, &repo(), &assignment, d.fleet.now());
        d.cleanup();
        assert_eq!(d.next(), Some(seed));
        d.provision(seed, Stock::Available);
        d.complete(seed);
        for job in [seed, actual] {
            assert!(matches!(d.jobs.get(job), Some(JobRecord::Completed { .. })))
        }
        d.drain();
    }
}

#[test]
fn interrupted_create_with_pickup_keeps_its_machine() {
    let fleet = Fleet::new(38);
    let config = settings(&fleet, 1);
    let mut d = Driver::new(fleet, &config);
    let run = d.claim(id(1));
    let lease = d.create(id(1), Stock::Available).unwrap();
    d.jobs.in_progress(
        id(1),
        &repo(),
        &Assignment::Managed(id(1), 1, None),
        d.fleet.now(),
    );
    d.fleet.advance(CLAIM_TTL);
    d.expire();
    assert_eq!(d.fleet.counts().2, 1);
    assert!(
        matches!(d.call(&run,RunAction::Read,None),Ok(Body::Run(view)) if view.state==RunState::Open)
    );
    assert!(d.jobs.mark_provisioned((id(1), 1), lease.lease_id));
    d.complete(id(1));
    d.drain();
}

#[test]
fn idle_machine_reclaimed_after_cancellation_or_missing_delivery() {
    for cancel in [false, true] {
        let fleet = Fleet::new(39);
        let config = settings(&fleet, 1);
        let mut d = Driver::new(fleet, &config);
        let run = d.claim(id(1));
        d.provision(id(1), Stock::Available);
        if cancel {
            d.jobs
                .mark_completed(id(1), &repo(), &Assignment::Unassigned, d.fleet.now())
        } else {
            d.fleet.advance(Duration::from_secs(900));
        }
        d.expire();
        d.cleanup();
        assert!(
            matches!(d.call(&run,RunAction::Read,None),Ok(Body::Run(view)) if view.state!=RunState::Open)
        );
        d.complete(id(1));
        d.drain();
    }
}

#[test]
fn interrupted_create_protects_a_delayed_assignment() {
    let fleet = Fleet::new(40);
    let config = settings(&fleet, 1);
    let mut d = Driver::new(fleet, &config);
    let run = d.claim(id(1));
    d.create(id(1), Stock::Available).unwrap();
    d.fleet.advance(CLAIM_TTL);
    d.jobs.expire_stale(d.fleet.now());
    let Cleanup::CheckIdle(reg) = d.jobs.cleanup()[0].action.clone() else {
        panic!()
    };
    d.jobs
        .confirm_delete(&reg, Deletion::from_status(422).unwrap());
    assert!(d.jobs.cleanup().is_empty());
    assert!(
        matches!(d.call(&run,RunAction::Read,None),Ok(Body::Run(view)) if view.state==RunState::Open)
    );
    d.jobs.in_progress(
        id(1),
        &repo(),
        &Assignment::Managed(id(1), 1, None),
        d.fleet.now(),
    );
    assert!(
        matches!(d.jobs.runners().next().unwrap().1.state,RunnerState::Busy{job_id,..} if job_id==id(1))
    );
    d.complete(id(1));
    d.drain();
}

#[test]
fn single_early_requeue_recovers_after_preemption() {
    let fleet = Fleet::new(41);
    let config = settings(&fleet, 1);
    let mut d = Driver::new(fleet, &config);
    let run = d.claim(id(1));
    d.provision(id(1), Stock::Available);
    d.jobs.in_progress(
        id(1),
        &repo(),
        &Assignment::Managed(id(1), 1, None),
        d.fleet.now(),
    );
    assert!(d.fleet.preempt(&run));
    assert_eq!(d.queue(id(1)), Admission::Duplicate);
    d.fleet.advance(Duration::from_secs(900));
    d.fleet.sweep();
    assert_eq!(d.fleet.counts(), (1, 0, 0));
    d.jobs
        .reconcile_ended((id(1), 1), LeaseOutcome::Queued(id(1)), d.fleet.now());
    assert_eq!(d.next(), Some(id(1)));
    assert_eq!(d.key(id(1)), (id(1), 2));
    d.provision(id(1), Stock::Available);
    d.complete(id(1));
    d.drain();
}
