//! The Vast.ai adapter, reaper and sweep against a stateful fake API

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    future::Future,
    num::{NonZeroU8, NonZeroU16, NonZeroU32},
    rc::Rc,
    task::{Context, Poll, Waker},
    time::Duration,
};

use cloudlease_core::{
    alarm::Backoff,
    holding::{Holding, HoldingState, ReleaseReason},
    ids::{Generation, LeaseId, OwnerId, TagPrefix},
    lease::{Lease, LeasePolicy},
    sweep::{doom_past_ceiling, plan},
    tags::{Ceiling, OwnerTags, TagScheme, UnrecognizedReason},
    time::UnixMillis,
};
use cloudlease_provider::{
    error::{ProviderError, ProviderErrorCode},
    http::{
        HttpMethod, HttpRequest, HttpResponse, HttpTransport, LocalFuture, Runtime, TransportError,
    },
    provider::{CloudProvider, Presence},
    reaper::reap,
    rest::RetryPolicy,
    sweep::{ConfirmPolicy, DeleteOutcome, delete_doomed},
    vast::{
        BootstrapEnv, ClientOptions, CountryCode, CudaVersion, GpuName, ImageLogin, ImageRef,
        OfferCandidates, OfferFilter, ReliabilityPercent, UntrustedBoot, Vast, VastApiKey,
        VastClient, VastInstanceSpec, VastKind, VastSpec, VastStatus,
    },
};
use serde_json::{Value, json};

const API: &str = "https://console.vast.test/";
const API_KEY: &str = "vast-test-key";
const DIGEST: &str = "c64c1ba0d6d3e1ee1d5b4bf4f2a0b0b5a5d3c5e43c1e6b0f2b3d5b6a7c8d3b5e";
// values that must never reach an error, a log entry or debug output
const SECRETS: [&str; 5] = [
    "REGISTRY-PASSWORD",
    "BOOTSTRAP-TOKEN",
    "INSTANCE-API-KEY",
    "ONSTART-SECRET",
    "JUPYTER-SECRET",
];

struct FakeInstance {
    label: Option<String>,
    status: Option<&'static str>,
    // shows that still see the instance after a destroy
    reads_until_gone: u8,
    destroying: bool,
}

enum Forced {
    Status(u16, Value),
    Headers(u16, Value, Vec<(&'static str, &'static str)>),
    Raw(u16, &'static str),
    Transport,
}

#[derive(Default)]
struct FakeApi {
    instances: BTreeMap<u64, FakeInstance>,
    offers: Vec<u64>,
    // offers rented by someone else, answered with this status
    taken: BTreeMap<u64, u16>,
    next_id: u64,
    // "METHOD path?query"
    log: Vec<String>,
    bodies: Vec<Value>,
    authorizations: BTreeSet<String>,
    // forced responses by "METHOD path", consumed in order
    forced: BTreeMap<String, Vec<Forced>>,
    // the v1 list drops its last instance while still counting it
    truncate_list: bool,
}

impl FakeApi {
    fn handle(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let path = request.url.path().to_owned();
        let key = format!("{} {path}", request.method.as_str());
        self.log.push(match request.url.query() {
            Some(query) => format!("{key}?{query}"),
            None => key.clone(),
        });
        if let Some(body) = &request.body {
            self.bodies.push(serde_json::from_slice(body).unwrap());
        }
        for (name, value) in &request.headers {
            if name == "authorization" {
                self.authorizations.insert(value.clone());
            }
        }

        if let Some(forced) = self
            .forced
            .get_mut(&key)
            .and_then(|queue| (!queue.is_empty()).then(|| queue.remove(0)))
        {
            return match forced {
                Forced::Status(status, body) => Ok(respond(status, &body)),
                Forced::Headers(status, body, headers) => {
                    let mut response = respond(status, &body);
                    response.headers = headers
                        .into_iter()
                        .map(|(name, value)| (name.to_owned(), value.to_owned()))
                        .collect();
                    Ok(response)
                }
                Forced::Raw(status, body) => Ok(HttpResponse {
                    status,
                    headers: Vec::new(),
                    body: body.as_bytes().to_vec(),
                }),
                Forced::Transport => Err(TransportError::network("connection reset")),
            };
        }

        let segments: Vec<_> = path.trim_matches('/').split('/').collect();
        Ok(match (request.method, segments.as_slice()) {
            (HttpMethod::Post, ["api", "v0", "bundles"]) => self.search(request),
            (HttpMethod::Put, ["api", "v0", "asks", ask]) => self.rent(request, ask),
            (HttpMethod::Get, ["api", "v0", "instances"]) => respond(
                410,
                &json!({
                    "success": false,
                    "error": "deprecated_endpoint",
                    "msg": "/api/v0/instances/ is deprecated. Use /api/v1/instances/ instead.",
                }),
            ),
            (HttpMethod::Get, ["api", "v1", "instances"]) => self.list_v1(request),
            (HttpMethod::Get, ["api", "v0", "instances", id]) => self.show(id),
            (HttpMethod::Delete, ["api", "v0", "instances", id]) => self.destroy(id),
            _ => respond(404, &json!({ "error": "not_found" })),
        })
    }

    fn search(&self, request: &HttpRequest) -> HttpResponse {
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        let limit = usize::try_from(body["limit"].as_u64().unwrap()).unwrap();
        let offers: Vec<_> = self
            .offers
            .iter()
            .take(limit)
            .map(|id| json!({ "id": id, "external": null, "verification": "verified" }))
            .collect();

        respond(200, &json!({ "offers": offers, "truncated": false }))
    }

    fn rent(&mut self, request: &HttpRequest, ask: &str) -> HttpResponse {
        let ask: u64 = ask.parse().unwrap();
        if let Some(status) = self.taken.get(&ask) {
            return respond(*status, &json!({ "error": "no_such_ask" }));
        }
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        self.next_id += 1;
        let id = 63_581_000 + self.next_id;
        self.instances.insert(
            id,
            FakeInstance {
                label: body["label"].as_str().map(str::to_owned),
                status: None,
                reads_until_gone: 0,
                destroying: false,
            },
        );

        respond(
            200,
            &json!({ "success": true, "new_contract": id, "instance_api_key": "INSTANCE-API-KEY" }),
        )
    }

