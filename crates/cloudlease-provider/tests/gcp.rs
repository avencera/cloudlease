//! The GCP Compute Engine adapter against a stateful fake Compute Engine and OAuth2 token
//! endpoint, with an RSA key generated for the test run

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    convert::Infallible,
    future::Future,
    num::NonZeroU8,
    rc::Rc,
    sync::OnceLock,
    task::{Context, Poll, Waker},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use cloudlease_core::{
    ids::{Generation, OwnerId, ResourceId, TagPrefix},
    tags::{Ceiling, CeilingTag, OwnerTags, TagMatch, TagScheme, UnrecognizedReason},
    time::UnixMillis,
};
use cloudlease_provider::{
    error::{ProviderError, ProviderErrorCode},
    gcp::{
        Gcp, GcpAccelerator, GcpAcceleratorType, GcpBootDisk, GcpClient, GcpClientOptions,
        GcpDiskType, GcpFlexQueue, GcpHyperdiskPerformance, GcpImageRef, GcpInstanceRef,
        GcpInstanceSpec, GcpInstanceStatus, GcpKind, GcpMachineType, GcpNetworkConfig,
        GcpNetworkName, GcpProjectId, GcpProvisioningModel, GcpServiceAccountEmail,
        GcpServiceAccountKey, GcpStartupScript, GcpZone, GcpZones,
    },
    http::{
        HttpMethod, HttpRequest, HttpResponse, HttpTransport, LocalFuture, Runtime, TransportError,
    },
    provider::{CloudProvider, Presence},
};
use rsa::{
    PrivateKey,
    pkcs1v15::{Signature, VerifyingKey},
    pkcs8::{EncodePrivateKey, LineEnding},
    rand_core::{TryCryptoRng, TryRng},
    sha2::Sha256,
    signature::Verifier,
};
use serde_json::{Value, json};
use sha2::Digest;

const PROJECT: &str = "cl-test-project";
const ACCOUNT: &str = "cloudlease@cl-test-project.iam.gserviceaccount.com";
const API: &str = "https://compute.fake.test/";
const TOKEN_ENDPOINT: &str = "https://oauth2.fake.test/token";
// Fri, 15 Jan 2027 08:00:00 GMT
const START: u64 = 1_800_000_000_000;
const PAGE_CAP: usize = 2;

/// A deterministic test-only RNG, so the generated key is the same every run and no real
/// credential is ever involved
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

struct TestKey {
    pem: String,
    verifier: VerifyingKey<Sha256>,
}

fn test_key() -> &'static TestKey {
    static KEY: OnceLock<TestKey> = OnceLock::new();
    KEY.get_or_init(|| {
        let key = PrivateKey::new(&mut TestRng(7), 2048).unwrap();
        let pem = key.to_pkcs8_pem(LineEnding::LF).unwrap().to_string();
        TestKey {
            verifier: VerifyingKey::<Sha256>::new(key.as_public_key().clone()),
            pem,
        }
    })
}

fn key_json(project: &str, email: &str) -> String {
    json!({
        "type": "service_account",
        "project_id": project,
        "private_key_id": "0123456789abcdef",
        "private_key": test_key().pem,
        "client_email": email,
        "client_id": "100000000000000000001",
        "auth_uri": "https://accounts.google.com/o/oauth2/auth",
        "token_uri": "https://oauth2.googleapis.com/token",
    })
    .to_string()
}

fn key() -> GcpServiceAccountKey {
    GcpServiceAccountKey::from_json(&key_json(PROJECT, ACCOUNT)).unwrap()
}

