use super::{
    auth::{
        GithubAppPrivateKey, GithubAuthError, GithubCredentials, JitConfigRequest,
        JitConfigResponse, installation_token_request, sign_app_jwt,
    },
    boot::{build_machine_request, build_run_request},
    config::{GithubActionsConfig, GithubConfigError},
    jobs::{
        Admission, Assignment, CLAIM_TTL, Claim, Cleanup, CleanupFailure, CleanupItem, Deletion,
        GithubJobs, JobCompletionReason, JobRecord, LeaseOutcome, RunnerState, TOMBSTONE_TTL,
    },
    policy::{
        CompletedWebhookDecision, IgnoreReason, MatchedJob, PolicyRejectReason as Reject,
        PrPolicyDecision, QueuedWebhookDecision, RunPolicyDecision, evaluate_completed_webhook,
        evaluate_pull_request, evaluate_queued_webhook, evaluate_workflow_run,
    },
    types::{
        CommitSha, GithubLogin, RepoSlug, RunnerLabel, RunnerVersion, WorkflowJobId,
        job_request_id, job_run_name, job_run_request_id,
    },
    webhook::{
        GithubWebhookEvent, WebhookSecret, WorkflowJobPayload, parse_webhook,
        verify_webhook_signature,
    },
};
use crate::{
    boot::{LeaseFile, Toolchain, TrustedBoot, check_fits, render_user_data},
    config::{
        MachinesConfig,
        tests::{hourly_cap, sample},
    },
    ids::{ClassName, MachineId, RunId},
    provider::ProviderName,
    time::Timestamp,
};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use cloudlease_core::{ids::Generation, time::UnixMillis};
use rsa::{
    PrivateKey,
    pkcs1v15::{Signature, VerifyingKey},
    pkcs8::{EncodePrivateKey, LineEnding},
    rand_core::{TryCryptoRng, TryRng},
    sha2::Sha256,
    signature::Verifier,
};
use serde_json::{Value, from_value, json, to_value};
use sha2::Digest;
use std::{collections::BTreeSet, convert::Infallible, time::Duration};

const REPO: &str = "praveenperera/example";
const ACTOR: &str = "praveenperera";
const SHA: &str = "0123456789012345678901234567890123456789";
const NOW: UnixMillis = UnixMillis::EPOCH;

fn machines() -> MachinesConfig {
    let mut v = sample();
    v["gcp_launch"] = json!({
        "project":"cl-gcp-project","network":"global/networks/cloudlease-machines",
        "image":"projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64",
        "boot_disk_type":"pd-balanced"
    });
    v["classes"]["gcp-spot"] = json!({"provider":"gcp","machine_type":"n2-standard-8","zones":["us-central1-a"],"provisioning":"spot","boot_disk_gib":100,"price_per_hour_usd":"0.35","max_hours":6});
    v["classes"]["gcp-od"] = v["classes"]["gcp-spot"].clone();
    v["classes"]["gcp-od"]["provisioning"] = json!("on_demand");
    v["apps"]["github-actions"] =
        json!({"classes":["aws-c8a","gcp-spot","do-c16","lat-m4","pnap-s2","gcp-od"]});
    MachinesConfig::parse(&v.to_string(), hourly_cap()).unwrap()
}
fn settings() -> Value {
    json!({
        "allowed_repos":[REPO],"allowed_actors":[ACTOR],"allowed_push_refs":["refs/tags/v*","refs/heads/master"],
        "max_concurrent_jobs":1,"runner_version":"2.339.0",
        "runner_sha256_x64":"f0838d46be1acab720e7d01fdb60ff7b3b5b6c763c3de9d045aadfcbbb4a1599",
        "runner_sha256_arm64":"e129f0ffb318df105d5bfe077981e1e064fda500be5e9f115574f490d0e21429",
        "labels":{"CloudLease":{"class":"gcp-spot","fallback_classes":["aws-c8a"],"max_job_minutes":30,"spend_cap_cents":120,"prepare":{"scratch":true,"toolchain":"rust"},"extra_labels":["build"]}}
    })
}
fn config() -> GithubActionsConfig {
    GithubActionsConfig::parse(&settings().to_string(), &machines()).unwrap()
}
fn delivery() -> Value {
    json!({"action":"queued","repository":{"full_name":REPO},"sender":{"login":ACTOR},"installation":{"id":5},
        "workflow_job":{"id":10,"run_id":11,"name":"ci","head_sha":SHA,"labels":["self-hosted","linux","CLOUDLEASE"],"status":"queued","extra":true},"extra":true})
}
fn matched(c: &GithubActionsConfig) -> MatchedJob {
    let GithubWebhookEvent::WorkflowJob(p) = parse_webhook(
        Some("workflow_job"),
        Some("delivery"),
        delivery().to_string().as_bytes(),
    )
    .unwrap() else {
        panic!()
    };
    let QueuedWebhookDecision::VerifyRun(job) = evaluate_queued_webhook(c, &p, true) else {
        panic!()
    };
    job
}
struct TestRng(u64);