    fn instance_json(id: u64, instance: &FakeInstance) -> Value {
        json!({
            "id": id,
            "label": instance.label,
            "actual_status": instance.status,
            "instance_api_key": "INSTANCE-API-KEY",
            "extra_env": [["CLOUDECK_BOOTSTRAP_TOKEN", "BOOTSTRAP-TOKEN"]],
            "onstart": "ONSTART-SECRET",
            "jupyter_token": "JUPYTER-SECRET",
        })
    }

    fn list_v1(&self, request: &HttpRequest) -> HttpResponse {
        let query: BTreeMap<_, _> = request.url.query_pairs().collect();
        let filter: Value = query
            .get("select_filters")
            .map(|value| serde_json::from_str(value).unwrap())
            .unwrap_or(Value::Null);
        let label = filter.pointer("/label/eq").and_then(Value::as_str);
        let limit = query
            .get("limit")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(cloudlease_provider::vast::V1_PAGE_LIMIT)
            .min(cloudlease_provider::vast::V1_PAGE_LIMIT);
        let after_id = match query.get("after_token") {
            None => None,
            Some(token) => match token
                .strip_prefix("after-")
                .and_then(|id| id.parse::<u64>().ok())
            {
                Some(id) => Some(id),
                None => {
                    return respond(
                        400,
                        &json!({
                            "success": false,
                            "error": "invalid_token",
                            "msg": "invalid after_token",
                        }),
                    );
                }
            },
        };

        let matching: Vec<_> = self
            .instances
            .iter()
            .filter(|(_, instance)| {
                label.is_none_or(|label| instance.label.as_deref() == Some(label))
            })
            .collect();
        let total = matching.len();
        let remaining: Vec<_> = matching
            .into_iter()
            .filter(|(id, _)| after_id.is_none_or(|after| **id > after))
            .collect();
        let has_more = remaining.len() > limit;
        let page_slice = &remaining[..remaining.len().min(limit)];
        let next_token = has_more
            .then(|| page_slice.last().map(|(id, _)| format!("after-{id}")))
            .flatten();
        let mut instances: Vec<_> = page_slice
            .iter()
            .map(|(id, instance)| Self::instance_json(**id, instance))
            .collect();
        let found = instances.len();
        if self.truncate_list {
            instances.pop();
        }

        respond(
            200,
            &json!({
                "success": true,
                "total_instances": total,
                "instances_found": found,
                "label_counts": {},
                "instances": instances,
                "next_token": next_token,
            }),
        )
    }

    fn show(&mut self, id: &str) -> HttpResponse {
        let id: u64 = id.parse().unwrap();
        let Some(instance) = self.instances.get_mut(&id) else {
            return respond(200, &json!({ "instances": null }));
        };
        if instance.destroying {
            if instance.reads_until_gone == 0 {
                self.instances.remove(&id);
                return respond(200, &json!({ "instances": null }));
            }
            instance.reads_until_gone -= 1;
        }
        let instance = &self.instances[&id];

        respond(
            200,
            &json!({ "instances": Self::instance_json(id, instance) }),
        )
    }

    fn destroy(&mut self, id: &str) -> HttpResponse {
        let id: u64 = id.parse().unwrap();
        let Some(instance) = self.instances.get_mut(&id) else {
            return respond(404, &json!({ "success": false, "error": "not_found" }));
        };
        instance.destroying = true;

        respond(200, &json!({ "success": true }))
    }
}

fn respond(status: u16, body: &Value) -> HttpResponse {
    HttpResponse {
        status,
        headers: Vec::new(),
        body: serde_json::to_vec(body).unwrap(),
    }
}

#[derive(Clone, Default)]
struct FakeTransport(Rc<RefCell<FakeApi>>);

impl HttpTransport for FakeTransport {
    fn send(&self, request: HttpRequest) -> LocalFuture<'_, Result<HttpResponse, TransportError>> {
        let response = self.0.borrow_mut().handle(&request);
        Box::pin(async move { response })
    }
}

#[derive(Clone, Default)]
struct FakeRuntime {
    now: Rc<Cell<u64>>,
    sleeps: Rc<RefCell<Vec<Duration>>>,
}

impl Runtime for FakeRuntime {
    fn now_millis(&self) -> u64 {
        self.now.get()
    }

    fn sleep(&self, duration: Duration) -> LocalFuture<'_, ()> {
        self.sleeps.borrow_mut().push(duration);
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
    runtime: FakeRuntime,
    provider: Vast<FakeTransport, FakeRuntime>,
}

fn options() -> ClientOptions {
    ClientOptions::new(VastApiKey::parse(API_KEY).unwrap())
        .unwrap()
        .with_base_url(url::Url::parse(API).unwrap())
        .unwrap()
        .with_candidate_interval(Duration::from_millis(1))
}

impl Harness {
    fn new() -> Self {
        let transport = FakeTransport::default();
        let runtime = FakeRuntime::default();
        // the fake clock starts at a fixed Unix time so rate limit resets are in its future
        runtime.now.set(1_796_000_000_000);
        let client = VastClient::new(options(), transport.clone(), runtime.clone());

        Self {
            api: transport.0,
            runtime,
            provider: Vast::new(client, scheme()),
        }
    }
}

fn scheme() -> TagScheme {
    TagScheme::new(TagPrefix::parse("clm").unwrap())
}

fn at(millis: u64) -> UnixMillis {
    UnixMillis::new(millis).unwrap()
}

fn owner_tags(owner: &str, generation: u64) -> OwnerTags {
    OwnerTags {
        owner: OwnerId::parse(owner).unwrap(),
        generation: Generation::new(generation).unwrap(),
        ceiling: None,
    }
}

