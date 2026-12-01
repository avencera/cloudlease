//! Every protocol flow driven against a fresh control plane
//!
//! The order is deliberate. The two alarm-bound flows, lease expiry and queue
//! deadline, start early and are asserted at the end so their wall-clock waits
//! overlap the rest of the run instead of adding up.

use std::{
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use cloudlease_client::WorkClientError;
use cloudlease_queue::{
    ActiveLeaseIdentity, ClaimWorkRequest, ExternalQueueInitializationRequest, LeaseId, MutationId,
    OperatorStatus, PublishWorkerObservationRequest, QueueCatalogEntry,
    QueueInitializationResponse, QueueState, RegisterWorkerRequest, RenewLeaseRequest,
    UnitInspectionRequest, WorkAction, WorkErrorCode, WorkHandshakeRequest, WorkPayloadDigest,
    WorkProtocolRequest, WorkProtocolResponse, WorkQueueId, WorkResult, WorkUnitId, WorkerId,
    WorkerLogChunk, WorkerLogPage, WorkerLogStream, WorkerLogsRequest, WorkerTelemetrySample,
};
use serde::Deserialize;
use serde_json::Value;

use crate::{
    Deployment, SmokeError, fixture,
    harness::{Bearer, Checks, RawResponse},
    state::SmokeState,
};

/// Wait that covers a 5 s lease plus the reap alarm's own scheduling margin
const LEASE_EXPIRY_WAIT: Duration = Duration::from_secs(9);
/// Wait that covers a 6 s queue deadline plus the deadline alarm's margin
const DEADLINE_WAIT: Duration = Duration::from_secs(8);
/// Seconds of queue lifetime given to the queue that must close on its deadline
const DEADLINE_QUEUE_SECONDS: i64 = 6;
/// Operator label written into the deployment catalog
const QUEUE_LABEL: &str = "cloudlease smoke";
/// The exact completion body whose whitespace must survive durable storage
const RETAINED_RESULT: &str = r#"{"z": 1,  "a": {"nested": true}}"#;

/// Drives every flow and reports whether all of them passed
pub async fn run(deployment: &Deployment, state_file: &Path) -> Result<bool, SmokeError> {
    let mut checks = Checks::new("full");

    readiness(deployment, &mut checks).await?;
    let queue = Queue::create(deployment, &mut checks).await?;
    let deadline_queue = DeadlineQueue::create(deployment, &mut checks).await?;

    handshake(deployment, &queue, &mut checks).await?;
    register(deployment, &queue, &mut checks).await?;
    let completion = complete_first_unit(deployment, &queue, &mut checks).await?;
    let logs = observability(deployment, &queue, &mut checks).await?;
    body_limits(deployment, &queue, &mut checks).await?;
    envelope_rejections(deployment, &queue, &mut checks).await?;
    catalog(deployment, &queue, &mut checks).await?;

    let expiring = claim_expiring_lease(deployment, &queue, &mut checks).await?;
    wait_until(
        expiring.claimed_at + LEASE_EXPIRY_WAIT,
        &checks,
        "lease-expiry alarm",
    )
    .await;
    reclaim_expired_lease(deployment, &queue, &expiring, &mut checks).await?;

    wait_until(
        deadline_queue.created_at + DEADLINE_WAIT,
        &checks,
        "queue-deadline alarm",
    )
    .await;
    deadline_close(deployment, &deadline_queue, &mut checks).await?;
    remove_terminal_catalog_entry(deployment, &queue, &deadline_queue, &mut checks).await?;

    let status = operator_status(deployment, &queue.queue_id).await?;
    SmokeState {
        queue_id: queue.queue_id.clone(),
        worker_token: queue.worker_token.clone(),
        worker_id: queue.worker_id.clone(),
        queue_label: QUEUE_LABEL.to_owned(),
        complete_envelope: completion.envelope,
        total_units: status.summary.total_units,
        completed_units: status.summary.completed_units,
        log_line_count: logs.line_count,
        last_log_sequence: logs.last_sequence,
    }
    .write(state_file)?;

    Ok(checks.succeeded())
}

/// The queue every worker flow runs against
struct Queue {
    queue_id: WorkQueueId,
    worker_id: WorkerId,
    worker_token: String,
    endpoint: cloudlease_client::WorkEndpoint,
}

impl Queue {
    /// Creates the smoke queue and proves the creation authority rules
    async fn create(deployment: &Deployment, checks: &mut Checks) -> Result<Self, SmokeError> {
        let queue_id = fixture::queue_id()?;
        let worker_token = fixture::worker_token();
        let units = fixture::units()?;
        let request = fixture::queue_request(queue_id.clone(), &units, unix_now() + 3_600)?;
        let initialization = fixture::initialization(request, units, worker_token.clone());

        let created = create_queue(deployment, &initialization).await?;
        checks.check(
            "queue created",
            created.status == 200
                && created
                    .typed::<QueueInitializationResponse>()
                    .is_ok_and(|response| response.created && response.state == QueueState::Active),
            &created,
        );

        let replayed = create_queue(deployment, &initialization).await?;
        checks.check(
            "identical queue init replays as existing",
            replayed.status == 200
                && replayed
                    .typed::<QueueInitializationResponse>()
                    .is_ok_and(|response| !response.created),
            &replayed,
        );

        let operator = deployment
            .raw
            .post_json(
                "/v1/queues",
                Bearer::Token(&deployment.operator),
                &initialization,
            )
            .await?;
        checks.check(
            "queue init rejects operator authority",
            operator.status == 401 && operator.route_error() == "unauthorized",
            &operator,
        );

        let mut secret_token = initialization.clone();
        secret_token.request.queue_id = fixture::queue_id()?;
        secret_token.worker_token = deployment.operator.clone();
        let rejected = create_queue(deployment, &secret_token).await?;
        checks.check(
            "worker token equal to a deployment secret is rejected",
            rejected.status == 400 && rejected.route_error() == "invalid_request",
            &rejected,
        );

        let mut millisecond_deadline = initialization.clone();
        millisecond_deadline.request.queue_id = fixture::queue_id()?;
        millisecond_deadline.request.deadline_unix_seconds = unix_now() * 1_000;
        let too_far = create_queue(deployment, &millisecond_deadline).await?;
        checks.check(
            "a millisecond deadline is rejected as too far out",
            too_far.status == 400 && too_far.route_error() == "invalid_request",
            &too_far,
        );

        let worker_id = WorkerId::new("smoke-worker")
            .map_err(|error| SmokeError::Fixture(error.to_string()))?;
        let endpoint = deployment.work_endpoint(queue_id.clone(), &worker_token)?;
        Ok(Self {
            queue_id,
            worker_id,
            worker_token,
            endpoint,
        })
    }
}

/// The separate queue whose only job is to close on its own deadline
struct DeadlineQueue {
    queue_id: WorkQueueId,
    initialization: ExternalQueueInitializationRequest,
    created_at: Instant,
}

impl DeadlineQueue {
    async fn create(deployment: &Deployment, checks: &mut Checks) -> Result<Self, SmokeError> {
        let queue_id = fixture::queue_id()?;
        let units = fixture::units()?;
        let request = fixture::queue_request(
            queue_id.clone(),
            &units,
            unix_now() + DEADLINE_QUEUE_SECONDS,
        )?;
        let initialization = fixture::initialization(request, units, fixture::worker_token());
        let created_at = Instant::now();
        let response = create_queue(deployment, &initialization).await?;
        checks.check(
            "short-deadline queue created",
            response.status == 200
                && response
                    .typed::<QueueInitializationResponse>()
                    .is_ok_and(|response| response.created),
            &response,
        );
        Ok(Self {
            queue_id,
            initialization,
            created_at,
        })
    }
}

async fn readiness(deployment: &Deployment, checks: &mut Checks) -> Result<(), SmokeError> {
    #[derive(Deserialize)]
    struct Readiness {
        ready: bool,
    }

    let ready = deployment
        .raw
        .get("/v1/ready", Bearer::Token(&deployment.operator))
        .await?;
    checks.check(
        "readiness answers an operator",
        ready.status == 200 && ready.typed::<Readiness>().is_ok_and(|body| body.ready),
        &ready,
    );

    let anonymous = deployment.raw.get("/v1/ready", Bearer::None).await?;
    checks.check(
        "readiness rejects an anonymous caller",
        anonymous.status == 401 && anonymous.route_error() == "unauthorized",
        &anonymous,
    );
    Ok(())
}

async fn handshake(
    deployment: &Deployment,
    queue: &Queue,
    checks: &mut Checks,
) -> Result<(), SmokeError> {
    let request = WorkHandshakeRequest::new(
        queue.queue_id.clone(),
        queue.worker_id.clone(),
        fixture::capabilities()?,
    );
    let accepted = deployment.client.handshake(&queue.endpoint, request).await;
    checks.check(
        "handshake accepts the worker capability document",
        accepted
            .as_ref()
            .is_ok_and(|accepted| accepted.protocol_version == 3 && !accepted.capability_bound),
        describe(&accepted),
    );
    Ok(())
}

async fn register(
    deployment: &Deployment,
    queue: &Queue,
    checks: &mut Checks,
) -> Result<(), SmokeError> {
    let mutation_id = MutationId::new();
    let receipt = deployment
        .client
        .register(
            &queue.endpoint,
            RegisterWorkerRequest {
                queue_id: queue.queue_id.clone(),
                worker_id: queue.worker_id.clone(),
                mutation_id: mutation_id.clone(),
            },
        )
        .await;
    checks.check(
        "worker registers",
        receipt
            .as_ref()
            .is_ok_and(|receipt| receipt.mutation_id == mutation_id),
        describe(&receipt),
    );
    Ok(())
}

/// The exact completion envelope the post-restart phase replays
struct Completion {
    envelope: String,
}

async fn complete_first_unit(
    deployment: &Deployment,
    queue: &Queue,
    checks: &mut Checks,
) -> Result<Completion, SmokeError> {
    let claim_mutation = MutationId::new();
    let claimed = deployment
        .client
        .claim(&queue.endpoint, claim_request(queue, &claim_mutation))
        .await;
    let assignment = claimed
        .as_ref()
        .ok()
        .and_then(|outcome| outcome.assignment.clone());
    checks.check(
        "claim assigns the first manifest unit",
        assignment
            .as_ref()
            .is_some_and(|assignment| assignment.unit_id.as_str() == "unit-0"),
        describe(&claimed),
    );
    let assignment = assignment.ok_or_else(|| {
        SmokeError::Aborted("claim returned no assignment; later flows cannot run".to_owned())
    })?;

    let replayed = deployment
        .client
        .claim(&queue.endpoint, claim_request(queue, &claim_mutation))
        .await;
    checks.check(
        "claim replay returns the same lease",
        replayed.as_ref().is_ok_and(|outcome| {
            outcome
                .assignment
                .as_ref()
                .is_some_and(|replay| replay.lease_id == assignment.lease_id)
        }),
        describe(&replayed),
    );

    let operator_claim = deployment
        .raw
        .post_json(
            "/v1/work",
            Bearer::Token(&deployment.operator),
            &WorkProtocolRequest::new(WorkAction::Claim(claim_request(queue, &MutationId::new()))),
        )
        .await?;
    checks.check(
        "operator authority cannot claim work",
        operator_claim.status == 401 && operator_claim.protocol_code() == "unauthorized",
        &operator_claim,
    );

    let lease = ActiveLeaseIdentity {
        queue_id: queue.queue_id.clone(),
        unit_id: assignment.unit_id.clone(),
        worker_id: queue.worker_id.clone(),
        lease_id: assignment.lease_id,
    };
    let renewed = deployment
        .client
        .renew(
            &queue.endpoint,
            RenewLeaseRequest {
                lease: lease.clone(),
                mutation_id: MutationId::new(),
                progress: None,
            },
        )
        .await;
    checks.check(
        "renew extends the active lease",
        renewed
            .as_ref()
            .is_ok_and(|outcome| !outcome.queue_cancelled),
        describe(&renewed),
    );

    let envelope = complete_envelope(&lease, &MutationId::new(), RETAINED_RESULT)?;
    let completed = post_work(deployment, &queue.worker_token, envelope.clone()).await?;
    checks.check(
        "complete accepts the result",
        completed.status == 200
            && completed.value().pointer("/payload/already_accepted") == Some(&Value::Bool(false)),
        &completed,
    );

    let repeated = post_work(deployment, &queue.worker_token, envelope.clone()).await?;
    checks.check(
        "repeated completion replays as already accepted",
        repeated.status == 200
            && repeated.value().pointer("/payload/already_accepted") == Some(&Value::Bool(true)),
        &repeated,
    );

    let mutated = envelope
        .replace(
            RETAINED_RESULT,
            &RETAINED_RESULT.replace("\"z\": 1", "\"z\": 2"),
        )
        .replace(
            &WorkPayloadDigest::digest(RETAINED_RESULT).to_string(),
            &WorkPayloadDigest::digest(RETAINED_RESULT.replace("\"z\": 1", "\"z\": 2")).to_string(),
        );
    let conflict = post_work(deployment, &queue.worker_token, mutated).await?;
    checks.check(
        "mutation identity reused with other content conflicts",
        conflict.status == 409 && conflict.protocol_code() == "mutation_conflict",
        &conflict,
    );

    let inspection = operator_action(
        deployment,
        WorkAction::UnitInspection(UnitInspectionRequest {
            queue_id: queue.queue_id.clone(),
            unit_id: assignment.unit_id.clone(),
            after_event_sequence: 0,
            event_limit: 32,
        }),
    )
    .await?;
    checks.check(
        "inspection returns the retained result byte for byte",
        inspection.status == 200 && inspection.body.contains(RETAINED_RESULT),
        &inspection,
    );

    let worker_inspection = deployment
        .raw
        .post_json(
            "/v1/work",
            Bearer::Token(&queue.worker_token),
            &WorkProtocolRequest::new(WorkAction::UnitInspection(UnitInspectionRequest {
                queue_id: queue.queue_id.clone(),
                unit_id: assignment.unit_id.clone(),
                after_event_sequence: 0,
                event_limit: 32,
            })),
        )
        .await?;
    checks.check(
        "worker authority cannot inspect a unit",
        worker_inspection.status == 401 && worker_inspection.protocol_code() == "unauthorized",
        &worker_inspection,
    );

    let status = operator_status(deployment, &queue.queue_id).await?;
    checks.check(
        "operator status counts the completed unit",
        status.summary.completed_units == 1
            && status.summary.total_units == fixture::UNIT_COUNT as u64,
        format!("{summary:?}", summary = status.summary),
    );

    Ok(Completion { envelope })
}

/// What the post-restart phase must still be able to read back
struct Observability {
    line_count: usize,
    last_sequence: u64,
}

async fn observability(
    deployment: &Deployment,
    queue: &Queue,
    checks: &mut Checks,
) -> Result<Observability, SmokeError> {
    let first = deployment
        .client
        .publish_observation(
            &queue.endpoint,
            PublishWorkerObservationRequest {
                queue_id: queue.queue_id.clone(),
                worker_id: queue.worker_id.clone(),
                mutation_id: MutationId::new(),
                telemetry: Some(telemetry_sample()),
                logs: log_chunks(1, 3),
            },
        )
        .await;
    checks.check(
        "worker publishes telemetry and log lines",
        first.is_ok(),
        describe(&first),
    );

    let second = deployment
        .client
        .publish_observation(
            &queue.endpoint,
            PublishWorkerObservationRequest {
                queue_id: queue.queue_id.clone(),
                worker_id: queue.worker_id.clone(),
                mutation_id: MutationId::new(),
                telemetry: None,
                logs: log_chunks(4, 2),
            },
        )
        .await;
    checks.check(
        "a later push appends without resending telemetry",
        second.is_ok(),
        describe(&second),
    );

    let ghost = WorkerId::new("smoke-ghost-worker")
        .map_err(|error| SmokeError::Fixture(error.to_string()))?;
    let unregistered = deployment
        .client
        .publish_observation(
            &queue.endpoint,
            PublishWorkerObservationRequest {
                queue_id: queue.queue_id.clone(),
                worker_id: ghost,
                mutation_id: MutationId::new(),
                telemetry: Some(telemetry_sample()),
                logs: Vec::new(),
            },
        )
        .await;
    checks.check(
        "an unregistered worker cannot publish observations",
        matches!(
            unregistered.as_ref(),
            Err(WorkClientError::Remote(error))
                if error.code == WorkErrorCode::WorkerNotRegistered
        ),
        describe(&unregistered),
    );

    let first_page = worker_log_page(deployment, queue, 0, 3).await?;
    checks.check(
        "operator reads the first retained log page",
        first_page.lines.len() == 3
            && first_page.next_after_sequence == Some(3)
            && first_page.lines[0].stream == WorkerLogStream::Stdout,
        format!("{first_page:?}"),
    );

    let second_page = worker_log_page(deployment, queue, 3, 3).await?;
    checks.check(
        "the log cursor returns the remaining lines and ends the page",
        second_page.lines.len() == 2 && second_page.next_after_sequence.is_none(),
        format!("{second_page:?}"),
    );

    let worker_read = deployment
        .raw
        .post_json(
            "/v1/work",
            Bearer::Token(&queue.worker_token),
            &WorkProtocolRequest::new(WorkAction::WorkerLogs(WorkerLogsRequest {
                queue_id: queue.queue_id.clone(),
                worker_id: queue.worker_id.clone(),
                after_sequence: 0,
                limit: 8,
            })),
        )
        .await?;
    checks.check(
        "worker authority cannot read worker logs",
        worker_read.status == 401 && worker_read.protocol_code() == "unauthorized",
        &worker_read,
    );

    let operator_push = operator_action(
        deployment,
        WorkAction::PublishWorkerObservation(PublishWorkerObservationRequest {
            queue_id: queue.queue_id.clone(),
            worker_id: queue.worker_id.clone(),
            mutation_id: MutationId::new(),
            telemetry: Some(telemetry_sample()),
            logs: Vec::new(),
        }),
    )
    .await?;
    checks.check(
        "operator authority cannot publish observations",
        operator_push.status == 401 && operator_push.protocol_code() == "unauthorized",
        &operator_push,
    );

    let status = operator_status(deployment, &queue.queue_id).await?;
    let telemetry = status
        .workers
        .iter()
        .find(|worker| worker.worker_id == queue.worker_id)
        .and_then(|worker| worker.telemetry.clone());
    checks.check(
        "worker summary carries the latest telemetry sample",
        telemetry
            .as_ref()
            .is_some_and(|sample| sample.gpu_name.as_deref() == Some("cloudlease Smoke GPU")),
        format!("{telemetry:?}"),
    );

    let lines = [first_page.lines, second_page.lines].concat();
    Ok(Observability {
        line_count: lines.len(),
        last_sequence: lines.last().map(|line| line.sequence).unwrap_or_default(),
    })
}

async fn body_limits(
    deployment: &Deployment,
    queue: &Queue,
    checks: &mut Checks,
) -> Result<(), SmokeError> {
    let work = deployment
        .raw
        .post(
            "/v1/work",
            Bearer::Token(&queue.worker_token),
            padded_body(2 * 1024 * 1024 + 1),
        )
        .await?;
    checks.check(
        "work bodies over 2 MiB are rejected",
        work.status == 413 && work.protocol_code() == "request_too_large",
        &work,
    );

    let creation = deployment
        .raw
        .post(
            "/v1/queues",
            Bearer::Token(&deployment.admin),
            padded_body(8 * 1024 * 1024 + 1),
        )
        .await?;
    checks.check(
        "queue creation bodies over 8 MiB are rejected",
        creation.status == 413 && creation.route_error() == "request_too_large",
        &creation,
    );

    let handshake = deployment
        .raw
        .post(
            "/v1/work/handshake",
            Bearer::Token(&queue.worker_token),
            padded_body(16 * 1024 + 1),
        )
        .await?;
    checks.check(
        "handshake bodies over 16 KiB are rejected",
        handshake.status == 413 && handshake.protocol_code() == "request_too_large",
        &handshake,
    );

    let catalog = deployment
        .raw
        .send(
            reqwest::Method::PUT,
            &format!("/v1/queues/{queue_id}", queue_id = queue.queue_id),
            Bearer::Token(&deployment.operator),
            Some(padded_body(1024 + 1)),
        )
        .await?;
    checks.check(
        "catalog bodies over 1 KiB are rejected",
        catalog.status == 413 && catalog.route_error() == "request_too_large",
        &catalog,
    );

    let profile = deployment
        .raw
        .post(
            "/v1/worker-profiles",
            Bearer::Token(&deployment.admin),
            padded_body(64 * 1024 + 1),
        )
        .await?;
    checks.check(
        "worker profile bodies over 64 KiB are rejected",
        profile.status == 413 && profile.route_error() == "request_too_large",
        &profile,
    );
    Ok(())
}

async fn envelope_rejections(
    deployment: &Deployment,
    queue: &Queue,
    checks: &mut Checks,
) -> Result<(), SmokeError> {
    let future_version = deployment
        .raw
        .post(
            "/v1/work",
            Bearer::Token(&queue.worker_token),
            r#"{"version":4,"action":"drain","payload":{}}"#.to_owned(),
        )
        .await?;
    checks.check(
        "an undecodable future envelope answers unsupported_version",
        future_version.status == 400 && future_version.protocol_code() == "unsupported_version",
        &future_version,
    );

    let ghost_queue = fixture::queue_id()?;
    let ghost_token = fixture::worker_token();
    let ghost = deployment
        .raw
        .post_json(
            "/v1/work",
            Bearer::Token(&ghost_token),
            &WorkProtocolRequest::new(WorkAction::Claim(ClaimWorkRequest {
                queue_id: ghost_queue,
                worker_id: queue.worker_id.clone(),
                mutation_id: MutationId::new(),
            })),
        )
        .await?;
    checks.check(
        "an unknown queue with an unproven token answers 401, not 404",
        ghost.status == 401 && ghost.protocol_code() == "unauthorized",
        &ghost,
    );

    // a cursor past the JavaScript safe-integer boundary cannot round-trip
    // through Durable Object SQLite, which is a caller error, not an outage
    let unsafe_cursor = operator_action(
        deployment,
        WorkAction::UnitInspection(UnitInspectionRequest {
            queue_id: queue.queue_id.clone(),
            unit_id: WorkUnitId::new("unit-0")
                .map_err(|error| SmokeError::Fixture(error.to_string()))?,
            after_event_sequence: (1 << 53) + 1,
            event_limit: 8,
        }),
    )
    .await?;
    checks.check(
        "an unsafe inspection cursor answers invalid_request",
        unsafe_cursor.status == 400 && unsafe_cursor.protocol_code() == "invalid_request",
        &unsafe_cursor,
    );
    Ok(())
}

async fn catalog(
    deployment: &Deployment,
    queue: &Queue,
    checks: &mut Checks,
) -> Result<(), SmokeError> {
    let path = format!("/v1/queues/{queue_id}", queue_id = queue.queue_id);
    let labelled = deployment
        .raw
        .send(
            reqwest::Method::PUT,
            &path,
            Bearer::Token(&deployment.operator),
            Some(format!(r#"{{"label":"{QUEUE_LABEL}"}}"#)),
        )
        .await?;
    checks.check(
        "operator labels the catalog entry",
        labelled.status == 200
            && labelled
                .typed::<QueueCatalogEntry>()
                .is_ok_and(|entry| entry.label.as_deref() == Some(QUEUE_LABEL)),
        &labelled,
    );

    let entry = deployment
        .raw
        .get(&path, Bearer::Token(&deployment.operator))
        .await?;
    checks.check(
        "the catalog returns the labelled entry",
        entry.status == 200
            && entry
                .typed::<QueueCatalogEntry>()
                .is_ok_and(|entry| entry.queue_id == queue.queue_id),
        &entry,
    );

    let overviews = deployment
        .raw
        .get(
            "/v1/queue-overviews?limit=100",
            Bearer::Token(&deployment.operator),
        )
        .await?;
    checks.check(
        "queue overviews list the smoke queue",
        overviews.status == 200 && overviews.body.contains(queue.queue_id.as_str()),
        &overviews,
    );

    let admin_overviews = deployment
        .raw
        .get(
            "/v1/queue-overviews?limit=100",
            Bearer::Token(&deployment.admin),
        )
        .await?;
    checks.check(
        "queue overviews stay operator-only",
        admin_overviews.status == 401 && admin_overviews.route_error() == "unauthorized",
        &admin_overviews,
    );

    let active_removal = deployment
        .raw
        .send(
            reqwest::Method::DELETE,
            &path,
            Bearer::Token(&deployment.operator),
            None,
        )
        .await?;
    checks.check(
        "an active queue cannot leave the catalog",
        active_removal.status == 409 && active_removal.route_error() == "queue_active",
        &active_removal,
    );
    Ok(())
}

/// The lease that is left to expire while the rest of the run continues
struct ExpiringLease {
    unit_id: WorkUnitId,
    lease_id: LeaseId,
    claimed_at: Instant,
}

async fn claim_expiring_lease(
    deployment: &Deployment,
    queue: &Queue,
    checks: &mut Checks,
) -> Result<ExpiringLease, SmokeError> {
    let claimed = deployment
        .client
        .claim(&queue.endpoint, claim_request(queue, &MutationId::new()))
        .await;
    let claimed_at = Instant::now();
    let assignment = claimed
        .as_ref()
        .ok()
        .and_then(|outcome| outcome.assignment.clone());
    checks.check(
        "claim assigns the second manifest unit",
        assignment
            .as_ref()
            .is_some_and(|assignment| assignment.unit_id.as_str() == "unit-1"),
        describe(&claimed),
    );
    let assignment = assignment.ok_or_else(|| {
        SmokeError::Aborted("the lease-expiry flow needs an assignment".to_owned())
    })?;
    Ok(ExpiringLease {
        unit_id: assignment.unit_id,
        lease_id: assignment.lease_id,
        claimed_at,
    })
}

async fn reclaim_expired_lease(
    deployment: &Deployment,
    queue: &Queue,
    expiring: &ExpiringLease,
    checks: &mut Checks,
) -> Result<(), SmokeError> {
    let reclaimed = deployment
        .client
        .claim(&queue.endpoint, claim_request(queue, &MutationId::new()))
        .await;
    checks.check(
        "the reap alarm returns the expired unit on a later attempt",
        reclaimed.as_ref().is_ok_and(|outcome| {
            outcome.assignment.as_ref().is_some_and(|assignment| {
                assignment.unit_id == expiring.unit_id && assignment.attempt.get() == 2
            })
        }),
        describe(&reclaimed),
    );

    let stale = deployment
        .client
        .renew(
            &queue.endpoint,
            RenewLeaseRequest {
                lease: ActiveLeaseIdentity {
                    queue_id: queue.queue_id.clone(),
                    unit_id: expiring.unit_id.clone(),
                    worker_id: queue.worker_id.clone(),
                    lease_id: expiring.lease_id,
                },
                mutation_id: MutationId::new(),
                progress: None,
            },
        )
        .await;
    checks.check(
        "an expired lease cannot be renewed",
        matches!(
            stale.as_ref(),
            Err(WorkClientError::Remote(error))
                if matches!(
                    error.code,
                    WorkErrorCode::LeaseExpired | WorkErrorCode::LeaseMismatch
                )
        ),
        describe(&stale),
    );
    Ok(())
}

async fn deadline_close(
    deployment: &Deployment,
    deadline_queue: &DeadlineQueue,
    checks: &mut Checks,
) -> Result<(), SmokeError> {
    let replayed = create_queue(deployment, &deadline_queue.initialization).await?;
    checks.check(
        "an identical init after the deadline still replays as existing",
        replayed.status == 200
            && replayed
                .typed::<QueueInitializationResponse>()
                .is_ok_and(|response| !response.created),
        &replayed,
    );

    let status = operator_status(deployment, &deadline_queue.queue_id).await?;
    checks.check(
        "the deadline alarm closed the queue",
        status.summary.state == QueueState::DeadlineExceeded,
        format!("{state:?}", state = status.summary.state),
    );
    Ok(())
}

async fn remove_terminal_catalog_entry(
    deployment: &Deployment,
    queue: &Queue,
    deadline_queue: &DeadlineQueue,
    checks: &mut Checks,
) -> Result<(), SmokeError> {
    #[derive(Deserialize)]
    struct Removal {
        removed: bool,
    }
    #[derive(Deserialize)]
    struct CatalogPage {
        queues: Vec<QueueCatalogEntry>,
    }

    let removed = deployment
        .raw
        .send(
            reqwest::Method::DELETE,
            &format!("/v1/queues/{queue_id}", queue_id = deadline_queue.queue_id),
            Bearer::Token(&deployment.operator),
            None,
        )
        .await?;
    checks.check(
        "a terminal queue leaves the catalog",
        removed.status == 200 && removed.typed::<Removal>().is_ok_and(|body| body.removed),
        &removed,
    );

    let listed = deployment
        .raw
        .get("/v1/queues?limit=100", Bearer::Token(&deployment.operator))
        .await?;
    let page = listed.typed::<CatalogPage>();
    checks.check(
        "the removed queue is gone from the catalog listing",
        listed.status == 200
            && page.as_ref().is_ok_and(|page| {
                page.queues
                    .iter()
                    .all(|entry| entry.queue_id != deadline_queue.queue_id)
                    && page
                        .queues
                        .iter()
                        .any(|entry| entry.queue_id == queue.queue_id)
            }),
        &listed,
    );
    Ok(())
}

/// Posts one already-encoded work envelope with worker authority
async fn post_work(
    deployment: &Deployment,
    worker_token: &str,
    envelope: String,
) -> Result<RawResponse, SmokeError> {
    deployment
        .raw
        .post("/v1/work", Bearer::Token(worker_token), envelope)
        .await
}

/// Posts one typed action with operator authority
async fn operator_action(
    deployment: &Deployment,
    action: WorkAction,
) -> Result<RawResponse, SmokeError> {
    deployment
        .raw
        .post_json(
            "/v1/work",
            Bearer::Token(&deployment.operator),
            &WorkProtocolRequest::new(action),
        )
        .await
}

async fn create_queue(
    deployment: &Deployment,
    initialization: &ExternalQueueInitializationRequest,
) -> Result<RawResponse, SmokeError> {
    deployment
        .raw
        .post_json(
            "/v1/queues",
            Bearer::Token(&deployment.admin),
            initialization,
        )
        .await
}

async fn operator_status(
    deployment: &Deployment,
    queue_id: &WorkQueueId,
) -> Result<OperatorStatus, SmokeError> {
    deployment
        .raw
        .get(
            &format!("/v1/status?queue_id={queue_id}"),
            Bearer::Token(&deployment.operator),
        )
        .await?
        .typed()
}

async fn worker_log_page(
    deployment: &Deployment,
    queue: &Queue,
    after_sequence: u64,
    limit: u16,
) -> Result<WorkerLogPage, SmokeError> {
    let response = operator_action(
        deployment,
        WorkAction::WorkerLogs(WorkerLogsRequest {
            queue_id: queue.queue_id.clone(),
            worker_id: queue.worker_id.clone(),
            after_sequence,
            limit,
        }),
    )
    .await?;
    match response.typed::<WorkProtocolResponse>()?.result {
        WorkResult::WorkerLogs(page) => Ok(page),
        other => Err(SmokeError::Aborted(format!(
            "worker_logs returned {other:?} instead of a log page"
        ))),
    }
}

fn claim_request(queue: &Queue, mutation_id: &MutationId) -> ClaimWorkRequest {
    ClaimWorkRequest {
        queue_id: queue.queue_id.clone(),
        worker_id: queue.worker_id.clone(),
        mutation_id: mutation_id.clone(),
    }
}

/// Builds a completion envelope by hand so its exact result bytes are preserved
///
/// The typed request re-encodes a result body into compact JSON, which would
/// hide whether the deployment stores and returns the caller's exact bytes.
fn complete_envelope(
    lease: &ActiveLeaseIdentity,
    mutation_id: &MutationId,
    result: &str,
) -> Result<String, SmokeError> {
    let lease = serde_json::to_string(lease).map_err(SmokeError::Encode)?;
    let digest = WorkPayloadDigest::digest(result);
    Ok(format!(
        r#"{{"version":3,"action":"complete","payload":{{"lease":{lease},"mutation_id":"{mutation_id}","result_digest":"{digest}","result":{result}}}}}"#
    ))
}

fn telemetry_sample() -> WorkerTelemetrySample {
    WorkerTelemetrySample {
        gpu_name: Some("cloudlease Smoke GPU".to_owned()),
        gpu_utilization_percent: Some(42),
        gpu_temperature_celsius: Some(55),
        gpu_memory_used_mib: Some(2_048),
        gpu_memory_total_mib: Some(24_576),
        provider_instance_id: Some("smoke-instance-1".to_owned()),
        observed_at_unix_seconds: unix_now(),
    }
}

fn log_chunks(first_sequence: u64, count: u64) -> Vec<WorkerLogChunk> {
    let observed_at_unix_seconds = unix_now();
    (0..count)
        .map(|offset| {
            let sequence = first_sequence + offset;
            WorkerLogChunk {
                sequence,
                stream: WorkerLogStream::Stdout,
                observed_at_unix_seconds,
                text: format!("smoke log line {sequence}"),
            }
        })
        .collect()
}

/// Builds a JSON object of exactly `bytes` bytes
fn padded_body(bytes: usize) -> String {
    const ENVELOPE: &str = r#"{"pad":""}"#;
    format!(
        r#"{{"pad":"{pad}"}}"#,
        pad = "a".repeat(bytes - ENVELOPE.len())
    )
}

/// Sleeps until an alarm-bound deadline, reporting the remaining wait
async fn wait_until(deadline: Instant, checks: &Checks, reason: &str) {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return;
    }
    checks.note(format!(
        "waiting {seconds:.1}s for the {reason}",
        seconds = remaining.as_secs_f64()
    ));
    tokio::time::sleep(remaining).await;
}

/// Renders a typed client outcome for a failed check line
fn describe<T: std::fmt::Debug>(outcome: &Result<T, WorkClientError>) -> String {
    match outcome {
        Ok(value) => format!("{value:?}"),
        Err(error) => error.to_string(),
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}