impl TryRng for TestRng {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        Ok(self.try_next_u64()? as u32)
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        let mut bytes = [0; 8];
        self.try_fill_bytes(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn try_fill_bytes(&mut self, destination: &mut [u8]) -> Result<(), Infallible> {
        for chunk in destination.chunks_mut(32) {
            self.0 += 1;
            let block = sha2::Sha256::digest(self.0.to_le_bytes());
            chunk.copy_from_slice(&block[..chunk.len()]);
        }
        Ok(())
    }
}

impl TryCryptoRng for TestRng {}

#[test]
fn both_pem_formats_sign_verifiable_assertions() {
    use rsa::pkcs1::EncodeRsaPrivateKey;
    let mut rng = TestRng(7);
    let short = PrivateKey::new(&mut rng, 1024)
        .unwrap()
        .to_pkcs8_pem(LineEnding::LF)
        .unwrap();
    assert_eq!(
        GithubAppPrivateKey::parse(&short).unwrap_err(),
        GithubAuthError::Key
    );
    let private = PrivateKey::new(&mut rng, 2048).unwrap();
    let verifier = VerifyingKey::<Sha256>::new(private.as_public_key().clone());
    for pem in [
        private.to_pkcs1_pem(LineEnding::LF).unwrap(),
        private.to_pkcs8_pem(LineEnding::LF).unwrap(),
    ] {
        let key = GithubAppPrivateKey::parse(&pem).unwrap();
        assert!(!format!("{key:?}").contains("PRIVATE KEY"));
        let jwt = sign_app_jwt(
            from_value(json!(123)).unwrap(),
            &key,
            UnixMillis::new(1000999).unwrap(),
        )
        .unwrap();
        let (input, sig) = jwt.rsplit_once('.').unwrap();
        let (header, claims) = input.split_once('.').unwrap();
        let decode =
            |s: &str| serde_json::from_slice::<Value>(&URL_SAFE_NO_PAD.decode(s).unwrap()).unwrap();
        assert_eq!(decode(header), json!({"alg":"RS256","typ":"JWT"}));
        assert_eq!(decode(claims), json!({"iat":940,"exp":1540,"iss":"123"}));
        verifier
            .verify(
                input.as_bytes(),
                &Signature::try_from(URL_SAFE_NO_PAD.decode(sig).unwrap().as_slice()).unwrap(),
            )
            .unwrap();
    }
    assert!(GithubCredentials::parse(Some("123"), None, None).is_err());
    assert!(GithubCredentials::parse(Some("123"), Some("bad"), Some("token")).is_err());
    let token = GithubCredentials::parse(None, None, Some("secret-material")).unwrap();
    assert!(!token.requires_installation());
    assert!(!format!("{token:?}").contains("secret-material"));
}
#[test]
fn scoped_auth_and_full_boot_fit_every_provider() {
    let m = machines();
    let mut c = config();
    c.required_pr_label = Some("cloudlease-ci".into());
    let j = matched(&c);
    assert_eq!(
        to_value(installation_token_request(&j.repo)).unwrap(),
        json!({"repositories":["example"],"permissions":{"administration":"write","actions":"read","pull_requests":"read"}})
    );
    assert_eq!(
        to_value(JitConfigRequest::new(&c, &j, 1)).unwrap(),
        json!({"name":"cloudlease-gha-10-a1","runner_group_id":1,"labels":["self-hosted","linux","CloudLease","build"],"work_folder":"_work"})
    );
    let run = build_run_request(&c, &j, &j.route.class, 1, NOW);
    assert_eq!(run.deadline_at.0.as_millis(), 1800000);
    assert_eq!(run.spend_cap_cents.unwrap().get(), 120);
    assert_eq!(run.max_machines, 1);
    let encoded = STANDARD.encode(vec![42; 1875]);
    assert_eq!(encoded.len(), 2500);
    for name in ["aws-c8a", "gcp-spot", "do-c16", "lat-m4", "pnap-s2"] {
        let provider = &m
            .class_for(&c.app, &ClassName::parse(name).unwrap())
            .unwrap()
            .provider;
        let response: JitConfigResponse = from_value(
            json!({"runner":{"id":99,"name":"cloudlease-gha-10-a1"},"encoded_jit_config":encoded}),
        )
        .unwrap();
        assert!(!format!("{response:?}").contains(&encoded));
        let machine = build_machine_request(&c, &j, response.encoded_jit_config, provider).unwrap();
        assert_eq!(machine.hostname.as_str(), "gha-10");
        assert_eq!(
            machine.request_id.to_string(),
            "f846886e-a802-834b-a029-7a07b39c9762"
        );
        assert!(machine.boot.prepare.scratch);
        assert_eq!(machine.boot.prepare.toolchain, Some(Toolchain::Rust));
        assert_eq!(machine.boot.files[0].content, encoded);
        assert_eq!(machine.boot.files[0].mode, "0600");
        assert_eq!(machine.boot.files[1].mode, "0755");
        assert_eq!(machine.boot.run[0][1], "2.339.0");
        let boot = TrustedBoot::new(machine.boot).unwrap();
        let lease = LeaseFile {
            lease_id: "run_000000000000000000000000-1",
            token: "single-lease-token",
            api_base: &m.api_base,
            hard_deadline_at: Timestamp(NOW),
            heartbeat_ttl_secs: 180,
        };
        let rendered = render_user_data(&lease, &boot, provider.machine_report()).unwrap();
        let worst = check_fits(&boot, &m.api_base, provider.machine_report()).unwrap();
        assert!(rendered.as_str().len() <= worst.as_str().len());
        assert!(!rendered.as_str().contains(&encoded));
        provider.check_user_data(&worst).unwrap();
        if name == "aws-c8a" {
            eprintln!(
                "AWS user data {} bytes, worst case {} bytes",
                rendered.as_str().len(),
                worst.as_str().len()
            );
            assert!(worst.as_str().len() <= 16 * 1024);
        }
    }
}

fn first_claim(jobs: &mut GithubJobs<'_>, job: &MatchedJob, now: UnixMillis) -> RunId {
    assert_eq!(jobs.enqueue(job, now), Admission::Enqueued);
    let Claim {
        run_id, pending, ..
    } = jobs.claim(now).unwrap();
    assert_eq!(pending.attempts, 1);
    assert!(jobs.register(job, 1, job.job_id.0));
    run_id
}

fn lease(run: RunId) -> MachineId {
    MachineId {
        run,
        generation: Generation::FIRST,
    }
}
fn at(seconds: u64) -> UnixMillis {
    NOW.saturating_add(Duration::from_secs(seconds))
}
#[test]
fn ordered_stockouts_retain_claim_and_release_correct_run_on_race() {
    let c = config();
    let j = matched(&c);
    let id = j.job_id;
    let mut jobs = GithubJobs::new(&c);
    let first = first_claim(&mut jobs, &j, NOW);
    assert_eq!(jobs.enqueue(&j, NOW), Admission::Duplicate);
    let (class, second) = jobs.next_candidate((id, 1)).unwrap();
    assert_eq!(class.as_str(), "aws-c8a");
    assert_ne!(first, second);
    let key = job_run_request_id(&j.repo, id, &class, 1);
    assert_eq!(key, build_run_request(&c, &j, &class, 1, at(1)).request_id);
    assert_ne!(
        key,
        build_run_request(&c, &j, &j.route.class, 1, NOW).request_id
    );
    assert_eq!(second, RunId::derive(&c.app, key));
    assert_eq!(jobs.next_candidate((id, 1)), None);
    jobs.mark_completed(id, &j.repo, &Assignment::Unassigned, at(2));
    assert!(!jobs.mark_provisioned((id, 1), lease(second.clone())));
    jobs.mark_completed(id, &j.repo, &Assignment::Unassigned, at(5));
    confirm_idle(&mut jobs);
    assert!(
        matches!(jobs.cleanup(),[CleanupItem{action:Cleanup::Release(run),..}] if *run==second)
    );
    assert_eq!(jobs.enqueue(&j, at(5)), Admission::AlreadyCompleted);
    assert_eq!(jobs.active_count(), 0);
}
#[test]
fn bounded_queue_drains_in_order_and_survives_storage_round_trip() {
    let mut v = settings();
    v["max_pending_jobs"] = json!(1);
    let c = GithubActionsConfig::parse(&v.to_string(), &machines()).unwrap();
    let mut j = matched(&c);
    let mut jobs = GithubJobs::new(&c);
    let first = j.job_id;
    let run_id = first_claim(&mut jobs, &j, NOW);
    j.job_id = from_value(json!(20)).unwrap();
    let second = j.job_id;
    assert_eq!(jobs.enqueue(&j, at(1)), Admission::Enqueued);
    j.job_id = from_value(json!(30)).unwrap();
    assert_eq!(jobs.enqueue(&j, at(2)), Admission::QueueFull);
    assert!(jobs.mark_provisioned((first, 1), lease(run_id.clone())));
    assert_eq!(jobs.next_alarm(at(3)), Some(at(33)));
    let rows = to_value(jobs.iter().collect::<Vec<_>>()).unwrap();
    let runners = to_value(jobs.runners().collect::<Vec<_>>()).unwrap();
    let mut jobs = GithubJobs::restore(
        &c,
        from_value::<Vec<_>>(rows).unwrap().into_iter().collect(),
        from_value::<Vec<_>>(runners).unwrap().into_iter().collect(),
        vec![],
    );
    jobs.in_progress(first, &j.repo, &Assignment::Managed(first, 1, None), at(4));
    assert_eq!(jobs.claim(at(4)), None);
    jobs.reconcile_ended((first, 1), LeaseOutcome::Ended, at(5));
    assert_eq!(jobs.next_alarm(at(5)), Some(at(5)));
    assert_eq!(jobs.claim(at(5)).unwrap().job_id, second);
    jobs.discard((second, 1));
    jobs.defer((second, 1), Duration::from_secs(20), at(6));
    assert_eq!(jobs.next_alarm(at(6)), Some(at(26)));
    assert_eq!(jobs.claim(at(25)), None);
    assert!(
        matches!(jobs.claim(at(26)).unwrap(),Claim{pending,..} if pending.attempts==2 && pending.queued_at==at(1))
    );
    jobs.reject((second, 2), at(27));
    assert!(matches!(
        jobs.get(second),
        Some(JobRecord::Completed {
            reason: JobCompletionReason::PolicyRejected,
            ..
        })
    ));
}
#[test]
fn stale_claims_queue_expiry_and_early_completions_leave_tombstones() {
    let c = config();
    let mut j = matched(&c);
    let mut jobs = GithubJobs::new(&c);
    let id = j.job_id;
    jobs.mark_completed(id, &j.repo, &Assignment::Unassigned, NOW);
    assert_eq!(jobs.enqueue(&j, at(1)), Admission::AlreadyCompleted);
    let prune = NOW.saturating_add(TOMBSTONE_TTL);
    assert_eq!(jobs.next_alarm(NOW), Some(prune));
    assert_eq!(jobs.expire_stale(prune).pruned, vec![id]);
    let run_id = first_claim(&mut jobs, &j, prune);
    j.job_id = from_value(json!(20)).unwrap();
    assert_eq!(jobs.enqueue(&j, prune), Admission::Enqueued);
    let stale = prune.saturating_add(CLAIM_TTL);
    assert_eq!(jobs.next_alarm(prune), Some(stale));
    assert_eq!(jobs.expire_stale(stale).provisioning, vec![(id, run_id)]);
    confirm_idle(&mut jobs);
    assert_eq!(
        jobs.expire_stale(prune.saturating_add(Duration::from_secs(1800)))
            .deferred,
        vec![(id, j.repo.clone()), (j.job_id, j.repo.clone())]
    );
    assert_eq!(jobs.active_count(), 0);
}

#[test]
fn canonical_identifiers() {
    let repo = RepoSlug::parse("PraveenPerera/EXAMPLE").unwrap();
    assert_eq!((repo.owner(), repo.repo()), (ACTOR, "example"));
    for bad in ["x/.", "x/..", "x/y/z", "a--b/c", "x/ \n", "/repo", "x/"] {
        assert!(RepoSlug::parse(bad).is_err())
    }
    for bad in ["", "foo[bot]", "a--b", "-a", "a-", "a b"] {
        assert!(GithubLogin::parse(bad).is_err())
    }
    assert_eq!(
        CommitSha::parse("A".repeat(40)).unwrap().as_str(),
        "a".repeat(40)
    );
    assert_eq!(
        RunnerLabel::parse("Ci").unwrap(),
        RunnerLabel::parse("ci").unwrap()
    );
    assert!(RunnerLabel::parse("no spaces").is_err());
    assert!(RunnerVersion::parse("2.339.0-beta").is_err());
    assert!(from_value::<WorkflowJobId>(json!(0)).is_err());
    let id = from_value(json!(u64::MAX)).unwrap();
    use super::types::{parse_runner_name, runner_name};
    assert_eq!(
        parse_runner_name(&runner_name(id, u16::MAX)),
        Some((id, u16::MAX))
    );
    for malformed in [
        "cloudlease-gha-1",
        "cloudlease-gha-1-a0",
        "cloudlease-gha-01-a1",
        "cloudlease-gha-1-a65536",
        "cloudlease-gha-0-a1",
    ] {
        assert_eq!(parse_runner_name(malformed), None);
    }
    assert_eq!(
        job_run_name(
            &RepoSlug::parse(format!("x/{}", "b".repeat(100))).unwrap(),
            id
        )
        .as_str()
        .len(),
        63
    );
    assert_eq!(
        job_request_id(&repo, id),
        job_request_id(&RepoSlug::parse(REPO).unwrap(), id)
    );
}
#[test]
fn signature_covers_exact_bytes_and_secret() {
    let key = WebhookSecret::parse("It's a Secret to Everybody").unwrap();
    let header = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
    let body = b"Hello, World!";
    assert_eq!(verify_webhook_signature(&key, Some(header), body), Ok(()));
    for bad in [
        None,
        Some("sha1=abc"),
        Some(&header[..70]),
        Some(&format!("sha256={}", "z".repeat(64))),
        Some(&format!("sha256={}", "0".repeat(64))),
    ] {
        assert!(verify_webhook_signature(&key, bad, body).is_err())
    }
    assert!(verify_webhook_signature(&key, Some(header), b"Hello, World!\n").is_err());
    assert!(
        verify_webhook_signature(&WebhookSecret::parse("wrong").unwrap(), Some(header), body)
            .is_err()
    );
    assert!(!format!("{key:?}").contains("Everybody"));
    assert!(matches!(
        parse_webhook(Some("ping"), Some("a"), br#"{"hook_id":2}"#),
        Ok(GithubWebhookEvent::Ping {
            hook_id: Some(2),
            ..
        })
    ));
    assert!(
        matches!(parse_webhook(Some("push"),Some("a"),b""),Ok(GithubWebhookEvent::Unsupported{event}) if event=="push")
    );
    assert!(parse_webhook(Some("workflow_job"), Some("a"), b"{}").is_err());
}
#[test]
fn deployment_checks_every_candidate_and_limit() {
    let m = machines();
    let parse = |v: Value| GithubActionsConfig::parse(&v.to_string(), &m);
    let c = parse(settings()).unwrap();
    assert_eq!(
        c.required_providers(&m),
        BTreeSet::from([ProviderName::Gcp, ProviderName::Aws])
    );
    assert!(!c.allow_non_spot);
    assert_eq!(c.max_pending_jobs.get(), 32);
    assert_eq!(c.max_queue_wait_secs.get(), 1800);
    for (key, value) in [
        ("allowed_actors", json!([])),
        ("allowed_repos", json!([])),
        ("allowed_events", json!([])),
        ("allowed_events", json!(["pull_request_target"])),
        ("allowed_push_refs", json!(["refs/heads/../main"])),
        ("allowed_push_refs", json!(null)),
        ("allowed_push_refs", json!([])),
        ("required_pr_label", json!(" ")),
        ("app", json!("unknown")),
        ("runner_sha256_arm64", Value::Null),
        ("max_concurrent_jobs", json!(65)),
        ("max_pending_jobs", json!(129)),
        ("max_queue_wait_secs", json!(59)),
        ("typo", json!(true)),
        ("labels", json!({})),
    ] {
        let mut v = settings();
        v[key] = value;
        assert!(parse(v).is_err(), "{key}")
    }
    for (key, value) in [
        ("class", json!("unknown")),
        ("class", json!("do-c16-image")),
        ("fallback_classes", json!(["missing"])),
        ("fallback_classes", json!(["do-c16-image"])),
        ("fallback_classes", json!(["gcp-spot"])),
        ("fallback_classes", json!(["aws-c8a", "aws-c8a"])),
        ("max_job_minutes", json!(361)),
        ("spend_cap_cents", json!(2501)),
    ] {
        let mut v = settings();
        v["allow_non_spot"] = json!(true);
        v["labels"]["CloudLease"][key] = value;
        assert!(parse(v).is_err(), "{key}")
    }
    for name in ["do-c16", "gcp-od", "pnap-s2", "lat-m4"] {
        let mut v = settings();
        v["labels"]["CloudLease"]["class"] = json!(name);
        assert!(matches!(
            parse(v.clone()),
            Err(GithubConfigError::NonSpotClassNotAllowed(_))
        ));
        v["allow_non_spot"] = json!(true);
        assert!(parse(v).unwrap().allow_non_spot);
    }
    let mut v = settings();
    v["labels"]["CloudLease"]["fallback_classes"] = json!(["gcp-od"]);
    assert!(matches!(
        parse(v),
        Err(GithubConfigError::NonSpotClassNotAllowed(_))
    ));
    let mut v = settings();
    v["labels"]["cloudlease"] = v["labels"]["CloudLease"].clone();
    assert!(parse(v).is_err());
}

#[test]
fn route_before_api_and_complete_without_actor_checks() {
    let mut v = settings();
    v["labels"]["other"] = v["labels"]["CloudLease"].clone();
    let c = GithubActionsConfig::parse(&v.to_string(), &machines()).unwrap();
    let job = matched(&c);
    assert_eq!(job.matched_label.as_str(), "CloudLease");
    assert_eq!(job.sender.as_str(), ACTOR);
    let mut p: WorkflowJobPayload = from_value(delivery()).unwrap();
    p.workflow_job.labels = vec!["unrelated".into()];
    assert_eq!(
        evaluate_queued_webhook(&c, &p, true),
        QueuedWebhookDecision::Ignore(IgnoreReason::NoMatchingLabel)
    );
    p.workflow_job.labels = vec!["CloudLease".into(), "OTHER".into()];
    assert_eq!(
        evaluate_queued_webhook(&c, &p, true),
        QueuedWebhookDecision::Ignore(IgnoreReason::AmbiguousLabels)
    );
    p.workflow_job.labels.pop();
    p.installation = None;
    assert_eq!(
        evaluate_queued_webhook(&c, &p, true),
        QueuedWebhookDecision::Ignore(IgnoreReason::MissingInstallation)
    );
    assert!(matches!(
        evaluate_queued_webhook(&c, &p, false),
        QueuedWebhookDecision::VerifyRun(_)
    ));
    p.sender.login = "other".into();
    assert_eq!(
        evaluate_queued_webhook(&c, &p, false),
        QueuedWebhookDecision::Ignore(IgnoreReason::ActorNotAllowed)
    );
    p.action = "completed".to_owned().into();
    assert!(
        matches!(evaluate_completed_webhook(&c,&p),CompletedWebhookDecision::TrackOrRelease{job_id,..} if job_id==job.job_id)
    );
    p.repository.full_name = RepoSlug::parse("other/example").unwrap();
    assert_eq!(
        evaluate_completed_webhook(&c, &p),
        CompletedWebhookDecision::Ignore(IgnoreReason::RepoNotAllowed)
    );
}

#[test]
fn verify_original_actor_rerun_actor_and_live_pr() {
    let c = config();
    let j = matched(&c);
    let run = json!({"id":11,"event":"pull_request","head_branch":"v1.2","head_sha":SHA,"status":"in_progress",
        "repository":{"full_name":REPO},"head_repository":{"full_name":REPO},"actor":{"login":ACTOR},"triggering_actor":{"login":ACTOR},
        "pull_requests":[{"number":22,"head":{"sha":SHA,"repo":{"id":42}}}]});
    let check = |v| evaluate_workflow_run(&c, &j, &from_value(v).unwrap());
    assert_eq!(
        check(run.clone()),
        RunPolicyDecision::NeedsPullRequestCheck {
            pr_number: from_value(json!(22)).unwrap()
        }
    );
    for (path, value, reason) in [
        ("/actor/login", json!("other"), Reject::ActorNotAllowed),
        (
            "/triggering_actor/login",
            json!("other"),
            Reject::ActorNotAllowed,
        ),
        (
            "/event",
            json!("pull_request_target"),
            Reject::EventNotAllowed,
        ),
        ("/head_repository", Value::Null, Reject::ForkNotAllowed),
        (
            "/head_repository/full_name",
            json!("other/example"),
            Reject::ForkNotAllowed,
        ),
        ("/pull_requests", json!([]), Reject::MissingPullRequest),
        ("/head_sha", json!("a".repeat(40)), Reject::HeadShaMismatch),
        ("/id", json!(12), Reject::RunMismatch),
    ] {
        let mut v = run.clone();
        *v.pointer_mut(path).unwrap() = value;
        assert_eq!(check(v), RunPolicyDecision::Reject(reason))
    }
    for event in ["workflow_dispatch", "push", "release"] {
        let mut v = run.clone();
        v["event"] = json!(event);
        assert_eq!(check(v), RunPolicyDecision::Allow)
    }
    let mut v = run;
    v["event"] = json!("push");
    v["head_branch"] = json!("refs/heads/v1.2");
    assert_eq!(
        check(v),
        RunPolicyDecision::Reject(Reject::PushRefNotAllowed)
    );
    let pr = json!({"number":22,"state":"open","user":{"login":ACTOR},"head":{"sha":SHA,"repo":{"full_name":REPO}},"labels":[{"name":"CloudLease-CI"}]});
    let check = |v| evaluate_pull_request(&c, &j, &from_value(v).unwrap());
    assert_eq!(check(pr.clone()), PrPolicyDecision::Allow);
    for (path, value, reason) in [
        ("/user/login", json!("other"), Reject::ActorNotAllowed),
        (
            "/head/repo/full_name",
            json!("other/example"),
            Reject::ForkNotAllowed,
        ),
        ("/head/sha", json!("b".repeat(40)), Reject::HeadShaMismatch),
        ("/labels", json!([]), Reject::MissingPrLabel),
    ] {
        let mut v = pr.clone();
        *v.pointer_mut(path).unwrap() = value;
        assert_eq!(check(v), PrPolicyDecision::Reject(reason))
    }
}

#[test]
fn matrix_burst_drains_oldest_ready_jobs_with_retries() {
    let c = config();
    let mut jobs = GithubJobs::new(&c);
    let mut j = matched(&c);
    let ids: Vec<WorkflowJobId> = (1..=18)
        .rev()
        .map(|n| from_value(json!(n)).unwrap())
        .collect();
    for (index, &id) in ids.iter().enumerate() {
        j.job_id = id;
        let result = jobs.enqueue(&j, at(index as u64));
        if index == 0 {
            assert_eq!(result, Admission::Enqueued);
            assert_eq!(jobs.claim(NOW).unwrap().job_id, id);
        } else {
            assert_eq!(result, Admission::Enqueued);
        }
    }
    jobs.discard((ids[0], 1));
    jobs.defer((ids[0], 1), Duration::from_secs(60), at(20));
    for &id in &ids[1..] {
        let row = jobs.claim(at(21)).unwrap();
        assert_eq!(row.job_id, id);
        let Claim {
            pending, run_id, ..
        } = row;
        let restored = pending.matched(id, &c).unwrap();
        assert_eq!(restored.job_id, id);
        assert_eq!(restored.head_sha, j.head_sha);
        assert_eq!(jobs.active_count(), 1);
        jobs.mark_completed(id, &j.repo, &Assignment::Managed(id, 1, None), at(22));
        assert!(
            jobs.cleanup()
                .iter()
                .any(|i| i.action == Cleanup::Release(run_id.clone()))
        );
        jobs.confirm_release(&run_id);
    }
    assert_eq!(jobs.next_alarm(at(22)), Some(at(80)));
    assert_eq!(jobs.claim(at(80)).unwrap().job_id, ids[0]);
    jobs.reject((ids[0], 2), at(81));
    assert_eq!(jobs.active_count(), 0);
    assert!(matches!(
        jobs.get(ids[0]),
        Some(JobRecord::Completed {
            reason: JobCompletionReason::PolicyRejected,
            ..
        })
    ));
}

#[test]
fn fallback_lifetime_and_arm_requirements_apply_independently() {
    let m = machines();
    let mut v = settings();
    let route = &mut v["labels"]["CloudLease"];
    route["class"] = json!("aws-c8a");
    route["fallback_classes"] = json!(["gcp-spot"]);
    route["max_job_minutes"] = json!(400);
    assert!(GithubActionsConfig::parse(&v.to_string(), &m).is_err());
    v["labels"]["CloudLease"]["max_job_minutes"] = json!(360);
    let c = GithubActionsConfig::parse(&v.to_string(), &m).unwrap();
    assert_eq!(
        matched(&c)
            .route
            .candidate_classes()
            .map(ClassName::as_str)
            .collect::<Vec<_>>(),
        ["aws-c8a", "gcp-spot"]
    );
    v["runner_sha256_arm64"] = Value::Null;
    assert!(GithubActionsConfig::parse(&v.to_string(), &m).is_err());
    v["labels"]["CloudLease"]["class"] = json!("gcp-spot");
    v["labels"]["CloudLease"]["fallback_classes"] = json!([]);
    assert!(
        GithubActionsConfig::parse(&v.to_string(), &m)
            .unwrap()
            .runner_sha256_arm64
            .is_none()
    );
}

#[test]
fn deferred_retry_resets_to_primary_class_with_fresh_attempt_run_id() {
    let c = config();
    let j = matched(&c);
    let id = j.job_id;
    let mut jobs = GithubJobs::new(&c);
    let attempt1_primary = first_claim(&mut jobs, &j, NOW);
    let (fallback, attempt1_fallback) = jobs.next_candidate((id, 1)).unwrap();
    assert_eq!(fallback.as_str(), "aws-c8a");
    assert_eq!(jobs.next_candidate((id, 1)), None);
    jobs.defer((id, 1), Duration::from_secs(60), at(5));
    assert_eq!(jobs.claim(at(65)), None);
    confirm_idle(&mut jobs);
    jobs.confirm_release(&attempt1_fallback);
    let retried = jobs.claim(at(65)).unwrap();
    let Claim {
        pending,
        run_id: attempt2_primary,
        ..
    } = retried;
    assert_eq!(pending.class, j.route.class);
    assert_eq!(pending.attempts, 2);
    assert_ne!(attempt2_primary, attempt1_primary);
    assert_ne!(attempt2_primary, attempt1_fallback);
    assert_eq!(
        attempt2_primary,
        RunId::derive(
            &c.app,
            build_run_request(&c, &j, &pending.class, pending.attempts, at(65)).request_id,
        )
    );
    let (_, attempt2_fallback) = jobs.next_candidate((id, 2)).unwrap();
    assert_ne!(attempt2_fallback, attempt1_fallback);
}

#[test]
fn guard_checks_the_job_github_actually_assigned() {
    use std::{fs, process::Command};
    let mut c = config();
    c.required_pr_label = Some("cloudlease-ci".into());
    let job = matched(&c);
    let machines = machines();
    let provider = &machines
        .class_for(&c.app, &job.route.class)
        .unwrap()
        .provider;
    let machine = build_machine_request(
        &c,
        &job,
        "dGVzdA==".to_owned().try_into().unwrap(),
        provider,
    )
    .unwrap();
    let launcher = &machine.boot.files[1].content;
    let guard = launcher
        .split_once("chown -R runner:runner .\n")
        .unwrap()
        .1
        .split_once("rm -f /tmp/cloudlease-job-started")
        .unwrap()
        .0;
    let dir = std::env::temp_dir().join(format!("cloudlease-guard-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    assert!(
        Command::new("sh")
            .current_dir(&dir)
            .args([
                "-ec",
                &guard
                    .replace("/tmp/cloudlease-job-started", "started")
                    .replace("/usr/bin/pkill", "echo >> signals"),
                "sh"
            ])
            .args(&machine.boot.run[0][1..])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        fs::read_to_string(dir.join(".env")).unwrap(),
        format!(
            "ACTIONS_RUNNER_HOOK_JOB_STARTED={}/cloudlease-job-guard.sh\n",
            dir.display()
        )
    );
    let run = |event: &str, repo: &str, label: &str, actor: &str, trigger: &str, author: &str| {
        let path = dir.join("event.json");
        fs::write(&path,json!({"pull_request":{"head":{"repo":{"full_name":repo}},"user":{"login":author},"labels":[{"name":label}]}}).to_string()).unwrap();
        Command::new("bash")
            .args(["--noprofile", "--norc", "-e", "-o", "pipefail"])
            .arg(dir.join("cloudlease-job-guard.sh"))
            .current_dir(&dir)
            .env_clear()
            .env("GITHUB_REF", label)
            .env("GITHUB_EVENT_PATH", path)
            .env("GITHUB_EVENT_NAME", event)
            .env("GITHUB_REPOSITORY", REPO)
            .env("GITHUB_ACTOR", actor)
            .env("GITHUB_TRIGGERING_ACTOR", trigger)
            .output()
            .unwrap()
            .status
            .success()
    };
    let pr = "pull_request";
    let label = "Cloudlease-CI";
    assert!(run(pr, REPO, label, ACTOR, ACTOR, ACTOR));
    assert!(dir.join("started").is_file());
    fs::remove_file(dir.join("started")).unwrap();
    assert!(!run("schedule", REPO, label, ACTOR, ACTOR, ACTOR));
    assert_eq!(
        fs::read_to_string(dir.join("signals")).unwrap(),
        "-KILL -u runner -x Runner.Listener|Runner.Worker\n"
    );
    assert!(!run("push", REPO, "refs/heads/other", ACTOR, ACTOR, ACTOR));
    assert!(!dir.join("started").exists());
    assert!(run("push", REPO, "refs/tags/v1", ACTOR, ACTOR, ACTOR));
    assert!(!run(pr, "fork/example", label, ACTOR, ACTOR, ACTOR));
    assert!(!run(pr, REPO, "other", ACTOR, ACTOR, ACTOR));
    assert!(!run(
        "pull_request_target",
        REPO,
        label,
        ACTOR,
        ACTOR,
        ACTOR
    ));
    assert!(!run(pr, REPO, label, "other", ACTOR, ACTOR));
    assert!(!run(pr, REPO, label, ACTOR, "other", ACTOR));
    assert!(!run(pr, REPO, label, ACTOR, ACTOR, "other"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn extra_labels_cannot_advertise_another_route() {
    let mut raw = settings();
    raw["labels"]["Build"] = raw["labels"]["CloudLease"].clone();
    raw["labels"]["Build"]["extra_labels"] = json!([]);
    assert!(GithubActionsConfig::parse(&raw.to_string(), &machines()).is_err());
}

#[test]
fn crossed_pickup_preserves_the_seed_after_capacity_or_spot_loss() {
    for spot in [false, true] {
        let mut c = config();
        if spot {
            c.max_concurrent_jobs = 2.try_into().unwrap()
        }
        let mut jobs = GithubJobs::new(&c);
        let mut j = matched(&c);
        let a = j.job_id;
        let b = from_value(json!(20)).unwrap();
        let run = first_claim(&mut jobs, &j, NOW);
        assert!(jobs.mark_provisioned((a, 1), lease(run)));
        j.job_id = b;
        assert_eq!(jobs.enqueue(&j, at(1)), Admission::Enqueued);
        if spot {
            let other = jobs.claim(at(1)).unwrap();
            assert_eq!(other.job_id, b);
            assert!(jobs.register(&j, 1, b.0));
            assert!(jobs.mark_provisioned((b, 1), lease(other.run_id)));
            jobs.reconcile_ended((a, 1), LeaseOutcome::Ended, at(2));
        }
        let (seed, actual) = if spot { (b, a) } else { (a, b) };
        let assignment = Assignment::Managed(seed, 1, None);
        jobs.in_progress(actual, &j.repo, &assignment, at(3));
        jobs.mark_completed(actual, &j.repo, &assignment, at(4));
        assert!(matches!(jobs.get(seed), Some(JobRecord::Waiting { .. })));
        for item in jobs.cleanup().to_vec() {
            if let Cleanup::Release(run) = item.action {
                jobs.confirm_release(&run)
            }
        }
        let retry = jobs.claim(at(5)).unwrap();
        assert_eq!((retry.job_id, retry.pending.attempts), (seed, 2));
    }
}

#[test]
fn assigned_claim_survives_expiry() {
    let c = config();
    let mut jobs = GithubJobs::new(&c);
    let j = matched(&c);
    let id = j.job_id;
    first_claim(&mut jobs, &j, NOW);
    jobs.in_progress(id, &j.repo, &Assignment::Managed(id, 1, None), at(2));
    jobs.expire_stale(at(300));
    assert!(
        matches!(jobs.runners().next().unwrap().1.state,RunnerState::Busy{job_id,..} if job_id==id)
    );
    assert!(jobs.cleanup().is_empty());
}

#[test]
fn idle_deadline_and_cancellation_check_github_before_release() {
    for cancel in [true, false] {
        let c = config();
        let j = matched(&c);
        let id = j.job_id;
        let mut jobs = GithubJobs::new(&c);
        let run = first_claim(&mut jobs, &j, NOW);
        assert!(jobs.mark_provisioned((id, 1), lease(run.clone())));
        if cancel {
            jobs.mark_completed(id, &j.repo, &Assignment::External, at(1))
        } else {
            jobs.expire_stale(at(899));
            assert!(jobs.cleanup().is_empty());
            jobs.expire_stale(at(900));
        }
        let Cleanup::CheckIdle(reg) = jobs.cleanup()[0].action.clone() else {
            panic!()
        };
        jobs.confirm_delete(&reg, Deletion::NotFound);
        assert_eq!(jobs.cleanup()[0].action, Cleanup::Release(run));
    }
}

#[test]
fn uncertain_registration_retries_by_name_and_alerts_once() {
    use super::{auth::retry_delay, types::runner_name};
    let c = config();
    let j = matched(&c);
    let mut jobs = GithubJobs::new(&c);
    assert_eq!(jobs.enqueue(&j, NOW), Admission::Enqueued);
    let claim = jobs.claim(NOW).unwrap();
    jobs.expire_stale(at(300));
    jobs.confirm_release(&claim.run_id);
    let item = jobs.cleanup()[0].clone();
    let Cleanup::CheckIdle(reg) = &item.action else {
        panic!()
    };
    assert_eq!(reg.id, None);
    assert_eq!(runner_name(reg.key.0, reg.key.1), "cloudlease-gha-10-a1");
    for (n, secs) in [10, 20, 40, 80, 160, 320, 640, 900].into_iter().enumerate() {
        let work = jobs.cleanup()[0].clone();
        assert!(!jobs.cleanup_failed(&work, CleanupFailure::Retry(Duration::ZERO), NOW));
        assert_eq!(jobs.cleanup()[0].attempts, n as u16 + 1);
        assert_eq!(jobs.cleanup()[0].retry_at, at(secs));
    }
    let delay = retry_delay(429, Some("2400"), None, None, NOW);
    assert_eq!(delay, Some(Duration::from_secs(2400)));
    assert_eq!(
        retry_delay(403, None, Some("0"), Some("3600"), NOW),
        Some(Duration::from_secs(3600))
    );
    let work = jobs.cleanup()[0].clone();
    assert!(!jobs.cleanup_failed(&work, CleanupFailure::Retry(delay.unwrap()), NOW));
    assert_eq!(jobs.cleanup()[0].retry_at, at(2400));
    let work = jobs.cleanup()[0].clone();
    assert!(jobs.cleanup_failed(&work, CleanupFailure::Permanent, at(2400)));
    assert!(!jobs.cleanup_failed(&work, CleanupFailure::Permanent, at(2400)));
    assert!(jobs.cleanup().is_empty());
}

#[test]
fn route_must_supply_every_requested_label() {
    let mut value = delivery();
    value["workflow_job"]["labels"] = json!(["linux", "cloudlease", "GPU"]);
    let payload = from_value(value).unwrap();
    assert_eq!(
        evaluate_queued_webhook(&config(), &payload, true),
        QueuedWebhookDecision::Ignore(IgnoreReason::UnsupportedLabels)
    );
}

#[test]
fn idle_watchdog_stops_runner_and_releases_lease() {
    use std::{fs, process::Command};
    let script = include_str!("../../boot/github-runner.sh");
    let release = script
        .split_once("watchdog=")
        .unwrap()
        .1
        .split_once("ttl=")
        .unwrap()
        .0;
    let tail = script
        .split_once("runuser -u runner -- ./run.sh --jitconfig \"$JIT_CONFIG\" &")
        .unwrap()
        .1;
    let dir = std::env::temp_dir().join(format!("cloudlease-watch-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let mock = format!(
        "set -eu\npost() {{ echo \"$1\" > released; }}\nwatchdog={release}\nsleep 5 &{tail}"
    )
    .replace("/tmp/cloudlease-job-started", "started");
    let result = Command::new("sh")
        .current_dir(&dir)
        .env("CLOUDLEASE_IDLE_TIMEOUT_SECS", "0")
        .args(["-c", &mock])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert_eq!(
        fs::read_to_string(dir.join("released")).unwrap(),
        "release\n"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn requeue_after_lease_loss_preserves_attempt_and_queue_time() {
    let c = config();
    let j = matched(&c);
    let id = j.job_id;
    let mut jobs = GithubJobs::new(&c);
    let run = first_claim(&mut jobs, &j, NOW);
    assert!(jobs.mark_provisioned((id, 1), lease(run)));
    jobs.in_progress(id, &j.repo, &Assignment::Managed(id, 1, None), at(2));
    assert_eq!(jobs.enqueue(&j, at(3)), Admission::Duplicate);
    jobs.reconcile_ended((id, 1), LeaseOutcome::Unverified, at(3));
    assert_eq!(jobs.active_count(), 1);
    jobs.reconcile_ended((id, 1), LeaseOutcome::Queued(id), at(4));
    let claim = jobs.claim(at(5)).unwrap();
    assert_eq!((claim.pending.attempts, claim.pending.queued_at), (2, NOW));
    assert_eq!(claim.pending.expires_at, at(1800));
}

#[test]
fn permanent_release_failure_alerts_once_and_holds_capacity() {
    let c = config();
    let mut j = matched(&c);
    let id = j.job_id;
    let mut jobs = GithubJobs::new(&c);
    let run = first_claim(&mut jobs, &j, NOW);
    jobs.mark_completed(id, &j.repo, &Assignment::Managed(id, 1, None), at(1));
    let item = jobs.cleanup()[0].clone();
    assert_eq!(item.action, Cleanup::Release(run));
    assert!(jobs.cleanup_failed(&item, CleanupFailure::Permanent, at(2)));
    let retry = jobs.cleanup()[0].clone();
    assert!(retry.alerted);
    assert_eq!(retry.retry_at, at(3602));
    assert!(!jobs.cleanup_failed(&retry, CleanupFailure::Permanent, at(3602)));
    j.job_id = from_value(json!(21)).unwrap();
    assert_eq!(jobs.enqueue(&j, at(3603)), Admission::Enqueued);
    assert_eq!(jobs.claim(at(3603)), None);
}

fn confirm_idle(jobs: &mut GithubJobs<'_>) {
    let Cleanup::CheckIdle(reg) = jobs.cleanup()[0].action.clone() else {
        panic!()
    };
    jobs.confirm_delete(&reg, Deletion::Deleted);
}

#[test]
fn unknown_status_and_capacity_retry_without_terminal_failure() {
    use super::{
        auth::{LiveJob, WorkflowJobStatus},
        jobs::retry_backoff,
    };
    for status in ["pending", "waiting", "requested"] {
        let job: WorkflowJobStatus = from_value(json!({"id":10,"status":status})).unwrap();
        assert!(matches!(
            job.current(from_value(json!(10)).unwrap()),
            Some(LiveJob::Other)
        ));
    }
    assert_eq!(
        [1, 2, 3, 4, u16::MAX].map(|n| retry_backoff(n).as_secs()),
        [60, 120, 240, 300, 300]
    );
}

#[test]
fn busy_unknown_does_not_supply_capacity_and_unrelated_jobs_are_ignored() {
    let mut c = config();
    c.max_concurrent_jobs = 2.try_into().unwrap();
    let j = matched(&c);
    let mut jobs = GithubJobs::new(&c);
    jobs.in_progress(j.job_id, &j.repo, &Assignment::External, NOW);
    assert_eq!(jobs.next_alarm(NOW), None);
    let run = first_claim(&mut jobs, &j, NOW);
    assert!(jobs.mark_provisioned((j.job_id, 1), lease(run)));
    jobs.expire_stale(at(900));
    let Cleanup::CheckIdle(reg) = jobs.cleanup()[0].action.clone() else {
        panic!()
    };
    jobs.confirm_delete(&reg, Deletion::Busy);
    assert!(matches!(
        jobs.runners().next().unwrap().1.state,
        RunnerState::BusyUnknown { .. }
    ));
    assert_eq!(jobs.claim(at(901)).unwrap().pending.attempts, 2);
}

#[test]
fn only_guaranteed_architectures_are_advertised() {
    let mut raw = settings();
    raw["labels"]["CloudLease"]["fallback_classes"] = json!([]);
    let c = GithubActionsConfig::parse(&raw.to_string(), &machines()).unwrap();
    let mut p: WorkflowJobPayload = from_value(delivery()).unwrap();
    p.workflow_job.labels.push("arm64".into());
    assert_eq!(
        evaluate_queued_webhook(&c, &p, true),
        QueuedWebhookDecision::Ignore(IgnoreReason::UnsupportedLabels)
    );
    p.workflow_job.labels.pop();
    p.workflow_job.labels.push("X64".into());
    let QueuedWebhookDecision::VerifyRun(j) = evaluate_queued_webhook(&c, &p, true) else {
        panic!()
    };
    assert!(
        JitConfigRequest::new(&c, &j, 1)
            .labels
            .contains(&RunnerLabel::parse("x64").unwrap())
    );
    raw["labels"]["CloudLease"]["extra_labels"] = json!(["arm64"]);
    assert!(GithubActionsConfig::parse(&raw.to_string(), &machines()).is_err());
}

#[test]
fn unavailable_live_status_cannot_hold_a_dead_executor_past_expiry() {
    let c = config();
    let j = matched(&c);
    let id = j.job_id;
    let mut jobs = GithubJobs::new(&c);
    let run = first_claim(&mut jobs, &j, NOW);
    assert!(jobs.mark_provisioned((id, 1), lease(run)));
    assert!(jobs.in_progress(id, &j.repo, &Assignment::Managed(id, 1, None), at(1)));
    jobs.reconcile_ended((id, 1), LeaseOutcome::Unverified, at(1800));
    assert_eq!(jobs.active_count(), 0);
    assert!(matches!(
        jobs.get(id),
        Some(JobRecord::Completed {
            reason: JobCompletionReason::LeaseEnded,
            ..
        })
    ));
}

#[test]
fn lost_executor_while_still_in_progress_accepts_later_queued_delivery_and_expires() {
    let c = config();
    let j = matched(&c);
    let id = j.job_id;
    let mut jobs = GithubJobs::new(&c);
    let run = first_claim(&mut jobs, &j, NOW);
    let deadline = at(1800);
    assert!(jobs.mark_provisioned((id, 1), lease(run)));
    assert!(jobs.in_progress(id, &j.repo, &Assignment::Managed(id, 1, None), at(1)));
    jobs.reconcile_ended((id, 1), LeaseOutcome::StillRunning, at(10));
    assert_eq!(jobs.active_count(), 0);
    assert!(matches!(jobs.get(id), Some(JobRecord::LostExecutor { .. })));
    assert_eq!(jobs.next_alarm(at(10)), Some(deadline));

    // a later queued webhook before the original queue deadline re-enqueues with the same deadline and attempt count
    assert_eq!(jobs.enqueue(&j, at(20)), Admission::Enqueued);
    let retry = jobs.claim(at(20)).unwrap();
    assert_eq!(retry.job_id, id);
    assert_eq!(retry.pending.attempts, 2);
    assert_eq!(retry.pending.expires_at, deadline);

    // without a later queued delivery, LostExecutor transitions to Completed at the original deadline
    assert!(jobs.register(&j, 2, id.0));
    assert!(jobs.mark_provisioned((id, 2), lease(retry.run_id)));
    assert!(jobs.in_progress(id, &j.repo, &Assignment::Managed(id, 2, None), at(25)));
    jobs.reconcile_ended((id, 2), LeaseOutcome::StillRunning, at(30));
    assert!(matches!(jobs.get(id), Some(JobRecord::LostExecutor { .. })));
    let expired = jobs.expire_stale(deadline);
    assert!(expired.deferred.is_empty());
    assert!(matches!(
        jobs.get(id),
        Some(JobRecord::Completed {
            reason: JobCompletionReason::LeaseEnded,
            ..
        })
    ));
    assert_eq!(jobs.enqueue(&j, at(1801)), Admission::AlreadyCompleted);
}

#[test]
fn zero_runner_id_and_empty_name_parse_as_unassigned_and_secondary_rate_limits_backoff() {
    use super::auth::{LiveJob, WorkflowJobStatus, body_retry_delay};

    let queued: WorkflowJobStatus = from_value(json!({
        "id": 151299263445_u64,
        "status": "queued",
        "runner_id": 0,
        "runner_name": ""
    }))
    .unwrap();
    assert!(matches!(
        queued.current(from_value(json!(151299263445_u64)).unwrap()),
        Some(LiveJob::Queued)
    ));

    let canceled: WorkflowJobStatus = from_value(json!({
        "id": 151299263445_u64,
        "status": "completed",
        "runner_id": 0,
        "runner_name": ""
    }))
    .unwrap();
    assert!(matches!(
        canceled.current(from_value(json!(151299263445_u64)).unwrap()),
        Some(LiveJob::Completed(Assignment::Unassigned))
    ));

    let mut raw = delivery();
    raw["workflow_job"]["runner_id"] = json!(0);
    raw["workflow_job"]["runner_name"] = json!("");
    let parsed: WorkflowJobPayload = from_value(raw).unwrap();
    assert_eq!(parsed.workflow_job.runner_id, None);
    assert!(matches!(
        Assignment::parse(
            parsed.workflow_job.runner_name.as_deref(),
            parsed.workflow_job.runner_id,
        ),
        Assignment::Unassigned
    ));

    assert_eq!(
        body_retry_delay(
            403,
            br#"{"message":"You have exceeded a secondary rate limit. Please wait a few minutes before you try again."}"#,
        ),
        Some(Duration::from_secs(60))
    );
    assert_eq!(
        body_retry_delay(
            403,
            br#"{"message":"Resource not accessible by integration"}"#,
        ),
        None
    );
    assert_eq!(
        body_retry_delay(401, br#"{"message":"secondary rate limit"}"#),
        None
    );
}