fn filter() -> OfferFilter {
    OfferFilter {
        gpu_name: GpuName::parse("RTX_4090").unwrap(),
        num_gpus: NonZeroU8::new(1).unwrap(),
        min_reliability_percent: ReliabilityPercent::new(95).unwrap(),
        max_hourly_price_cents: NonZeroU32::new(50).unwrap(),
        disk_gb: NonZeroU16::new(40).unwrap(),
        min_cpu_ram_mb: NonZeroU32::new(16_000).unwrap(),
        min_cpu_cores: NonZeroU32::new(2).unwrap(),
        min_cuda: Some(CudaVersion::parse("12.8").unwrap()),
        geolocations: [
            CountryCode::parse("US").unwrap(),
            CountryCode::parse("CA").unwrap(),
        ]
        .into_iter()
        .collect(),
        verified_only: true,
        offer_candidates: OfferCandidates::new(3).unwrap(),
    }
}

fn instance_spec() -> VastInstanceSpec {
    VastInstanceSpec {
        offer_filter: filter(),
        boot: UntrustedBoot {
            image: ImageRef::parse(format!("ghcr.io/acme/worker@sha256:{DIGEST}")).unwrap(),
            command: vec!["/bin/sh".to_owned(), "-c".to_owned(), "run".to_owned()],
            bootstrap: BootstrapEnv::new(
                "https://queue.example.test/v1/bootstrap",
                "BOOTSTRAP-TOKEN",
                "q_gpu",
                "w_0123",
            )
            .unwrap(),
            registry_auth: Some(ImageLogin::parse("bot", "REGISTRY-PASSWORD", "ghcr.io").unwrap()),
        },
    }
}

fn spec() -> VastSpec {
    VastSpec::Instance(instance_spec())
}

fn count(harness: &Harness, entry: &str) -> usize {
    harness
        .api
        .borrow()
        .log
        .iter()
        .filter(|logged| logged.starts_with(entry))
        .count()
}

fn assert_no_secrets(text: &str) {
    for secret in SECRETS {
        assert!(!text.contains(secret), "{secret} leaked into {text}");
    }
}

fn assert_no_secrets_in(error: &ProviderError) {
    assert_no_secrets(&format!("{error} {error:?}"));
}

#[test]
fn creates_an_instance_labeled_with_the_exact_tags_from_a_digest_pinned_image() {
    let harness = Harness::new();
    harness.api.borrow_mut().offers = vec![60_729_326, 63_506_945];
    let mut owner = owner_tags("run_0123456789abcdef01234567", 1);
    owner.ceiling = Some(Ceiling::at_or_before(at(1_800_000_000_000)));

    let id = block_on(harness.provider.create(&owner, &spec())).unwrap();

    let label = "clm-managed clm-owner-run_0123456789abcdef01234567 clm-gen-1 clm-kind-instance \
                 clm-until-1800000000";
    let api = harness.api.borrow();
    assert_eq!(label.len(), 99);
    assert_eq!(
        api.instances[&id.as_str().parse().unwrap()]
            .label
            .as_deref(),
        Some(label)
    );
    assert_eq!(
        api.log,
        vec!["POST /api/v0/bundles/", "PUT /api/v0/asks/60729326/"]
    );
    assert_eq!(
        api.authorizations,
        BTreeSet::from([format!("Bearer {API_KEY}")])
    );
    assert_eq!(
        api.bodies[0],
        json!({
            "verified": {"eq": true},
            "rentable": {"eq": true},
            "rented": {"eq": false},
            "external": {"eq": false},
            "gpu_name": {"eq": "RTX 4090"},
            "num_gpus": {"eq": 1},
            "reliability": {"gte": 0.95},
            "dph_total": {"lte": 0.5},
            "cuda_max_good": {"gte": 12.8},
            "disk_space": {"gte": 40},
            "cpu_ram": {"gte": 16000},
            "cpu_cores_effective": {"gte": 2},
            "geolocation": {"in": ["CA", "US"]},
            "order": [["dph_total", "asc"]],
            "type": "on-demand",
            "limit": 3,
            "allocated_storage": 40,
        })
    );
    assert_eq!(
        api.bodies[1],
        json!({
            "client_id": "me",
            "image": format!("ghcr.io/acme/worker@sha256:{DIGEST}"),
            "image_login": "-u bot -p REGISTRY-PASSWORD ghcr.io",
            "disk": 40,
            "label": label,
            "runtype": "args",
            "args": ["/bin/sh", "-c", "run"],
            "env": {
                "CLOUDECK_BOOTSTRAP_URL": "https://queue.example.test/v1/bootstrap",
                "CLOUDECK_BOOTSTRAP_TOKEN": "BOOTSTRAP-TOKEN",
                "CLOUDECK_WORK_QUEUE_ID": "q_gpu",
                "CLOUDECK_WORKER_ID": "w_0123",
            },
            "cancel_unavail": true,
            "target_state": "running",
        })
    );
    drop(api);

    let inventory = block_on(harness.provider.inventory()).unwrap();
    assert_eq!(inventory.managed.len(), 1);
    assert_eq!(inventory.managed[0].id, id);
    assert_eq!(
        inventory.managed[0].tags,
        owner.with_kind(VastKind::Instance)
    );
    assert!(inventory.is_complete());
}

#[test]
fn an_open_filter_leaves_out_verified_geolocation_and_cuda() {
    let harness = Harness::new();
    harness.api.borrow_mut().offers = vec![7];
    let mut spec = instance_spec();
    spec.offer_filter.verified_only = false;
    spec.offer_filter.geolocations.clear();
    spec.offer_filter.min_cuda = None;
    spec.boot.registry_auth = None;

    block_on(
        harness
            .provider
            .create(&owner_tags("run_1", 1), &VastSpec::Instance(spec)),
    )
    .unwrap();

    let api = harness.api.borrow();
    let search = api.bodies[0].as_object().unwrap();
    for absent in ["verified", "geolocation", "cuda_max_good"] {
        assert!(!search.contains_key(absent), "{absent}");
    }
    assert_eq!(search["rentable"], json!({"eq": true}));
    let rent = api.bodies[1].as_object().unwrap();
    assert!(!rent.contains_key("image_login"));
    // the bootstrap variables are the whole environment, whatever else the spec leaves out
    let env = rent["env"].as_object().unwrap();
    assert_eq!(
        env.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "CLOUDECK_BOOTSTRAP_TOKEN",
            "CLOUDECK_BOOTSTRAP_URL",
            "CLOUDECK_WORKER_ID",
            "CLOUDECK_WORK_QUEUE_ID",
        ]
    );
}