#[derive(Clone, Debug)]
enum Zone {
    Create,
    CreateAfterPolls(u32),
    Http(u16, &'static str),
    OperationError(&'static str),
    OperationErrorAfterPolls(u32, &'static str),
    Queued,
}

struct FakeInstance {
    labels: BTreeMap<String, String>,
    status: String,
    machine_type: String,
    provisioning: String,
}

struct FakeOperation {
    zone: String,
    name: String,
    polls_left: u32,
    // created when the operation finishes, or an error code
    outcome: Result<Option<FakeInstance>, String>,
    done: bool,
}

#[derive(Default)]
struct FakeApi {
    instances: BTreeMap<(String, String), FakeInstance>,
    operations: BTreeMap<String, FakeOperation>,
    request_ids: BTreeMap<String, String>,
    zones: BTreeMap<String, Zone>,
    log: Vec<String>,
    inserts: Vec<(String, Value)>,
    tokens: Vec<String>,
    revoked: Vec<String>,
    claims: Vec<Value>,
    token_failures: Vec<(u16, Value)>,
    failures: BTreeMap<String, Vec<(u16, Value)>>,
    unreachables: Vec<String>,
    unreachable_scope: Option<String>,
    top_warning: Option<Value>,
}

impl FakeApi {
    fn handle(&mut self, request: &HttpRequest, now: u64) -> HttpResponse {
        if request.url.host_str() == Some("oauth2.fake.test") {
            return self.token(request, now);
        }

        let path = request.url.path().trim_start_matches('/').to_owned();
        let key = format!("{} {path}", request.method.as_str());
        self.log.push(match request.url.query() {
            Some(query) => format!("{key}?{query}"),
            None => key.clone(),
        });
        let bearer = request
            .headers
            .iter()
            .find(|(name, _)| name == "authorization")
            .map(|(_, value)| value.trim_start_matches("Bearer ").to_owned())
            .unwrap_or_default();
        if !self.tokens.contains(&bearer) || self.revoked.contains(&bearer) {
            return error(401, "authError", "Invalid Credentials");
        }
        if let Some((status, body)) = self
            .failures
            .get_mut(&key)
            .and_then(|queue| (!queue.is_empty()).then(|| queue.remove(0)))
        {
            return respond(status, body);
        }

        // every call must stay inside the pinned project
        let rest = path
            .strip_prefix(&format!("compute/v1/projects/{PROJECT}/"))
            .unwrap_or_else(|| panic!("{path} left the pinned project"));
        let segments: Vec<&str> = rest.split('/').collect();
        match (request.method, segments.as_slice()) {
            (HttpMethod::Post, ["zones", zone, "instances"]) => self.insert(request, zone),
            (HttpMethod::Get, ["zones", zone, "operations", name]) => self.poll(zone, name),
            (HttpMethod::Get, ["zones", zone, "instances", name]) => {
                match self
                    .instances
                    .get(&((*zone).to_owned(), (*name).to_owned()))
                {
                    Some(instance) => respond(200, instance_json(zone, name, instance)),
                    None => not_found(),
                }
            }
            (HttpMethod::Delete, ["zones", zone, "instances", name]) => {
                match self
                    .instances
                    .remove(&((*zone).to_owned(), (*name).to_owned()))
                {
                    Some(_) => respond(
                        200,
                        json!({ "name": "operation-delete", "status": "RUNNING" }),
                    ),
                    None => not_found(),
                }
            }
            (HttpMethod::Get, ["aggregated", "instances"]) => self.aggregated(request),
            _ => not_found(),
        }
    }

    fn token(&mut self, request: &HttpRequest, now: u64) -> HttpResponse {
        assert_eq!(request.url.as_str(), TOKEN_ENDPOINT);
        if !self.token_failures.is_empty() {
            let (status, body) = self.token_failures.remove(0);
            return respond(status, body);
        }
        let form: BTreeMap<String, String> =
            url::form_urlencoded::parse(request.body.as_deref().unwrap())
                .into_owned()
                .collect();
        assert_eq!(
            form["grant_type"],
            "urn:ietf:params:oauth:grant-type:jwt-bearer"
        );
        let parts: Vec<&str> = form["assertion"].split('.').collect();
        let [header, claims, signature] = parts.as_slice() else {
            panic!("the assertion is not a JWT");
        };
        let signature =
            Signature::try_from(URL_SAFE_NO_PAD.decode(signature).unwrap().as_slice()).unwrap();
        test_key()
            .verifier
            .verify(format!("{header}.{claims}").as_bytes(), &signature)
            .expect("the assertion is signed with the service account key");
        let header: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).unwrap()).unwrap();
        assert_eq!(
            header,
            json!({ "alg": "RS256", "typ": "JWT", "kid": "0123456789abcdef" })
        );
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap();
        assert_eq!(claims["iss"], ACCOUNT);
        assert_eq!(claims["aud"], TOKEN_ENDPOINT);
        assert_eq!(claims["scope"], "https://www.googleapis.com/auth/compute");
        assert_eq!(claims["iat"], now / 1_000);
        assert_eq!(claims["exp"], now / 1_000 + 3_600);
        self.claims.push(claims);

        let token = format!("ya29.token-{}", self.tokens.len() + 1);
        self.tokens.push(token.clone());
        respond(
            200,
            json!({ "access_token": token, "expires_in": 3_599, "token_type": "Bearer" }),
        )
    }

    fn insert(&mut self, request: &HttpRequest, zone: &str) -> HttpResponse {
        let request_id = request
            .url
            .query_pairs()
            .find(|(key, _)| key == "requestId")
            .map(|(_, value)| value.into_owned())
            .expect("every insert carries a requestId");
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        self.inserts.push((zone.to_owned(), body.clone()));
        if let Some(name) = self.request_ids.get(&request_id) {
            return respond(200, self.operation_json(name));
        }

        let behavior = self.zones.get(zone).cloned().unwrap_or(Zone::Create);
        if let Zone::Http(status, reason) = behavior {
            return error(status, reason, "the zone refused the request");
        }
        let name = body["name"].as_str().unwrap().to_owned();
        if self
            .instances
            .contains_key(&(zone.to_owned(), name.clone()))
        {
            return error(409, "alreadyExists", "The resource already exists");
        }

        let labels: BTreeMap<String, String> =
            serde_json::from_value(body["labels"].clone()).unwrap();
        let instance = |status: &str| FakeInstance {
            labels: labels.clone(),
            status: status.to_owned(),
            machine_type: body["machineType"].as_str().unwrap().to_owned(),
            provisioning: body["scheduling"]["provisioningModel"]
                .as_str()
                .unwrap()
                .to_owned(),
        };
        let (polls_left, outcome) = match behavior {
            Zone::Create => (0, Ok(Some(instance("RUNNING")))),
            Zone::CreateAfterPolls(polls) => (polls, Ok(Some(instance("RUNNING")))),
            Zone::OperationError(code) => (1, Err(code.to_owned())),
            Zone::OperationErrorAfterPolls(polls, code) => (polls, Err(code.to_owned())),
            Zone::Queued => {
                self.instances
                    .insert((zone.to_owned(), name.clone()), instance("PENDING"));
                (u32::MAX, Ok(None))
            }
            Zone::Http(..) => unreachable!(),
        };
        let operation = format!("operation-{}-{zone}", self.operations.len() + 1);
        self.request_ids.insert(request_id, operation.clone());
        self.operations.insert(
            operation.clone(),
            FakeOperation {
                zone: zone.to_owned(),
                name,
                polls_left,
                outcome,
                done: false,
            },
        );
        self.advance(&operation, false);

        respond(200, self.operation_json(&operation))
    }

    fn poll(&mut self, zone: &str, name: &str) -> HttpResponse {
        match self.operations.get(name) {
            Some(operation) if operation.zone == zone => {
                self.advance(name, true);
                respond(200, self.operation_json(name))
            }
            _ => not_found(),
        }
    }

    fn advance(&mut self, name: &str, polled: bool) {
        let operation = self.operations.get_mut(name).unwrap();
        if operation.done {
            return;
        }
        if polled && operation.polls_left != u32::MAX {
            operation.polls_left = operation.polls_left.saturating_sub(1);
        }
        if operation.polls_left > 0 {
            return;
        }
        operation.done = true;
        if let Ok(Some(_)) = &operation.outcome {
            let Ok(Some(instance)) = std::mem::replace(&mut operation.outcome, Ok(None)) else {
                unreachable!();
            };
            self.instances
                .insert((operation.zone.clone(), operation.name.clone()), instance);
        }
    }

    fn operation_json(&self, name: &str) -> Value {
        let operation = &self.operations[name];
        let mut body = json!({
            "kind": "compute#operation",
            "name": name,
            "zone": format!("https://www.googleapis.com/compute/v1/projects/{PROJECT}/zones/{}", operation.zone),
            "operationType": "insert",
            "status": if operation.done { "DONE" } else { "RUNNING" },
        });
        if let (true, Err(code)) = (operation.done, &operation.outcome) {
            body["error"] = json!({ "errors": [{ "code": code, "message": format!("{code} in {}", operation.zone) }] });
            body["httpErrorStatusCode"] = json!(if code == "QUOTA_EXCEEDED" { 403 } else { 503 });
        }
        body
    }

    fn aggregated(&self, request: &HttpRequest) -> HttpResponse {
        let query = |name: &str| {
            request
                .url
                .query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        assert_eq!(query("returnPartialSuccess").as_deref(), Some("true"));
        let start: usize = query("pageToken").map_or(0, |token| token.parse().unwrap());
        let all: Vec<_> = self.instances.iter().collect();
        let page = &all[start.min(all.len())..(start + PAGE_CAP).min(all.len())];
        let mut items = serde_json::Map::new();
        for ((zone, name), instance) in page {
            items
                .entry(format!("zones/{zone}"))
                .or_insert_with(|| json!({ "instances": [] }))["instances"]
                .as_array_mut()
                .unwrap()
                .push(instance_json(zone, name, instance));
        }
        items.insert(
            "zones/europe-west4-c".to_owned(),
            json!({ "warning": { "code": "NO_RESULTS_ON_PAGE", "message": "none" } }),
        );
        if let Some(scope) = &self.unreachable_scope {
            items.insert(
                scope.clone(),
                json!({ "warning": { "code": "UNREACHABLE", "message": "down" } }),
            );
        }
        let mut body = json!({ "kind": "compute#instanceAggregatedList", "items": items });
        if start + PAGE_CAP < all.len() {
            body["nextPageToken"] = json!((start + PAGE_CAP).to_string());
        }
        if !self.unreachables.is_empty() {
            body["unreachables"] = json!(self.unreachables);
        }
        if let Some(warning) = &self.top_warning {
            body["warning"] = warning.clone();
        }

        respond(200, body)
    }
}

fn instance_json(zone: &str, name: &str, instance: &FakeInstance) -> Value {
    json!({
        "kind": "compute#instance",
        "name": name,
        "zone": format!("https://www.googleapis.com/compute/v1/projects/{PROJECT}/zones/{zone}"),
        "status": instance.status,
        "machineType": format!("https://www.googleapis.com/compute/v1/projects/{PROJECT}/{}", instance.machine_type),
        "labels": instance.labels,
        "scheduling": { "provisioningModel": instance.provisioning },
    })
}

fn error(status: u16, reason: &str, message: &str) -> HttpResponse {
    respond(
        status,
        json!({ "error": { "code": status, "message": message, "errors": [
            { "domain": "global", "reason": reason, "message": message },
        ] } }),
    )
}

fn not_found() -> HttpResponse {
    error(404, "notFound", "The resource was not found")
}

fn respond(status: u16, body: Value) -> HttpResponse {
    HttpResponse {
        status,
        headers: Vec::new(),
        body: serde_json::to_vec(&body).unwrap(),
    }
}

#[derive(Clone)]
struct FakeTransport {
    api: Rc<RefCell<FakeApi>>,
    now: Rc<Cell<u64>>,
}

impl HttpTransport for FakeTransport {
    fn send(&self, request: HttpRequest) -> LocalFuture<'_, Result<HttpResponse, TransportError>> {
        let response = self.api.borrow_mut().handle(&request, self.now.get());
        Box::pin(async move { Ok(response) })
    }
}

#[derive(Clone)]
struct FakeRuntime {
    now: Rc<Cell<u64>>,
}

impl Runtime for FakeRuntime {
    fn now_millis(&self) -> u64 {
        self.now.get()
    }