#[test]
fn taken_offers_move_on_to_the_next_candidate_and_then_report_no_capacity() {
    let harness = Harness::new();
    {
        let mut api = harness.api.borrow_mut();
        api.offers = vec![1, 2, 3, 4];
        api.taken = BTreeMap::from([(1, 404), (2, 410)]);
    }

    let id = block_on(harness.provider.create(&owner_tags("run_1", 1), &spec())).unwrap();
    assert_eq!(harness.api.borrow().instances.len(), 1);
    assert!(
        harness
            .api
            .borrow()
            .instances
            .contains_key(&id.as_str().parse().unwrap())
    );
    assert_eq!(
        harness.api.borrow().log[1..],
        [
            "PUT /api/v0/asks/1/",
            "PUT /api/v0/asks/2/",
            "PUT /api/v0/asks/3/",
        ]
    );
    // the candidate interval separates each rent from the one before
    assert_eq!(
        *harness.runtime.sleeps.borrow(),
        vec![Duration::from_millis(1); 2]
    );

    // only three candidates may be tried, and all three are taken
    let exhausted = Harness::new();
    {
        let mut api = exhausted.api.borrow_mut();
        api.offers = vec![1, 2, 3, 4];
        api.taken = BTreeMap::from([(1, 404), (2, 410), (3, 404)]);
    }
    let error = block_on(exhausted.provider.create(&owner_tags("run_1", 1), &spec())).unwrap_err();
    assert_eq!(
        (error.code, error.retryable),
        (ProviderErrorCode::NoCapacity, false)
    );
    assert_eq!(count(&exhausted, "PUT"), 3);
    assert!(exhausted.api.borrow().instances.is_empty());

    let empty = Harness::new();
    let error = block_on(empty.provider.create(&owner_tags("run_1", 1), &spec())).unwrap_err();
    assert_eq!(
        (error.code, error.retryable),
        (ProviderErrorCode::NoCapacity, false)
    );
    assert_eq!(count(&empty, "PUT"), 0);
}

#[test]
fn an_uncertain_rent_stops_before_any_other_offer() {
    let cases = [
        (
            Forced::Status(502, json!({ "error": "bad_gateway" })),
            ProviderErrorCode::ServerError,
        ),
        (Forced::Transport, ProviderErrorCode::Network),
        (
            Forced::Status(
                200,
                json!({ "success": true, "instance_api_key": "INSTANCE-API-KEY" }),
            ),
            ProviderErrorCode::InvalidResponse,
        ),
        (
            Forced::Status(200, json!({ "success": true, "new_contract": "63581196" })),
            ProviderErrorCode::InvalidResponse,
        ),
        (
            Forced::Raw(200, "<html>"),
            ProviderErrorCode::InvalidResponse,
        ),
    ];

    for (forced, code) in cases {
        let harness = Harness::new();
        {
            let mut api = harness.api.borrow_mut();
            api.offers = vec![1, 2, 3];
            api.forced
                .insert("PUT /api/v0/asks/1/".to_owned(), vec![forced]);
        }

        let error =
            block_on(harness.provider.create(&owner_tags("run_1", 1), &spec())).unwrap_err();

        assert_eq!((error.code, error.retryable), (code, false), "{error}");
        assert!(error.message().contains("may exist"), "{error}");
        assert_eq!(count(&harness, "PUT"), 1, "{error}");
        assert!(harness.runtime.sleeps.borrow().is_empty());
        assert_no_secrets_in(&error);
    }
}

#[test]
fn a_refused_rent_is_definite_and_keeps_its_details_private() {
    let harness = Harness::new();
    {
        let mut api = harness.api.borrow_mut();
        api.offers = vec![1, 2];
        api.forced.insert(
            "PUT /api/v0/asks/1/".to_owned(),
            vec![Forced::Status(
                200,
                json!({
                    "success": false,
                    "error": "invalid_args",
                    "msg": "bad env BOOTSTRAP-TOKEN for -p REGISTRY-PASSWORD",
                }),
            )],
        );
    }

    let error = block_on(harness.provider.create(&owner_tags("run_1", 1), &spec())).unwrap_err();

    assert_eq!(
        (error.code, error.retryable),
        (ProviderErrorCode::Validation, false)
    );
    assert_eq!(error.message(), "create instance was refused: invalid_args");
    assert_eq!(count(&harness, "PUT"), 1);
    assert_no_secrets_in(&error);
    assert_no_secrets(&format!("{:?}", spec()));
}

#[test]
fn a_rate_limited_rent_is_retryable_after_the_reset_vast_names() {
    let harness = Harness::new();
    {
        let mut api = harness.api.borrow_mut();
        api.offers = vec![1, 2];
        api.forced.insert(
            "PUT /api/v0/asks/1/".to_owned(),
            vec![Forced::Headers(
                429,
                json!({ "error": "rate_limited" }),
                // seven seconds after the fake clock's start
                vec![("x-ratelimit-reset", "1796000007")],
            )],
        );
    }

    let error = block_on(harness.provider.create(&owner_tags("run_1", 1), &spec())).unwrap_err();
    assert_eq!(
        (error.code, error.retryable),
        (ProviderErrorCode::RateLimited, true)
    );
    assert_eq!(error.retry_after, Some(Duration::from_secs(7)));
    assert_eq!(count(&harness, "PUT"), 1);

    // `Retry-After` wins over the reset time
    let both = Harness::new();
    {
        let mut api = both.api.borrow_mut();
        api.offers = vec![1];
        api.forced.insert(
            "PUT /api/v0/asks/1/".to_owned(),
            vec![Forced::Headers(
                429,
                json!({}),
                vec![("Retry-After", "2"), ("x-ratelimit-reset", "1796000007")],
            )],
        );
    }
    let error = block_on(both.provider.create(&owner_tags("run_1", 1), &spec())).unwrap_err();
    assert_eq!(error.retry_after, Some(Duration::from_secs(2)));
}