    fn sleep(&self, duration: Duration) -> LocalFuture<'_, ()> {
        self.now
            .set(self.now.get() + u64::try_from(duration.as_millis()).unwrap());
        Box::pin(async {})
    }

    fn random_u64(&self) -> u64 {
        0
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut context = Context::from_waker(Waker::noop());
    let mut future = std::pin::pin!(future);
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

struct Harness {
    api: Rc<RefCell<FakeApi>>,
    now: Rc<Cell<u64>>,
    provider: Gcp<FakeTransport, FakeRuntime>,
}

impl Harness {
    fn log(&self, prefix: &str) -> Vec<String> {
        self.api
            .borrow()
            .log
            .iter()
            .filter(|entry| entry.starts_with(prefix))
            .cloned()
            .collect()
    }

    fn zone(&self, zone: &str, behavior: Zone) {
        self.api
            .borrow_mut()
            .zones
            .insert(zone.to_owned(), behavior);
    }

    fn last_insert(&self) -> Value {
        self.api.borrow().inserts.last().unwrap().1.clone()
    }

    fn put(&self, zone: &str, name: &str, status: &str, labels: &[(&str, &str)]) {
        self.api.borrow_mut().instances.insert(
            (zone.to_owned(), name.to_owned()),
            FakeInstance {
                labels: labels
                    .iter()
                    .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                    .collect(),
                status: status.to_owned(),
                machine_type: format!("zones/{zone}/machineTypes/n2-standard-2"),
                provisioning: "SPOT".to_owned(),
            },
        );
    }

    fn create(
        &self,
        owner: &OwnerTags,
        spec: &GcpInstanceSpec,
    ) -> Result<ResourceId, ProviderError> {
        block_on(self.provider.create(owner, spec))
    }
}

fn harness() -> Harness {
    let api = Rc::new(RefCell::new(FakeApi::default()));
    let now = Rc::new(Cell::new(START));
    let options = GcpClientOptions::new(key(), GcpProjectId::parse(PROJECT).unwrap(), None)
        .unwrap()
        .with_base_url(url::Url::parse(API).unwrap())
        .unwrap()
        .with_token_endpoint(TOKEN_ENDPOINT)
        .unwrap();
    let transport = FakeTransport {
        api: Rc::clone(&api),
        now: Rc::clone(&now),
    };
    let client = GcpClient::new(
        options,
        transport,
        FakeRuntime {
            now: Rc::clone(&now),
        },
    );
    let scheme = TagScheme::new(TagPrefix::parse("cl").unwrap());

    Harness {
        api,
        now,
        provider: Gcp::new(client, scheme),
    }
}

fn owner(name: &str, generation: u64, ceiling_secs_from_start: Option<u64>) -> OwnerTags {
    OwnerTags {
        owner: OwnerId::parse(name).unwrap(),
        generation: Generation::new(generation).unwrap(),
        ceiling: ceiling_secs_from_start.map(|seconds| {
            Ceiling::at_or_before(UnixMillis::new(START + seconds * 1_000).unwrap())
        }),
    }
}

fn zones(names: &[&str]) -> GcpZones {
    GcpZones::new(
        names
            .iter()
            .map(|zone| GcpZone::parse(*zone).unwrap())
            .collect(),
    )
    .unwrap()
}

fn spec(provisioning: GcpProvisioningModel) -> GcpInstanceSpec {
    GcpInstanceSpec {
        zones: zones(&["us-central1-a"]),
        machine_type: GcpMachineType::parse("n2-standard-8").unwrap(),
        provisioning,
        source_image: GcpImageRef::parse(
            "projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64",
        )
        .unwrap(),
        boot_disk: GcpBootDisk::new(100, GcpDiskType::PdBalanced).unwrap(),
        local_ssd_count: 0,
        accelerators: Vec::new(),
        network: GcpNetworkConfig {
            network: GcpNetworkName::parse("default").unwrap(),
            subnetwork: None,
            assign_public_ip: true,
            gvnic: false,
        },
        vm_service_account: None,
        startup_script: GcpStartupScript::parse("#!/bin/sh\necho hi\n").unwrap(),
    }
}

fn expected_labels(owner: &str, generation: u64, until: Option<u64>) -> Value {
    let mut labels = json!({
        "cl-managed": "true",
        "cl-owner": owner,
        "cl-gen": generation.to_string(),
        "cl-kind": "instance",
    });
    if let Some(until) = until {
        labels["cl-until"] = json!(until.to_string());
    }
    labels
}

fn flex(queue_secs: u64) -> GcpProvisioningModel {
    GcpProvisioningModel::FlexStart(GcpFlexQueue::new(Duration::from_secs(queue_secs)).unwrap())
}

#[test]
fn tokens_come_from_a_signed_assertion_and_are_cached_until_the_refresh_margin() {
    let harness = harness();
    let id = ResourceId::parse("us-central1-a__cl-0000000000000000").unwrap();

    for _ in 0..3 {
        assert_eq!(
            block_on(harness.provider.presence(GcpKind::Instance, &id)).unwrap(),
            Presence::Absent
        );
    }
    assert_eq!(harness.api.borrow().tokens.len(), 1);

    // a token that expires in 3599 seconds is replaced five minutes early
    harness.now.set(START + (3_599 - 300 - 1) * 1_000);
    block_on(harness.provider.presence(GcpKind::Instance, &id)).unwrap();
    assert_eq!(harness.api.borrow().tokens.len(), 1);
    harness.now.set(START + (3_599 - 300) * 1_000);
    block_on(harness.provider.presence(GcpKind::Instance, &id)).unwrap();
    assert_eq!(harness.api.borrow().tokens.len(), 2);
    assert_eq!(
        harness.api.borrow().claims[1]["iat"],
        json!((START / 1_000) + 3_599 - 300)
    );

    // a revoked token is dropped and the request resent once with a new one
    let current = harness.api.borrow().tokens.last().unwrap().clone();
    harness.api.borrow_mut().revoked.push(current);
    block_on(harness.provider.presence(GcpKind::Instance, &id)).unwrap();
    assert_eq!(harness.api.borrow().tokens.len(), 3);
}

#[test]
fn a_refused_grant_stops_before_any_compute_call() {
    let harness = harness();
    harness.api.borrow_mut().token_failures.push((
        400,
        json!({ "error": "invalid_grant", "error_description": "Invalid JWT Signature." }),
    ));

    let error = harness
        .create(
            &owner("job_1", 1, Some(3_600)),
            &spec(GcpProvisioningModel::Spot),
        )
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::PermissionDenied);
    assert!(
        error.message().contains("invalid_grant"),
        "{}",
        error.message()
    );
    assert!(harness.log("").is_empty());
}

#[test]
fn keys_are_pinned_to_one_project_and_account() {
    let project = GcpProjectId::parse(PROJECT).unwrap();
    let account = GcpServiceAccountEmail::parse(ACCOUNT).unwrap();

    let options = GcpClientOptions::new(key(), project.clone(), Some(&account)).unwrap();
    assert_eq!(options.project(), &project);
    assert_eq!(options.service_account_email(), &account);

    let other_project = GcpServiceAccountKey::from_json(&key_json(
        "other-project-1",
        "cloudlease@other-project-1.iam.gserviceaccount.com",
    ))
    .unwrap();
    let error = GcpClientOptions::new(other_project, project.clone(), None).unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Validation);
    assert!(
        error.message().contains("not the pinned project"),
        "{}",
        error.message()
    );

    let other_account =
        GcpServiceAccountEmail::parse("someone-else@cl-test-project.iam.gserviceaccount.com")
            .unwrap();
    let error = GcpClientOptions::new(key(), project, Some(&other_account)).unwrap_err();
    assert!(
        error.message().contains("not the pinned account"),
        "{}",
        error.message()
    );

    let harness = harness();
    assert_eq!(harness.provider.project().as_str(), PROJECT);
    assert_eq!(harness.provider.service_account_email().as_str(), ACCOUNT);
}

#[test]
fn malformed_keys_are_refused_without_echoing_them() {
    let valid: Value = serde_json::from_str(&key_json(PROJECT, ACCOUNT)).unwrap();
    let with = |field: &str, value: Value| {
        let mut key = valid.clone();
        key[field] = value;
        key.to_string()
    };
    let without = |field: &str| {
        let mut key = valid.clone();
        key.as_object_mut().unwrap().remove(field);
        key.to_string()
    };
    let cases = [
        "not json".to_owned(),
        with("type", json!("authorized_user")),
        without("private_key"),
        without("project_id"),
        without("client_email"),
        with(
            "private_key",
            json!("-----BEGIN PRIVATE KEY-----\nnope\n-----END PRIVATE KEY-----\n"),
        ),
        with("token_uri", json!("http://oauth2.googleapis.com/token")),
        with("project_id", json!("Bad_Project")),
        with(
            "client_email",
            json!("cloudlease@other-project-1.iam.gserviceaccount.com"),
        ),
        with(
            "client_email",
            json!("123-compute@developer.gserviceaccount.com"),
        ),
        with("private_key_id", json!("../../etc")),
    ];
    for case in cases {
        let error = GcpServiceAccountKey::from_json(&case).unwrap_err();
        assert_eq!(error.code, ProviderErrorCode::Validation, "{case}");
        assert!(
            !error.message().contains("PRIVATE KEY"),
            "{}",
            error.message()
        );
    }

    let key = key();
    let debug = format!("{key:?}");
    assert!(debug.contains(ACCOUNT));
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains("PRIVATE KEY"));
    assert!(!debug.contains(&test_key().pem[40..80]));
}

#[test]
fn a_spot_create_sends_a_pinned_self_deleting_spot_vm() {
    let harness = harness();
    let owner = owner("job_1", 7, Some(3_600));

    let id = harness
        .create(&owner, &spec(GcpProvisioningModel::Spot))
        .unwrap();
    let name = harness
        .provider
        .instance_name(&owner.owner, owner.generation)
        .unwrap();
    assert_eq!(id.as_str(), format!("us-central1-a__{}", name.as_str()));
    assert_eq!(name.as_str().len(), "cl-".len() + 16);

    let request_id = harness
        .provider
        .request_id(&owner, &GcpZone::parse("us-central1-a").unwrap())
        .unwrap();
    assert_eq!(
        harness.log("POST"),
        vec![format!(
            "POST compute/v1/projects/{PROJECT}/zones/us-central1-a/instances?requestId={}",
            request_id.as_str()
        )]
    );
    assert_eq!(request_id.as_str().chars().nth(14), Some('8'));

    let body = harness.last_insert();
    let until = START / 1_000 + 3_600;
    assert_eq!(
        body,
        json!({
            "name": name.as_str(),
            "machineType": "zones/us-central1-a/machineTypes/n2-standard-8",
            "labels": expected_labels("job_1", 7, Some(until)),
            "disks": [{
                "boot": true,
                "autoDelete": true,
                "type": "PERSISTENT",
                "initializeParams": {
                    "sourceImage": "projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64",
                    "diskSizeGb": "100",
                    "diskType": "zones/us-central1-a/diskTypes/pd-balanced",
                    "labels": expected_labels("job_1", 7, Some(until)),
                },
            }],
            "networkInterfaces": [{
                "network": format!("projects/{PROJECT}/global/networks/default"),
                "accessConfigs": [{ "type": "ONE_TO_ONE_NAT", "name": "External NAT" }],
            }],
            "serviceAccounts": [],
            "metadata": { "items": [
                { "key": "startup-script", "value": "#!/bin/sh\necho hi\n" },
                { "key": "enable-oslogin", "value": "FALSE" },
                { "key": "block-project-ssh-keys", "value": "TRUE" },
            ] },
            "scheduling": {
                "provisioningModel": "SPOT",
                "automaticRestart": false,
                "onHostMaintenance": "TERMINATE",
                "instanceTerminationAction": "DELETE",
                "maxRunDuration": { "seconds": "3600" },
            },
        })
    );

    // the same owner and generation always names the same instance and insert
    assert_eq!(
        harness
            .provider
            .instance_name(&owner.owner, owner.generation)
            .unwrap(),
        name
    );
    assert_ne!(
        harness
            .provider
            .instance_name(&owner.owner, Generation::new(8).unwrap())
            .unwrap(),
        name
    );
}

#[test]
fn run_durations_follow_the_ceiling_within_each_models_bounds() {
    let harness = harness();
    let scheduling = |harness: &Harness| harness.last_insert()["scheduling"].clone();

    // a Spot VM without a ceiling is still deleted, not stopped, when reclaimed
    harness
        .create(&owner("job_1", 1, None), &spec(GcpProvisioningModel::Spot))
        .unwrap();
    assert_eq!(
        scheduling(&harness),
        json!({
            "provisioningModel": "SPOT",
            "automaticRestart": false,
            "onHostMaintenance": "TERMINATE",
            "instanceTerminationAction": "DELETE",
        })
    );

    harness
        .create(
            &owner("job_2", 1, None),
            &spec(GcpProvisioningModel::OnDemand),
        )
        .unwrap();
    assert_eq!(
        scheduling(&harness),
        json!({
            "provisioningModel": "STANDARD",
            "automaticRestart": false,
            "onHostMaintenance": "TERMINATE",
        })
    );

    harness
        .create(
            &owner("job_3", 1, Some(7_200)),
            &spec(GcpProvisioningModel::OnDemand),
        )
        .unwrap();
    assert_eq!(
        scheduling(&harness)["maxRunDuration"],
        json!({ "seconds": "7200" })
    );
    assert_eq!(scheduling(&harness)["instanceTerminationAction"], "DELETE");

    // a ceiling further out than the model allows is cut to the model's maximum
    harness
        .create(
            &owner("job_4", 1, Some(200 * 86_400)),
            &spec(GcpProvisioningModel::Spot),
        )
        .unwrap();
    assert_eq!(
        scheduling(&harness)["maxRunDuration"],
        json!({ "seconds": (120 * 86_400).to_string() })
    );

    let inserts = harness.api.borrow().inserts.len();
    let error = harness
        .create(
            &owner("job_5", 1, Some(20)),
            &spec(GcpProvisioningModel::Spot),
        )
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Validation);
    assert_eq!(harness.api.borrow().inserts.len(), inserts);
}