#[test]
fn presence_reads_null_and_404_as_absent_and_stopped_instances_as_present() {
    let harness = Harness::new();
    harness.api.borrow_mut().instances.insert(
        5,
        FakeInstance {
            label: None,
            status: Some("exited"),
            reads_until_gone: 0,
            destroying: false,
        },
    );
    harness.api.borrow_mut().forced.insert(
        "GET /api/v0/instances/9/".to_owned(),
        vec![Forced::Status(404, json!({ "error": "not_found" }))],
    );
    let id = |value: &str| cloudlease_core::ids::ResourceId::parse(value).unwrap();

    let present = block_on(harness.provider.presence(VastKind::Instance, &id("5"))).unwrap();
    let null = block_on(harness.provider.presence(VastKind::Instance, &id("6"))).unwrap();
    let missing = block_on(harness.provider.presence(VastKind::Instance, &id("9"))).unwrap();

    assert_eq!(
        (present, null, missing),
        (Presence::Present, Presence::Absent, Presence::Absent)
    );
    let shown = block_on(harness.provider.client().show_instance(5))
        .unwrap()
        .unwrap();
    assert_eq!(shown.status, VastStatus::Exited);
    assert_no_secrets(&format!("{shown:?}"));
    assert!(
        harness
            .api
            .borrow()
            .log
            .contains(&"GET /api/v0/instances/5/?owner=me".to_owned())
    );

    let error = block_on(harness.provider.presence(VastKind::Instance, &id("abc"))).unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Validation);

    // a refused read also carries a null instance, which must never confirm a delete
    harness.api.borrow_mut().forced.insert(
        "GET /api/v0/instances/5/".to_owned(),
        vec![Forced::Status(
            200,
            json!({ "success": false, "error": "server_busy", "instances": null }),
        )],
    );
    let error = block_on(harness.provider.presence(VastKind::Instance, &id("5"))).unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::InvalidResponse);
    assert_eq!(error.message(), "read instance was refused: server_busy");
}

#[test]
fn no_offer_is_rented_once_the_ceiling_passes_between_candidates() {
    let harness = Harness::new();
    // a millisecond before the ceiling second, so only the candidate pause crosses it
    harness.runtime.now.set(1_795_999_999_999);
    {
        let mut api = harness.api.borrow_mut();
        api.offers = vec![1, 2];
        api.taken = BTreeMap::from([(1, 410)]);
    }
    let mut owner = owner_tags("run_1", 1);
    owner.ceiling = Some(Ceiling::at_or_before(at(1_796_000_000_000)));

    let error = block_on(harness.provider.create(&owner, &spec())).unwrap_err();

    assert_eq!(
        (error.code, error.retryable),
        (ProviderErrorCode::Conflict, false)
    );
    assert_eq!(count(&harness, "PUT"), 1);
    assert!(harness.api.borrow().instances.is_empty());
}

#[test]
fn destroying_an_absent_instance_succeeds_and_rate_limits_wait_for_the_reset() {
    let harness = Harness::new();
    let id = |value: &str| cloudlease_core::ids::ResourceId::parse(value).unwrap();
    block_on(harness.provider.delete(VastKind::Instance, &id("404"))).unwrap();

    harness.api.borrow_mut().instances.insert(
        8,
        FakeInstance {
            label: None,
            status: Some("running"),
            reads_until_gone: 0,
            destroying: false,
        },
    );
    harness.api.borrow_mut().forced.insert(
        "DELETE /api/v0/instances/8/".to_owned(),
        vec![Forced::Headers(
            429,
            json!({}),
            vec![("x-ratelimit-reset", "1796000004.5")],
        )],
    );
    block_on(harness.provider.delete(VastKind::Instance, &id("8"))).unwrap();

    assert_eq!(count(&harness, "DELETE /api/v0/instances/8/"), 2);
    assert_eq!(
        *harness.runtime.sleeps.borrow(),
        vec![Duration::from_millis(4_500)]
    );
    assert_eq!(
        block_on(harness.provider.presence(VastKind::Instance, &id("8"))).unwrap(),
        Presence::Absent
    );
}

#[test]
fn inventory_reports_mangled_labels_and_ignores_foreign_instances() {
    let harness = Harness::new();
    let exact = scheme()
        .render(&owner_tags("run_1", 1), VastKind::Instance)
        .join(" ");
    let labels = [
        (1, None),
        (2, Some(String::new())),
        (3, Some("someone else's box".to_owned())),
        (4, Some("notclm-managed clm-owner-run_1".to_owned())),
        (5, Some(exact.replacen(' ', "  ", 1))),
        (6, Some(exact.replacen(' ', "\t", 1))),
        (7, Some(format!(" {exact}"))),
        (8, Some(format!("{exact} team-x"))),
        (
            9,
            Some(exact.replace("clm-kind-instance", "clm-kind-volume")),
        ),
        (10, Some(exact.clone())),
    ];
    {
        let mut api = harness.api.borrow_mut();
        for (id, label) in labels {
            api.instances.insert(
                id,
                FakeInstance {
                    label,
                    status: Some("running"),
                    reads_until_gone: 0,
                    destroying: false,
                },
            );
        }
    }

    let inventory = block_on(harness.provider.inventory()).unwrap();

    assert_eq!(
        inventory
            .managed
            .iter()
            .map(|observed| observed.id.as_str())
            .collect::<Vec<_>>(),
        vec!["10"]
    );
    assert_eq!(
        inventory
            .unrecognized
            .iter()
            .map(|entry| (entry.id.as_str(), entry.reason))
            .collect::<Vec<_>>(),
        vec![
            ("5", UnrecognizedReason::WrongShape),
            ("6", UnrecognizedReason::WrongShape),
            ("7", UnrecognizedReason::WrongShape),
            ("8", UnrecognizedReason::ExtraTag),
            ("9", UnrecognizedReason::InvalidValue),
        ]
    );
    assert_eq!(inventory.unrecognized[0].provider_kind, "instance");
    assert_eq!(inventory.unrecognized[0].name, exact.replacen(' ', "  ", 1));
    assert_eq!(
        harness.api.borrow().log,
        vec!["GET /api/v1/instances/?limit=25"]
    );
}