#[test]
fn flex_start_needs_a_ceiling_of_ten_minutes_to_seven_days() {
    let harness = harness();

    harness
        .create(&owner("job_1", 1, Some(3_600)), &spec(flex(0)))
        .unwrap();
    let body = harness.last_insert();
    assert_eq!(
        body["scheduling"],
        json!({
            "provisioningModel": "FLEX_START",
            "automaticRestart": false,
            "onHostMaintenance": "TERMINATE",
            "instanceTerminationAction": "DELETE",
            "maxRunDuration": { "seconds": "3600" },
        })
    );
    assert_eq!(
        body["reservationAffinity"],
        json!({ "consumeReservationType": "NO_RESERVATION" })
    );
    // an immediate request still names its zero wait, which Compute Engine requires
    assert_eq!(
        body["params"],
        json!({ "requestValidForDuration": { "seconds": "0" } })
    );

    harness
        .create(&owner("job_2", 1, Some(30 * 86_400)), &spec(flex(0)))
        .unwrap();
    assert_eq!(
        harness.last_insert()["scheduling"]["maxRunDuration"],
        json!({ "seconds": "604800" })
    );

    let inserts = harness.api.borrow().inserts.len();
    for (name, ceiling) in [("job_3", None), ("job_4", Some(599)), ("job_5", Some(0))] {
        let error = harness
            .create(&owner(name, 1, ceiling), &spec(flex(0)))
            .unwrap_err();
        assert_eq!(error.code, ProviderErrorCode::Validation, "{name}");
    }
    assert_eq!(harness.api.borrow().inserts.len(), inserts);
    harness
        .create(&owner("job_6", 1, Some(600)), &spec(flex(0)))
        .unwrap();

    // a queue window that leaves less than the minimum run before the ceiling is refused
    let error = harness
        .create(&owner("job_7", 1, Some(3_600 + 599)), &spec(flex(3_600)))
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Validation);
    assert!(
        error.message().contains("queue window"),
        "{}",
        error.message()
    );
    harness
        .create(&owner("job_8", 1, Some(3_600 + 600)), &spec(flex(3_600)))
        .unwrap();
    assert_eq!(
        harness.last_insert()["scheduling"]["maxRunDuration"],
        json!({ "seconds": "600" })
    );
}

#[test]
fn a_queued_flex_start_create_returns_its_waiting_instance() {
    let harness = harness();
    harness.zone("us-central1-a", Zone::Queued);

    let id = harness
        .create(&owner("job_1", 1, Some(86_400)), &spec(flex(3_600)))
        .unwrap();
    assert_eq!(
        harness.last_insert()["params"],
        json!({ "requestValidForDuration": { "seconds": "3600" } })
    );
    // the run timer starts only when the VM runs, so the queue window comes off the ceiling
    assert_eq!(
        harness.last_insert()["scheduling"]["maxRunDuration"],
        json!({ "seconds": "82800" })
    );
    // the create polled for its settle time, not the queue window
    let spent = harness.now.get() - START;
    assert!((20_000..=22_000).contains(&spent), "{spent}");

    let instance = block_on(harness.provider.describe_instance(&id))
        .unwrap()
        .unwrap();
    assert_eq!(instance.status, GcpInstanceStatus::Pending);
    assert!(instance.is_live());
    assert_eq!(instance.provisioning_model.as_deref(), Some("FLEX_START"));
    assert_eq!(instance.machine_type, "n2-standard-8");
    assert_eq!(instance.reference.zone.as_str(), "us-central1-a");
    assert!(matches!(instance.tags, TagMatch::Managed(ref tags) if tags.owner.as_str() == "job_1"));
}

#[test]
fn gpu_hyperdisk_local_ssd_and_vm_account_options_reach_the_body() {
    let harness = harness();
    let mut spec = spec(GcpProvisioningModel::Spot);
    spec.zones = zones(&["europe-west4-b"]);
    spec.machine_type = GcpMachineType::parse("n1-standard-8").unwrap();
    spec.accelerators = vec![GcpAccelerator {
        accelerator_type: GcpAcceleratorType::parse("nvidia-tesla-t4").unwrap(),
        count: NonZeroU8::new(2).unwrap(),
    }];
    spec.boot_disk = GcpBootDisk::new(
        500,
        GcpDiskType::HyperdiskBalanced(GcpHyperdiskPerformance {
            provisioned_iops: Some(6_000),
            provisioned_throughput_mibps: Some(400),
        }),
    )
    .unwrap();
    spec.local_ssd_count = 2;
    spec.network = GcpNetworkConfig {
        network: GcpNetworkName::parse("cloudlease").unwrap(),
        subnetwork: Some(GcpNetworkName::parse("workers").unwrap()),
        assign_public_ip: false,
        gvnic: true,
    };
    spec.vm_service_account = Some(
        GcpServiceAccountEmail::parse("cloudlease-vm@cl-test-project.iam.gserviceaccount.com")
            .unwrap(),
    );

    harness
        .create(&owner("job_1", 1, Some(3_600)), &spec)
        .unwrap();
    let body = harness.last_insert();
    assert_eq!(
        body["guestAccelerators"],
        json!([{ "acceleratorType": "zones/europe-west4-b/acceleratorTypes/nvidia-tesla-t4", "acceleratorCount": 2 }])
    );
    let boot = &body["disks"][0]["initializeParams"];
    assert_eq!(
        boot["diskType"],
        "zones/europe-west4-b/diskTypes/hyperdisk-balanced"
    );
    assert_eq!(boot["provisionedIops"], "6000");
    assert_eq!(boot["provisionedThroughput"], "400");
    assert_eq!(boot["diskSizeGb"], "500");
    let scratch = json!({
        "type": "SCRATCH",
        "autoDelete": true,
        "interface": "NVME",
        "initializeParams": { "diskType": "zones/europe-west4-b/diskTypes/local-ssd" },
    });
    assert_eq!(
        body["disks"].as_array().unwrap()[1..],
        [scratch.clone(), scratch]
    );
    assert_eq!(
        body["networkInterfaces"],
        json!([{
            "network": format!("projects/{PROJECT}/global/networks/cloudlease"),
            "subnetwork": format!("projects/{PROJECT}/regions/europe-west4/subnetworks/workers"),
            "nicType": "GVNIC",
        }])
    );
    assert_eq!(
        body["serviceAccounts"],
        json!([{ "email": "cloudlease-vm@cl-test-project.iam.gserviceaccount.com", "scopes": [] }])
    );

    // a VM account from another project is refused before any call
    let inserts = harness.api.borrow().inserts.len();
    spec.vm_service_account = Some(
        GcpServiceAccountEmail::parse("cloudlease-vm@other-project-1.iam.gserviceaccount.com")
            .unwrap(),
    );
    let error = harness
        .create(&owner("job_2", 1, Some(3_600)), &spec)
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Validation);
    assert!(
        error.message().contains("pinned project"),
        "{}",
        error.message()
    );
    assert_eq!(harness.api.borrow().inserts.len(), inserts);
}

#[test]
fn a_create_falls_back_across_zones_on_http_and_operation_stockouts() {
    let harness = harness();
    harness.zone(
        "us-central1-a",
        Zone::Http(503, "ZONE_RESOURCE_POOL_EXHAUSTED"),
    );
    harness.zone(
        "us-central1-b",
        Zone::OperationError("ZONE_RESOURCE_POOL_EXHAUSTED_WITH_DETAILS"),
    );
    harness.zone("us-central1-c", Zone::CreateAfterPolls(2));
    let mut spec = spec(GcpProvisioningModel::Spot);
    spec.zones = zones(&[
        "us-central1-a",
        "us-central1-b",
        "us-central1-c",
        "us-central1-f",
    ]);
    let owner = owner("job_1", 1, Some(3_600));

    let id = harness.create(&owner, &spec).unwrap();
    assert!(id.as_str().starts_with("us-central1-c__cl-"), "{id}");
    let inserts: Vec<String> = harness
        .api
        .borrow()
        .inserts
        .iter()
        .map(|(zone, _)| zone.clone())
        .collect();
    assert_eq!(inserts, ["us-central1-a", "us-central1-b", "us-central1-c"]);
    let request_ids: Vec<String> = harness
        .log("POST")
        .iter()
        .map(|entry| entry.rsplit_once("requestId=").unwrap().1.to_owned())
        .collect();
    assert_eq!(request_ids.len(), 3);
    assert!(request_ids[0] != request_ids[1] && request_ids[1] != request_ids[2]);
    assert_eq!(harness.log("GET").len(), 3, "{:?}", harness.log("GET"));
    assert_eq!(
        block_on(harness.provider.presence(GcpKind::Instance, &id)).unwrap(),
        Presence::Present
    );
}

#[test]
fn a_stockout_in_every_zone_is_no_capacity_naming_each_zone() {
    let harness = harness();
    harness.zone("us-central1-a", Zone::OperationError("STOCKOUT"));
    harness.zone(
        "us-central1-b",
        Zone::Http(403, "zoneResourcePoolExhausted"),
    );
    let mut spec = spec(flex(0));
    spec.zones = zones(&["us-central1-a", "us-central1-b"]);

    let error = harness
        .create(&owner("job_1", 1, Some(3_600)), &spec)
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::NoCapacity);
    assert!(!error.retryable);
    let message = error.message();
    assert!(message.contains("FLEX_START"), "{message}");
    assert!(
        message.contains("us-central1-a (insert instance failed: STOCKOUT"),
        "{message}"
    );
    assert!(message.contains("us-central1-b"), "{message}");
    assert!(harness.api.borrow().instances.is_empty());
}

#[test]
fn quota_permission_and_validation_failures_stop_without_trying_other_zones() {
    let cases = [
        (
            Zone::Http(403, "quotaExceeded"),
            ProviderErrorCode::QuotaExceeded,
        ),
        (
            Zone::OperationError("QUOTA_EXCEEDED"),
            ProviderErrorCode::QuotaExceeded,
        ),
        (
            Zone::Http(403, "forbidden"),
            ProviderErrorCode::PermissionDenied,
        ),
        (Zone::Http(400, "invalid"), ProviderErrorCode::Validation),
    ];
    for (behavior, code) in cases {
        let harness = harness();
        harness.zone("us-central1-a", behavior.clone());
        let mut spec = spec(GcpProvisioningModel::Spot);
        spec.zones = zones(&["us-central1-a", "us-central1-b"]);

        let error = harness
            .create(&owner("job_1", 1, Some(3_600)), &spec)
            .unwrap_err();
        assert_eq!(error.code, code, "{behavior:?}");
        let zones: Vec<String> = harness
            .api
            .borrow()
            .inserts
            .iter()
            .map(|(zone, _)| zone.clone())
            .collect();
        assert_eq!(zones, ["us-central1-a"], "{behavior:?}");
    }
}

#[test]
fn regional_quota_skips_exhausted_region_and_spills_to_next_region() {
    let attempted_zones = |api: &FakeApi| -> Vec<String> {
        let prefix = format!("POST compute/v1/projects/{PROJECT}/zones/");
        api.log
            .iter()
            .filter_map(|entry| {
                let rest = entry.strip_prefix(&prefix)?;
                let (zone, tail) = rest.split_once('/')?;
                tail.starts_with("instances").then(|| zone.to_owned())
            })
            .collect()
    };

    // HTTP 403 regional quota in us-central1-a skips us-central1-b and succeeds in us-east1-b
    let h1 = harness();
    h1.api.borrow_mut().failures.insert(
        format!("POST compute/v1/projects/{PROJECT}/zones/us-central1-a/instances"),
        vec![(
            403,
            json!({
                "error": {
                    "code": 403,
                    "message": "Quota 'IN_USE_ADDRESSES' exceeded.  Limit: 8.0 in region us-central1.",
                    "errors": [{ "reason": "quotaExceeded" }]
                }
            }),
        )],
    );
    let mut spec = spec(GcpProvisioningModel::Spot);
    spec.zones = zones(&["us-central1-a", "us-central1-b", "us-east1-b"]);

    let id = h1.create(&owner("job_1", 1, Some(3_600)), &spec).unwrap();
    assert!(id.as_str().starts_with("us-east1-b__"), "{}", id.as_str());
    assert_eq!(
        attempted_zones(&h1.api.borrow()),
        ["us-central1-a", "us-east1-b"]
    );

    // operation-level regional quota in us-central1-a also spills to us-east1-b
    let h2 = harness();
    h2.api.borrow_mut().failures.insert(
        format!("POST compute/v1/projects/{PROJECT}/zones/us-central1-a/instances"),
        vec![(
            200,
            json!({
                "kind": "compute#operation",
                "name": "op-quota",
                "zone": format!("https://www.googleapis.com/compute/v1/projects/{PROJECT}/zones/us-central1-a"),
                "operationType": "insert",
                "status": "DONE",
                "httpErrorStatusCode": 403,
                "error": {
                    "errors": [{
                        "code": "QUOTA_EXCEEDED",
                        "message": "Quota 'CPUS_PER_VM_FAMILY' exceeded.  Limit: 150.0 in region us-central1."
                    }]
                }
            }),
        )],
    );
    let id = h2.create(&owner("job_2", 1, Some(3_600)), &spec).unwrap();
    assert!(id.as_str().starts_with("us-east1-b__"), "{}", id.as_str());
    assert_eq!(
        attempted_zones(&h2.api.borrow()),
        ["us-central1-a", "us-east1-b"]
    );

    // when every region hits a regional quota, return QuotaExceeded after trying each region once
    let h3 = harness();
    for region in ["us-central1", "us-east1"] {
        let zone = if region == "us-central1" {
            "us-central1-a"
        } else {
            "us-east1-b"
        };
        h3.api.borrow_mut().failures.insert(
            format!("POST compute/v1/projects/{PROJECT}/zones/{zone}/instances"),
            vec![(
                403,
                json!({
                    "error": {
                        "code": 403,
                        "message": format!("Quota 'IN_USE_ADDRESSES' exceeded.  Limit: 8.0 in region {region}."),
                        "errors": [{ "reason": "quotaExceeded" }]
                    }
                }),
            )],
        );
    }
    let error = h3
        .create(&owner("job_3", 1, Some(3_600)), &spec)
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::QuotaExceeded);
    assert_eq!(
        attempted_zones(&h3.api.borrow()),
        ["us-central1-a", "us-east1-b"]
    );
}