#[test]
fn find_returns_only_the_exact_owner_generation_and_kind() {
    let harness = Harness::new();
    harness.api.borrow_mut().offers = vec![1];
    let target = block_on(harness.provider.create(&owner_tags("run_1", 2), &spec())).unwrap();
    block_on(harness.provider.create(&owner_tags("run_1", 1), &spec())).unwrap();
    block_on(harness.provider.create(&owner_tags("run_2", 2), &spec())).unwrap();

    let found = block_on(harness.provider.find(
        &OwnerId::parse("run_1").unwrap(),
        Generation::new(2).unwrap(),
        VastKind::Instance,
    ))
    .unwrap();

    assert_eq!(found, vec![target]);
}

#[test]
fn a_list_shorter_than_its_count_is_rejected() {
    let harness = Harness::new();
    {
        let mut api = harness.api.borrow_mut();
        api.offers = vec![1];
        api.truncate_list = true;
    }
    block_on(harness.provider.create(&owner_tags("run_1", 1), &spec())).unwrap();

    let error = block_on(harness.provider.inventory()).unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::InvalidResponse);
    let error = block_on(harness.provider.find(
        &OwnerId::parse("run_1").unwrap(),
        Generation::new(1).unwrap(),
        VastKind::Instance,
    ))
    .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::InvalidResponse);
}

#[test]
fn reads_retry_and_oversized_or_secret_bearing_failures_stay_private() {
    let harness = Harness::new();
    harness.api.borrow_mut().forced.insert(
        "GET /api/v1/instances/".to_owned(),
        vec![
            Forced::Status(
                503,
                json!({ "error": "unavailable", "msg": "BOOTSTRAP-TOKEN" }),
            ),
            Forced::Transport,
        ],
    );
    let inventory = block_on(harness.provider.inventory()).unwrap();
    assert!(inventory.managed.is_empty());
    assert_eq!(count(&harness, "GET /api/v1/instances/"), 3);

    harness.api.borrow_mut().forced.insert(
        "GET /api/v1/instances/".to_owned(),
        vec![Forced::Status(
            401,
            json!({ "error": "bad key BOOTSTRAP-TOKEN" }),
        )],
    );
    let error = block_on(harness.provider.inventory()).unwrap_err();
    assert_eq!(
        (error.code, error.retryable),
        (ProviderErrorCode::PermissionDenied, false)
    );
    assert_eq!(error.message(), "list instances failed with HTTP 401");
    assert_no_secrets_in(&error);

    // a body past the bound is refused whatever it holds
    let huge: &'static str = Box::leak(
        format!("{{\"instances\":[],\"x\":\"{}\"}}", "a".repeat(5 << 20)).into_boxed_str(),
    );
    harness.api.borrow_mut().forced.insert(
        "GET /api/v1/instances/".to_owned(),
        vec![Forced::Raw(200, huge)],
    );
    let error = block_on(harness.provider.inventory()).unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::InvalidResponse);
}