#[test]
fn global_quota_stops_without_trying_other_regions() {
    let harness = harness();
    harness.api.borrow_mut().failures.insert(
        format!("POST compute/v1/projects/{PROJECT}/zones/us-central1-a/instances"),
        vec![(
            403,
            json!({
                "error": {
                    "code": 403,
                    "message": "Quota 'CPUS_ALL_REGIONS' exceeded.  Limit: 512.0 globally.",
                    "errors": [{ "reason": "quotaExceeded" }]
                }
            }),
        )],
    );
    let mut spec = spec(GcpProvisioningModel::Spot);
    spec.zones = zones(&["us-central1-a", "us-east1-b"]);

    let error = harness
        .create(&owner("job_1", 1, Some(3_600)), &spec)
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::QuotaExceeded);
    let prefix = format!("POST compute/v1/projects/{PROJECT}/zones/");
    let attempted: Vec<String> = harness
        .api
        .borrow()
        .log
        .iter()
        .filter_map(|entry| {
            let rest = entry.strip_prefix(&prefix)?;
            let (zone, tail) = rest.split_once('/')?;
            tail.starts_with("instances").then(|| zone.to_owned())
        })
        .collect();
    assert_eq!(attempted, ["us-central1-a"]);
}

#[test]
fn a_retried_insert_repeats_its_request_id() {
    let harness = harness();
    harness.api.borrow_mut().failures.insert(
        format!("POST compute/v1/projects/{PROJECT}/zones/us-central1-a/instances"),
        vec![(
            503,
            json!({ "error": { "code": 503, "message": "backend error" } }),
        )],
    );

    harness
        .create(
            &owner("job_1", 1, Some(3_600)),
            &spec(GcpProvisioningModel::Spot),
        )
        .unwrap();
    let posts = harness.log("POST");
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0], posts[1]);
    assert_eq!(harness.api.borrow().instances.len(), 1);
}

#[test]
fn an_existing_instance_is_adopted_only_with_the_owners_exact_labels() {
    let harness = harness();
    let owner = owner("job_1", 3, Some(3_600));
    let name = harness
        .provider
        .instance_name(&owner.owner, owner.generation)
        .unwrap();
    let until = (START / 1_000 + 3_600).to_string();
    harness.put(
        "us-central1-a",
        name.as_str(),
        "RUNNING",
        &[
            ("cl-managed", "true"),
            ("cl-owner", "job_1"),
            ("cl-gen", "3"),
            ("cl-kind", "instance"),
            ("cl-until", &until),
        ],
    );

    let id = harness
        .create(&owner, &spec(GcpProvisioningModel::Spot))
        .unwrap();
    assert_eq!(id.as_str(), format!("us-central1-a__{}", name.as_str()));

    harness.put(
        "us-central1-a",
        name.as_str(),
        "RUNNING",
        &[("team", "other")],
    );
    let error = harness
        .create(&owner, &spec(GcpProvisioningModel::Spot))
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::InvariantViolation);
}

#[test]
fn a_create_budget_too_short_for_remaining_zones_returns_timeout() {
    let harness = harness();
    // 31 polls at 2s each leaves 13s of the 75s budget, below the 15s minimum for zone 2
    harness.zone(
        "us-central1-a",
        Zone::OperationErrorAfterPolls(31, "ZONE_RESOURCE_POOL_EXHAUSTED"),
    );
    let mut spec = spec(GcpProvisioningModel::Spot);
    spec.zones = zones(&["us-central1-a", "us-central1-b"]);

    let error = harness
        .create(&owner("job_1", 1, Some(3_600)), &spec)
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Timeout);
    assert!(!error.retryable);
    assert!(
        error.message().contains("us-central1-b"),
        "{}",
        error.message()
    );
    assert!(
        error.message().contains("us-central1-a"),
        "{}",
        error.message()
    );
    let inserts: Vec<String> = harness
        .api
        .borrow()
        .inserts
        .iter()
        .map(|(zone, _)| zone.clone())
        .collect();
    assert_eq!(inserts, ["us-central1-a"]);
}

#[test]
fn an_insert_unfinished_at_the_budget_returns_only_an_instance_that_exists() {
    let harness = harness();
    harness.zone("us-central1-a", Zone::CreateAfterPolls(10_000));
    let mut spec = spec(GcpProvisioningModel::Spot);
    spec.zones = zones(&["us-central1-a", "us-central1-b"]);

    let error = harness
        .create(&owner("job_1", 1, Some(3_600)), &spec)
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Timeout);
    let spent = harness.now.get() - START;
    assert!(spent <= 75_000, "{spent}");
    // the pending zone's instance may still appear, so no other zone is tried
    assert_eq!(harness.api.borrow().inserts.len(), 1);
}

#[test]
fn labels_must_fit_gcp_syntax_before_any_call() {
    let harness = harness();
    let error = harness
        .create(
            &owner("Job_Upper", 1, Some(3_600)),
            &spec(GcpProvisioningModel::Spot),
        )
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Validation);
    assert!(
        error.message().contains("cl-owner=Job_Upper"),
        "{}",
        error.message()
    );
    assert!(harness.log("").is_empty());

    // a `goog` tag prefix collides with Google's reserved `goog-` labels that classify ignores
    let goog_options = GcpClientOptions::new(key(), GcpProjectId::parse(PROJECT).unwrap(), None)
        .unwrap()
        .with_base_url(url::Url::parse(API).unwrap())
        .unwrap()
        .with_token_endpoint(TOKEN_ENDPOINT)
        .unwrap();
    let goog_client = GcpClient::new(
        goog_options,
        FakeTransport {
            api: Rc::clone(&harness.api),
            now: Rc::clone(&harness.now),
        },
        FakeRuntime {
            now: Rc::clone(&harness.now),
        },
    );
    let goog_provider = Gcp::new(
        goog_client,
        TagScheme::new(TagPrefix::parse("goog").unwrap()),
    );
    let error = block_on(goog_provider.create(
        &owner("job_1", 1, Some(3_600)),
        &spec(GcpProvisioningModel::Spot),
    ))
    .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Validation);
    assert!(error.message().contains("goog-"), "{}", error.message());
    assert!(harness.log("").is_empty());
}

#[test]
fn inventory_reads_every_page_and_classifies_labels_exactly() {
    let harness = harness();
    let exact = |owner: &str, generation: &str| {
        vec![
            ("cl-managed", "true"),
            ("cl-owner", owner),
            ("cl-gen", generation),
            ("cl-kind", "instance"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect::<Vec<_>>()
    };
    let put = |zone: &str, name: &str, status: &str, labels: Vec<(String, String)>| {
        let labels: Vec<(&str, &str)> = labels
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        harness.put(zone, name, status, &labels);
    };
    put(
        "us-central1-a",
        "cl-aaaaaaaaaaaaaaaa",
        "RUNNING",
        exact("job_1", "1"),
    );
    let mut with_goog = exact("job_2", "4");
    with_goog.push(("goog-ops-agent-policy".to_owned(), "v2".to_owned()));
    put("us-east5-b", "cl-bbbbbbbbbbbbbbbb", "TERMINATED", with_goog);
    put(
        "us-central1-a",
        "web-1",
        "RUNNING",
        vec![("team".to_owned(), "web".to_owned())],
    );
    let mut extra = exact("job_3", "1");
    extra.push(("cl-extra".to_owned(), "x".to_owned()));
    put("us-central1-b", "cl-cccccccccccccccc", "RUNNING", extra);
    let mut malformed = exact("job_4", "2");
    malformed.push(("cl-until".to_owned(), "soon".to_owned()));
    put(
        "europe-west4-a",
        "cl-dddddddddddddddd",
        "RUNNING",
        malformed,
    );
    put(
        "us-central1-f",
        "cl-eeeeeeeeeeeeeeee",
        "RUNNING",
        vec![("cl-managed".to_owned(), "false".to_owned())],
    );

    let inventory = block_on(harness.provider.inventory()).unwrap();
    let mut managed: Vec<(String, String, u64, CeilingTag)> = inventory
        .managed
        .iter()
        .map(|observed| {
            (
                observed.id.to_string(),
                observed.tags.owner.to_string(),
                observed.tags.generation.get(),
                observed.tags.ceiling,
            )
        })
        .collect();
    managed.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        managed,
        [
            (
                "europe-west4-a__cl-dddddddddddddddd".to_owned(),
                "job_4".to_owned(),
                2,
                CeilingTag::Malformed
            ),
            (
                "us-central1-a__cl-aaaaaaaaaaaaaaaa".to_owned(),
                "job_1".to_owned(),
                1,
                CeilingTag::Absent
            ),
            (
                "us-east5-b__cl-bbbbbbbbbbbbbbbb".to_owned(),
                "job_2".to_owned(),
                4,
                CeilingTag::Absent
            ),
        ]
    );
    let mut unrecognized: Vec<(String, UnrecognizedReason)> = inventory
        .unrecognized
        .iter()
        .map(|entry| (entry.id.clone(), entry.reason))
        .collect();
    unrecognized.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        unrecognized,
        [
            (
                "us-central1-b__cl-cccccccccccccccc".to_owned(),
                UnrecognizedReason::ExtraTag
            ),
            (
                "us-central1-f__cl-eeeeeeeeeeeeeeee".to_owned(),
                UnrecognizedReason::InvalidValue
            ),
        ]
    );
    assert!(inventory.unlisted.is_empty());
    // six instances at two a page
    assert_eq!(harness.log("GET").len(), 3, "{:?}", harness.log("GET"));
    assert!(harness.log("GET")[2].contains("pageToken=4"));

    let found = block_on(harness.provider.find(
        &OwnerId::parse("job_2").unwrap(),
        Generation::new(4).unwrap(),
        GcpKind::Instance,
    ))
    .unwrap();
    assert_eq!(
        found,
        [ResourceId::parse("us-east5-b__cl-bbbbbbbbbbbbbbbb").unwrap()]
    );
    let none = block_on(harness.provider.find(
        &OwnerId::parse("job_2").unwrap(),
        Generation::new(5).unwrap(),
        GcpKind::Instance,
    ))
    .unwrap();
    assert!(none.is_empty());
}

#[test]
fn an_unreachable_zone_fails_inventory_and_find() {
    let harness = harness();
    harness.put(
        "us-central1-a",
        "cl-aaaaaaaaaaaaaaaa",
        "RUNNING",
        &[("cl-managed", "true")],
    );
    harness.api.borrow_mut().unreachables = vec!["zones/us-east1-b".to_owned()];

    let error = block_on(harness.provider.inventory()).unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::ServerError);
    assert!(
        error.message().contains("zones/us-east1-b"),
        "{}",
        error.message()
    );
    let error = block_on(harness.provider.find(
        &OwnerId::parse("job_1").unwrap(),
        Generation::new(1).unwrap(),
        GcpKind::Instance,
    ))
    .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::ServerError);

    harness.api.borrow_mut().unreachables.clear();
    harness.api.borrow_mut().unreachable_scope = Some("zones/asia-east1-a".to_owned());
    let error = block_on(harness.provider.inventory()).unwrap_err();
    assert!(
        error.message().contains("zones/asia-east1-a"),
        "{}",
        error.message()
    );

    harness.api.borrow_mut().unreachable_scope = None;
    harness.api.borrow_mut().top_warning = Some(json!({
        "code": "PARTIAL_SUCCESS",
        "message": "some zones could not be queried",
    }));
    let error = block_on(harness.provider.inventory()).unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::ServerError);
    assert!(
        error.message().contains("PARTIAL_SUCCESS"),
        "{}",
        error.message()
    );
    let error = block_on(harness.provider.find(
        &OwnerId::parse("job_1").unwrap(),
        Generation::new(1).unwrap(),
        GcpKind::Instance,
    ))
    .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::ServerError);

    // an informational top-level warning does not fail the list
    harness.api.borrow_mut().top_warning = Some(json!({
        "code": "NO_RESULTS_ON_PAGE",
        "message": "none",
    }));
    block_on(harness.provider.inventory()).unwrap();
}

#[test]
fn presence_describe_and_delete_follow_the_instance() {
    let harness = harness();
    let id = ResourceId::parse("us-central1-a__cl-aaaaaaaaaaaaaaaa").unwrap();
    harness.put(
        "us-central1-a",
        "cl-aaaaaaaaaaaaaaaa",
        "PENDING_STOP",
        &[("cl-managed", "true")],
    );
    assert_eq!(
        block_on(harness.provider.presence(GcpKind::Instance, &id)).unwrap(),
        Presence::Present
    );
    let instance = block_on(harness.provider.describe_instance(&id))
        .unwrap()
        .unwrap();
    assert_eq!(instance.status, GcpInstanceStatus::PendingStop);
    assert!(!instance.is_live());

    harness.put(
        "us-central1-a",
        "cl-aaaaaaaaaaaaaaaa",
        "TERMINATED",
        &[("cl-managed", "true")],
    );

    // a stopped VM's disks still bill, so it is present until deleted
    assert_eq!(
        block_on(harness.provider.presence(GcpKind::Instance, &id)).unwrap(),
        Presence::Present
    );
    let instance = block_on(harness.provider.describe_instance(&id))
        .unwrap()
        .unwrap();
    assert_eq!(instance.status, GcpInstanceStatus::Terminated);
    assert!(!instance.is_live());
    assert!(matches!(
        instance.tags,
        TagMatch::Unrecognized(UnrecognizedReason::WrongShape)
    ));

    block_on(harness.provider.delete(GcpKind::Instance, &id)).unwrap();
    block_on(harness.provider.delete(GcpKind::Instance, &id)).unwrap();
    assert_eq!(
        block_on(harness.provider.presence(GcpKind::Instance, &id)).unwrap(),
        Presence::Absent
    );
    assert!(
        block_on(harness.provider.describe_instance(&id))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        harness.log("DELETE"),
        vec![
            format!(
                "DELETE compute/v1/projects/{PROJECT}/zones/us-central1-a/instances/cl-aaaaaaaaaaaaaaaa"
            );
            2
        ]
    );

    let foreign = ResourceId::parse("i-0123456789abcdef0").unwrap();
    let error = block_on(harness.provider.delete(GcpKind::Instance, &foreign)).unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Validation);
    assert!(block_on(harness.provider.presence(GcpKind::Instance, &foreign)).is_err());

    let reference = GcpInstanceRef::from_resource_id(&id).unwrap();
    assert_eq!(reference.to_resource_id().unwrap(), id);
}