#[test]
fn finds_by_exact_label_only_from_a_complete_page() {
    let harness = Harness::new();
    harness.api.borrow_mut().offers = vec![1];
    let owner = owner_tags("run_1", 1);
    let id = block_on(harness.provider.create(&owner, &spec())).unwrap();
    let label = harness.provider.label(&owner, VastKind::Instance);
    let client = harness.provider.client();

    let found = block_on(client.find_by_exact_label(&label)).unwrap();
    assert_eq!(
        found
            .iter()
            .map(|instance| instance.id.to_string())
            .collect::<Vec<_>>(),
        vec![id.to_string()]
    );
    let query = harness.api.borrow().log.last().unwrap().clone();
    let url = url::Url::parse(&format!("{API}{}", query.trim_start_matches("GET /"))).unwrap();
    assert_eq!(url.path(), "/api/v1/instances/");
    assert_eq!(
        url.query_pairs().collect::<BTreeMap<_, _>>(),
        BTreeMap::from([
            ("limit".into(), "25".into()),
            (
                "select_filters".into(),
                json!({ "label": { "eq": label } }).to_string().into()
            ),
        ])
    );
    assert!(
        block_on(client.find_by_exact_label("clm-managed"))
            .unwrap()
            .is_empty()
    );

    let page = |instances: Value, found: usize, next: Value| {
        json!({
            "success": true,
            "total_instances": found,
            "instances_found": found,
            "instances": instances,
            "next_token": next,
        })
    };
    let row = json!({ "id": 1, "label": label });
    let full: Vec<_> = (0..25)
        .map(|id| json!({ "id": id, "label": label }))
        .collect();
    let incomplete = [
        page(json!([row]), 1, json!("token")),
        page(json!([row]), 2, Value::Null),
        page(json!(full), 25, Value::Null),
        json!({ "success": true, "total_instances": 2, "instances_found": 1, "instances": [row], "next_token": null }),
        json!({ "success": true, "instances_found": 1, "instances": [row], "next_token": null }),
        json!({ "success": false, "error": "invalid", "instances": [] }),
        json!({ "success": true, "total_instances": 1, "instances": [row], "next_token": null }),
    ];
    for body in incomplete {
        harness.api.borrow_mut().forced.insert(
            "GET /api/v1/instances/".to_owned(),
            vec![Forced::Status(200, body.clone())],
        );
        let error = block_on(client.find_by_exact_label(&label)).unwrap_err();
        assert_eq!(error.code, ProviderErrorCode::InvalidResponse, "{body}");
    }

    // a row whose label differs is dropped even if Vast.ai's filter let it through
    harness.api.borrow_mut().forced.insert(
        "GET /api/v1/instances/".to_owned(),
        vec![Forced::Status(
            200,
            page(
                json!([{ "id": 2, "label": format!("{label} ") }]),
                1,
                Value::Null,
            ),
        )],
    );
    assert!(
        block_on(client.find_by_exact_label(&label))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn an_expired_holding_finds_and_destroys_an_instance_whose_rent_answer_was_lost() {
    let harness = Harness::new();
    let owner = owner_tags("run_1", 1);
    {
        let mut api = harness.api.borrow_mut();
        api.offers = vec![1, 2];
        // the rent succeeded but its answer was lost
        api.forced
            .insert("PUT /api/v0/asks/1/".to_owned(), vec![Forced::Transport]);
    }
    let error = block_on(harness.provider.create(&owner, &spec())).unwrap_err();
    assert!(!error.retryable);
    let label = harness.provider.label(&owner, VastKind::Instance);
    harness.api.borrow_mut().instances.insert(
        77,
        FakeInstance {
            label: Some(label),
            status: Some("loading"),
            reads_until_gone: 1,
            destroying: false,
        },
    );

    let policy = LeasePolicy::new(Duration::from_secs(120), Duration::from_secs(3_600)).unwrap();
    let lease = Lease::start(LeaseId::parse("lease_1").unwrap(), &policy, at(0), None).unwrap();
    let releasing = Holding::leased(owner.owner.clone(), owner.generation, lease)
        .request(VastKind::Instance, at(0))
        .unwrap()
        .expire(at(120_000))
        .unwrap();
    let backoff = Backoff::default();

    // the instance is still shown right after the destroy, so the pass schedules a retry
    let first = block_on(reap(
        &harness.provider,
        &releasing,
        || at(240_000),
        &backoff,
    ))
    .unwrap();
    assert!(first.errors.is_empty());
    assert!(matches!(
        first.holding.state(),
        HoldingState::Releasing { retry: Some(_), .. }
    ));

    let second = block_on(reap(
        &harness.provider,
        &first.holding,
        || at(241_000),
        &backoff,
    ))
    .unwrap();
    assert_eq!(
        second.holding.state(),
        &HoldingState::Released {
            reason: ReleaseReason::HeartbeatMissed,
            at: at(241_000),
        }
    );
    assert_eq!(count(&harness, "DELETE /api/v0/instances/77/"), 2);
    assert!(harness.api.borrow().instances.is_empty());
}

#[test]
fn the_sweep_destroys_instances_past_their_ceiling_and_leaves_unrecognized_ones() {
    let harness = Harness::new();
    // the instances are rented before either ceiling
    harness.runtime.now.set(0);
    harness.api.borrow_mut().offers = vec![1];
    let mut expired = owner_tags("run_1", 1);
    expired.ceiling = Some(Ceiling::at_or_before(at(1_000_000)));
    let mut live = owner_tags("run_2", 1);
    live.ceiling = Some(Ceiling::at_or_before(at(9_000_000)));
    let doomed_id = block_on(harness.provider.create(&expired, &spec())).unwrap();
    let live_id = block_on(harness.provider.create(&live, &spec())).unwrap();
    let mangled = harness
        .provider
        .label(&expired, VastKind::Instance)
        .replacen(' ', "  ", 1);
    harness.api.borrow_mut().instances.insert(
        3,
        FakeInstance {
            label: Some(mangled),
            status: Some("running"),
            reads_until_gone: 0,
            destroying: false,
        },
    );

    let inventory = block_on(harness.provider.inventory()).unwrap();
    assert_eq!(inventory.unrecognized.len(), 1);
    let doomed = doom_past_ceiling(&plan(&inventory, &[], at(2_000_000)));
    let reports = block_on(delete_doomed(
        &harness.provider,
        &harness.runtime,
        doomed,
        ConfirmPolicy {
            reads: 2,
            pause: Duration::from_secs(1),
        },
    ));

    assert_eq!(
        reports
            .iter()
            .map(|report| (report.resource.id.clone(), report.outcome.clone()))
            .collect::<Vec<_>>(),
        vec![(doomed_id.clone(), DeleteOutcome::Gone)]
    );
    let api = harness.api.borrow();
    assert!(
        !api.instances
            .contains_key(&doomed_id.as_str().parse().unwrap())
    );
    assert!(
        api.instances
            .contains_key(&live_id.as_str().parse().unwrap())
    );
    assert!(api.instances.contains_key(&3));
}

#[test]
fn every_request_uses_a_slashed_path_on_the_api_origin() {
    let harness = Harness::new();
    harness.api.borrow_mut().offers = vec![1];
    let owner = owner_tags("run_1", 1);
    let id = block_on(harness.provider.create(&owner, &spec())).unwrap();
    block_on(harness.provider.presence(VastKind::Instance, &id)).unwrap();
    block_on(harness.provider.inventory()).unwrap();
    block_on(
        harness
            .provider
            .client()
            .find_by_exact_label(&harness.provider.label(&owner, VastKind::Instance)),
    )
    .unwrap();
    block_on(harness.provider.delete(VastKind::Instance, &id)).unwrap();

    let api = harness.api.borrow();
    assert_eq!(api.log.len(), 6);
    for entry in &api.log {
        let path = entry.split(' ').nth(1).unwrap().split('?').next().unwrap();
        assert!(path.ends_with('/'), "{entry}");
    }
}

#[test]
fn options_refuse_plain_http_and_keys_never_debug() {
    let key = VastApiKey::parse("super-secret-key").unwrap();
    assert!(!format!("{key:?}").contains("super-secret"));
    assert!(!format!("{:?}", ClientOptions::new(key.clone()).unwrap()).contains("super-secret"));
    assert!(VastApiKey::parse("  ").is_err());
    assert!(VastApiKey::parse("key\n").is_err());

    let error = ClientOptions::new(key)
        .unwrap()
        .with_base_url(url::Url::parse("http://console.vast.ai/").unwrap())
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Validation);

    let single = options()
        .with_retry_policy(RetryPolicy {
            max_attempts: 1,
            ..RetryPolicy::default()
        })
        .unwrap();
    let transport = FakeTransport::default();
    transport.0.borrow_mut().forced.insert(
        "GET /api/v1/instances/".to_owned(),
        vec![Forced::Status(500, json!({}))],
    );
    let client = VastClient::new(single, transport.clone(), FakeRuntime::default());
    let error = block_on(client.list_instances()).unwrap_err();
    assert_eq!(
        (error.code, error.retryable),
        (ProviderErrorCode::ServerError, true)
    );
    assert_eq!(transport.0.borrow().log.len(), 1);
}

#[test]
fn list_instances_paginates_v1_and_rejects_broken_pages() {
    let harness = Harness::new();
    {
        let mut api = harness.api.borrow_mut();
        for id in 1..=52 {
            let label = (id == 52).then(|| {
                harness
                    .provider
                    .label(&owner_tags("run_last", 1), VastKind::Instance)
            });
            api.instances.insert(
                id,
                FakeInstance {
                    label,
                    status: Some("running"),
                    destroying: false,
                    reads_until_gone: 0,
                },
            );
        }
    }

    let instances = block_on(harness.provider.client().list_instances()).unwrap();
    assert_eq!(
        instances.iter().map(|i| i.id).collect::<Vec<_>>(),
        (1..=52).collect::<Vec<_>>()
    );
    assert_eq!(
        harness.api.borrow().log,
        vec![
            "GET /api/v1/instances/?limit=25",
            "GET /api/v1/instances/?limit=25&after_token=after-25",
            "GET /api/v1/instances/?limit=25&after_token=after-50",
        ]
    );

    // inventory sees the managed instance on the final page
    let inventory = block_on(harness.provider.inventory()).unwrap();
    assert_eq!(inventory.managed.len(), 1);
    assert_eq!(inventory.managed[0].id.as_str(), "52");

    // an exact multiple of 25 (50 rows -> two full pages, null next_token on page 2) succeeds
    {
        let mut api = harness.api.borrow_mut();
        api.instances.remove(&51);
        api.instances.remove(&52);
        api.log.clear();
    }
    let exact = block_on(harness.provider.client().list_instances()).unwrap();
    assert_eq!(exact.len(), 50);
    assert_eq!(
        harness.api.borrow().log,
        vec![
            "GET /api/v1/instances/?limit=25",
            "GET /api/v1/instances/?limit=25&after_token=after-25",
        ]
    );

    // a duplicate ID across pages is deduplicated
    let client = harness.provider.client();
    harness.api.borrow_mut().forced.insert(
        "GET /api/v1/instances/".to_owned(),
        vec![
            Forced::Status(
                200,
                json!({
                    "success": true,
                    "total_instances": 3,
                    "instances_found": 2,
                    "instances": [{ "id": 1 }, { "id": 2 }],
                    "next_token": "tok-1",
                }),
            ),
            Forced::Status(
                200,
                json!({
                    "success": true,
                    "total_instances": 3,
                    "instances_found": 2,
                    "instances": [{ "id": 2 }, { "id": 3 }],
                    "next_token": null,
                }),
            ),
        ],
    );
    let deduped = block_on(client.list_instances()).unwrap();
    assert_eq!(
        deduped.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );

    // ending before total_instances (with null or omitted next_token) is rejected
    let full_25: Vec<_> = (1..=25).map(|id| json!({ "id": id })).collect();
    for truncated in [
        json!({
            "success": true,
            "total_instances": 26,
            "instances_found": 25,
            "instances": full_25,
            "next_token": null,
        }),
        json!({
            "success": true,
            "total_instances": 26,
            "instances_found": 25,
            "instances": full_25,
        }),
    ] {
        harness.api.borrow_mut().forced.insert(
            "GET /api/v1/instances/".to_owned(),
            vec![Forced::Status(200, truncated.clone())],
        );
        let error = block_on(client.list_instances()).unwrap_err();
        assert_eq!(
            error.code,
            ProviderErrorCode::InvalidResponse,
            "{truncated}"
        );
    }

    // a lower total_instances on a later page still requires reaching the highest total seen
    harness.api.borrow_mut().forced.insert(
        "GET /api/v1/instances/".to_owned(),
        vec![
            Forced::Status(
                200,
                json!({
                    "success": true,
                    "total_instances": 27,
                    "instances_found": 25,
                    "instances": full_25,
                    "next_token": "tok-25",
                }),
            ),
            Forced::Status(
                200,
                json!({
                    "success": true,
                    "total_instances": 26,
                    "instances_found": 1,
                    "instances": [{ "id": 26 }],
                    "next_token": null,
                }),
            ),
        ],
    );
    let error = block_on(client.list_instances()).unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::InvalidResponse);

    // repeated next_token is rejected
    harness.api.borrow_mut().forced.insert(
        "GET /api/v1/instances/".to_owned(),
        vec![
            Forced::Status(
                200,
                json!({
                    "success": true,
                    "total_instances": 2,
                    "instances_found": 1,
                    "instances": [{ "id": 1 }],
                    "next_token": "loop",
                }),
            ),
            Forced::Status(
                200,
                json!({
                    "success": true,
                    "total_instances": 2,
                    "instances_found": 1,
                    "instances": [{ "id": 2 }],
                    "next_token": "loop",
                }),
            ),
        ],
    );
    let error = block_on(client.list_instances()).unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::InvalidResponse);

    // malformed next_token, missing/invalid counts, or refused pages are rejected
    let broken_pages = [
        json!({ "success": true, "total_instances": 0, "instances_found": 0, "instances": [], "next_token": "" }),
        json!({ "success": true, "total_instances": 0, "instances_found": 0, "instances": [], "next_token": 123 }),
        json!({ "success": true, "total_instances": 1, "instances": [{ "id": 1 }], "next_token": null }),
        json!({ "success": true, "instances_found": 1, "instances": [{ "id": 1 }], "next_token": null }),
        json!({ "success": true, "total_instances": "1", "instances_found": 1, "instances": [{ "id": 1 }], "next_token": null }),
        json!({ "success": false, "error": "invalid_token", "instances": [] }),
    ];
    for body in broken_pages {
        harness.api.borrow_mut().forced.insert(
            "GET /api/v1/instances/".to_owned(),
            vec![Forced::Status(200, body.clone())],
        );
        let error = block_on(client.list_instances()).unwrap_err();
        assert_eq!(error.code, ProviderErrorCode::InvalidResponse, "{body}");
    }

    // exceeding the page cap is rejected
    let endless: Vec<_> = (0..105)
        .map(|page| {
            Forced::Status(
                200,
                json!({
                    "success": true,
                    "total_instances": 0,
                    "instances_found": 0,
                    "instances": [],
                    "next_token": format!("p-{page}"),
                }),
            )
        })
        .collect();
    harness
        .api
        .borrow_mut()
        .forced
        .insert("GET /api/v1/instances/".to_owned(), endless);
    let error = block_on(client.list_instances()).unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::InvalidResponse);
}
