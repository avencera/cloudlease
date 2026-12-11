//! A fake GCP Compute Engine v1 API and OAuth2 token endpoint: Spot, On-Demand and
//! Flex-start VMs with `requestId` idempotency, multi-zone stockouts (both immediate HTTP 503
//! and async operation errors), queued Flex-start `PENDING` instances, paginated
//! `aggregatedList` with occasional unreachable zones, and asynchronous deletes

use std::{
    cell::RefCell,
    collections::BTreeMap,
    convert::Infallible,
    rc::{Rc, Weak},
    sync::OnceLock,
    time::Duration,
};

use cloudlease_core::{
    ids::{Generation, OwnerId, ResourceId},
    sweep::Inventory,
    tags::{ManagedTags, OwnerTags, TagMatch},
};
use cloudlease_machines::provider::{GcpStatusProvider, MachineKind};
use cloudlease_provider::{
    error::ProviderResult,
    gcp::{
        Gcp, GcpClient, GcpClientOptions, GcpInstanceSpec, GcpKind, GcpProjectId,
        GcpServiceAccountEmail, GcpServiceAccountKey,
    },
    http::{
        HttpMethod, HttpRequest, HttpResponse, HttpTransport, LocalFuture, Runtime, TransportError,
    },
    provider::{CloudProvider, Presence},
};
use rsa::{
    PrivateKey,
    pkcs8::{EncodePrivateKey, LineEnding},
    rand_core::{TryCryptoRng, TryRng},
};
use serde_json::{Value, json};
use sha2::Digest;
use url::Url;

use crate::{
    cloud::{Resource, scheme},
    http::{FakeApi, SimHttp, SimRuntime, respond},
    world::{Health, Sim, World, secs},
};

/// The one pinned GCP project the simulated app launches in and sweeps
pub(crate) const PROJECT: &str = "sim-gcp-project";

/// The pinned Worker service account email
pub(crate) const ACCOUNT: &str = "cloudlease@sim-gcp-project.iam.gserviceaccount.com";

/// The zero-privilege VM runtime service account email
pub(crate) const VM_ACCOUNT: &str = "cloudlease-vm@sim-gcp-project.iam.gserviceaccount.com";

/// The Compute Engine base URL the simulated adapter is configured with
pub(crate) const API_URL: &str = "https://compute.gcp.test/";

/// The OAuth2 token endpoint the simulated adapter is configured with
pub(crate) const TOKEN_URL: &str = "https://oauth2.gcp.test/token";

const TOKEN_LIFETIME_SECS: u64 = 3_600;
const TOKEN_PREFIX: &str = "sim-gcp-";
const PAGE_SIZE: usize = 5;

/// Deterministic RNG for the test-only RSA key so simulations never touch host entropy
struct FixedRng(u64);

impl TryRng for FixedRng {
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

impl TryCryptoRng for FixedRng {}

fn sim_key() -> &'static GcpServiceAccountKey {
    static KEY: OnceLock<GcpServiceAccountKey> = OnceLock::new();
    KEY.get_or_init(|| {
        let private = PrivateKey::new(&mut FixedRng(42), 2048).expect("2048-bit RSA test key");
        let pem = private
            .to_pkcs8_pem(LineEnding::LF)
            .expect("PEM encodes")
            .to_string();
        let raw = json!({
            "type": "service_account",
            "project_id": PROJECT,
            "private_key_id": "0123456789abcdef",
            "private_key": pem,
            "client_email": ACCOUNT,
            "client_id": "100000000000000000001",
            "auth_uri": "https://accounts.google.com/o/oauth2/auth",
            "token_uri": TOKEN_URL,
        })
        .to_string();
        GcpServiceAccountKey::from_json(&raw).expect("valid simulated GCP key")
    })
}

/// Weak-referenced HTTP transport so cached GCP clients inside [`World`] never form an `Rc` cycle
#[derive(Clone)]
pub(crate) struct WeakSimHttp {
    sim: Weak<RefCell<World>>,
    api: Rc<dyn FakeApi>,
    owner: Option<OwnerId>,
}

impl HttpTransport for WeakSimHttp {
    fn send(&self, request: HttpRequest) -> LocalFuture<'_, Result<HttpResponse, TransportError>> {
        let http = SimHttp {
            sim: self
                .sim
                .upgrade()
                .expect("sim world must stay alive during GCP HTTP call"),
            api: self.api.clone(),
            owner: self.owner.clone(),
        };
        Box::pin(async move { http.send(request).await })
    }
}

/// Weak-referenced runtime so cached GCP clients inside [`World`] never form an `Rc` cycle
#[derive(Clone)]
pub(crate) struct WeakSimRuntime {
    sim: Weak<RefCell<World>>,
}

impl Runtime for WeakSimRuntime {
    fn now_millis(&self) -> u64 {
        let runtime = SimRuntime {
            sim: self
                .sim
                .upgrade()
                .expect("sim world must stay alive during GCP runtime call"),
        };
        runtime.now_millis()
    }

    fn sleep(&self, duration: Duration) -> LocalFuture<'_, ()> {
        let runtime = SimRuntime {
            sim: self
                .sim
                .upgrade()
                .expect("sim world must stay alive during GCP sleep"),
        };
        Box::pin(async move { runtime.sleep(duration).await })
    }

    fn random_u64(&self) -> u64 {
        let runtime = SimRuntime {
            sim: self
                .sim
                .upgrade()
                .expect("sim world must stay alive during GCP rng call"),
        };
        runtime.random_u64()
    }
}

/// Builds the real GCP Compute Engine adapter over any simulated transport and runtime
pub(crate) fn provider<T: HttpTransport, R: Runtime>(http: T, runtime: R) -> Gcp<T, R> {
    let project = GcpProjectId::parse(PROJECT).expect("valid project");
    let account = GcpServiceAccountEmail::parse(ACCOUNT).expect("valid account");
    let options = GcpClientOptions::new(sim_key().clone(), project, Some(&account))
        .and_then(|options| options.with_base_url(Url::parse(API_URL).expect("a URL")))
        .and_then(|options| options.with_token_endpoint(TOKEN_URL))
        .expect("valid GCP client options");
    let client = GcpClient::new(options, http, runtime);

    Gcp::new(client, scheme())
}

/// Shared handle to a live isolate's GCP adapter so its OAuth2 token cache persists across
/// calls until expiry or an object reset, avoiding an RS256 signature on every simulated call
#[derive(Clone)]
pub(crate) struct SharedGcp(Rc<Gcp<WeakSimHttp, WeakSimRuntime>>);

impl CloudProvider for SharedGcp {
    type Spec = GcpInstanceSpec;
    type Kind = GcpKind;
    type Trust = <Gcp<WeakSimHttp, WeakSimRuntime> as CloudProvider>::Trust;

    async fn create(&self, owner: &OwnerTags, spec: &Self::Spec) -> ProviderResult<ResourceId> {
        self.0.create(owner, spec).await
    }

    async fn presence(&self, kind: Self::Kind, id: &ResourceId) -> ProviderResult<Presence> {
        self.0.presence(kind, id).await
    }

    async fn find(
        &self,
        owner: &OwnerId,
        generation: Generation,
        kind: Self::Kind,
    ) -> ProviderResult<Vec<ResourceId>> {
        self.0.find(owner, generation, kind).await
    }

    async fn inventory(&self) -> ProviderResult<Inventory<Self::Kind>> {
        self.0.inventory().await
    }

    async fn delete(&self, kind: Self::Kind, id: &ResourceId) -> ProviderResult<()> {
        self.0.delete(kind, id).await
    }
}

impl GcpStatusProvider for SharedGcp {
    async fn is_instance_live(&self, id: &ResourceId) -> ProviderResult<bool> {
        self.0.is_instance_live(id).await
    }
}

/// Returns the cached GCP adapter for `owner` (or the sweep when `None`), building it once
/// per live isolate
pub(crate) fn cached_provider(sim: &Sim, owner: Option<&OwnerId>) -> SharedGcp {
    let key = owner.cloned();
    if let Some(existing) = sim.borrow().gcp_clients.get(&key) {
        return existing.clone();
    }
    let built = SharedGcp(Rc::new(provider(
        WeakSimHttp {
            sim: Rc::downgrade(sim),
            api: Rc::new(GcpApi),
            owner: owner.cloned(),
        },
        WeakSimRuntime {
            sim: Rc::downgrade(sim),
        },
    )));
    sim.borrow_mut().gcp_clients.insert(key, built.clone());
    built
}

/// The fake GCP Compute Engine + OAuth2 API
pub(crate) struct GcpApi;

impl FakeApi for GcpApi {
    fn name(&self) -> &'static str {
        "gcp"
    }

    fn creates(&self, request: &HttpRequest) -> bool {
        request.method == HttpMethod::Post && request.url.path().ends_with("/instances")
    }

    fn serve(&self, world: &mut World, request: &HttpRequest, sent: u64) -> HttpResponse {
        if request.url.as_str() == TOKEN_URL {
            return issue_token(world);
        }
        if !authorized(world, request) {
            return gcp_error(401, "authError", "Invalid Credentials");
        }

        let path = request.url.path().trim_start_matches('/').to_owned();
        let prefix = format!("compute/v1/projects/{PROJECT}/");
        let rest = path
            .strip_prefix(&prefix)
            .unwrap_or_else(|| panic!("gcp request left pinned project {PROJECT}: {path}"));
        let segments: Vec<&str> = rest.split('/').collect();
        match (request.method, segments.as_slice()) {
            (HttpMethod::Post, ["zones", zone, "instances"]) => insert(world, request, zone),
            (HttpMethod::Get, ["zones", zone, "operations", name]) => get_operation(zone, name),
            (HttpMethod::Get, ["zones", zone, "instances", name]) => {
                get_instance(world, zone, name)
            }
            (HttpMethod::Delete, ["zones", zone, "instances", name]) => {
                delete_instance(world, zone, name)
            }
            (HttpMethod::Get, ["aggregated", "instances"]) => aggregated_list(world, request, sent),
            _ => gcp_error(404, "notFound", "no route"),
        }
    }

    fn error_body(&self, status: u16) -> Vec<u8> {
        let reason = match status {
            429 => "rateLimitExceeded",
            503 => "backendError",
            _ => "internalError",
        };
        serde_json::to_vec(&json!({
            "error": {
                "code": status,
                "message": format!("sim: {status}"),
                "errors": [{ "domain": "global", "reason": reason, "message": format!("sim: {status}") }]
            }
        }))
        .expect("JSON encodes")
    }
}

fn issue_token(world: &World) -> HttpResponse {
    let expires = world.now + secs(TOKEN_LIFETIME_SECS);
    respond(
        200,
        &json!({
            "access_token": format!("{TOKEN_PREFIX}{expires}"),
            "expires_in": TOKEN_LIFETIME_SECS,
            "token_type": "Bearer",
        }),
    )
}

fn authorized(world: &World, request: &HttpRequest) -> bool {
    request
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .and_then(|(_, value)| value.strip_prefix("Bearer "))
        .and_then(|token| token.strip_prefix(TOKEN_PREFIX))
        .and_then(|expires| expires.parse::<u64>().ok())
        .is_some_and(|expires| world.now < expires)
}

fn gcp_error(status: u16, reason: &str, message: &str) -> HttpResponse {
    respond(
        status,
        &json!({
            "error": {
                "code": status,
                "message": message,
                "errors": [{ "domain": "global", "reason": reason, "message": message }],
            }
        }),
    )
}

fn is_gcp(resource: &Resource) -> bool {
    resource.tags.kind == MachineKind::GcpInstance
}

fn instance_id(zone: &str, name: &str) -> Option<ResourceId> {
    ResourceId::parse(format!("{zone}__{name}")).ok()
}

/// Computes the simulated Compute Engine instance status at `now`
pub(crate) fn instance_status(now: u64, wire: &Value) -> &'static str {
    if wire["queue_expired_at"]
        .as_u64()
        .is_some_and(|at| now >= at)
    {
        "TERMINATED"
    } else if wire["ready_at"].as_u64().is_some_and(|at| now < at)
        || wire["queue_expired_at"].as_u64().is_some()
    {
        "PENDING"
    } else {
        "RUNNING"
    }
}

fn render_instance(now: u64, wire: &Value) -> Value {
    let zone = wire["zone"].as_str().unwrap_or_default();
    let name = wire["name"].as_str().unwrap_or_default();
    json!({
        "kind": "compute#instance",
        "name": name,
        "zone": format!("{API_URL}compute/v1/projects/{PROJECT}/zones/{zone}"),
        "status": instance_status(now, wire),
        "machineType": format!("{API_URL}compute/v1/projects/{PROJECT}/zones/{zone}/machineTypes/{}", wire["machineType"].as_str().unwrap_or_default()),
        "labels": wire["labels"],
        "scheduling": { "provisioningModel": wire["provisioningModel"] },
    })
}

fn insert(world: &mut World, request: &HttpRequest, zone: &str) -> HttpResponse {
    let request_id = request
        .url
        .query_pairs()
        .find(|(key, _)| key == "requestId")
        .map(|(_, value)| value.into_owned())
        .expect("every GCP insert carries a requestId");
    let token_key = format!("gcp:{zone}:{request_id}");
    if let Some(previous) = world.cloud.client_tokens.get(&token_key) {
        let status = serde_json::from_slice::<Value>(previous)
            .ok()
            .and_then(|v| v["error"]["code"].as_u64())
            .and_then(|code| u16::try_from(code).ok())
            .unwrap_or(200);
        return HttpResponse {
            status,
            headers: Vec::new(),
            body: previous.clone(),
        };
    }

    let body: Value = serde_json::from_slice(request.body.as_deref().unwrap_or_default())
        .expect("the GCP adapter sends a JSON body");
    check_insert_invariants(world, &body);

    let labels = body["labels"].as_object().expect("GCP insert sends labels");
    let pairs: Vec<(String, String)> = labels
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
        .collect();
    let TagMatch::Managed(managed) = scheme().classify_pairs::<GcpKind>(&pairs) else {
        panic!("the GCP adapter labeled an instance the scheme does not recognize: {pairs:?}");
    };

    let name = body["name"].as_str().expect("instance name").to_owned();
    let id = instance_id(zone, &name).expect("valid GCP resource ID");
    if world
        .cloud
        .resources
        .get(&id)
        .is_some_and(|resource| resource.is_readable(world.now))
    {
        return gcp_error(409, "alreadyExists", "The resource already exists");
    }

    if world.refuses_stock() {
        world.log(format!("gcp: stockout in {zone} for {name}"));
        let response = if world.rng.chance(500) {
            gcp_error(
                503,
                "ZONE_RESOURCE_POOL_EXHAUSTED",
                &format!("no capacity in {zone}"),
            )
        } else {
            let op_name = format!("op-stockout-{}", world.cloud.next_number());
            respond(
                200,
                &json!({
                    "kind": "compute#operation",
                    "name": op_name,
                    "zone": format!("{API_URL}compute/v1/projects/{PROJECT}/zones/{zone}"),
                    "operationType": "insert",
                    "status": "RUNNING",
                }),
            )
        };
        world
            .cloud
            .client_tokens
            .insert(token_key, response.body.clone());
        return response;
    }

    let provisioning = body["scheduling"]["provisioningModel"]
        .as_str()
        .unwrap_or("STANDARD")
        .to_owned();
    let queue_secs = (provisioning == "FLEX_START")
        .then(|| {
            body["params"]["requestValidForDuration"]["seconds"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
        })
        .flatten()
        .unwrap_or(0);
    let queued = queue_secs > 0;
    let (ready_at, queue_expired_at) = if queued {
        // in faulty runs, occasionally let a queued Flex-start request time out without
        // capacity so it transitions PENDING -> TERMINATED and exercises interruption cleanup
        if world.http_faults && world.rng.chance(100) {
            (None, Some(world.now + secs(queue_secs)))
        } else {
            let max_wait = queue_secs.clamp(30, 240);
            let wait = world.rng.range(secs(30), secs(max_wait));
            (Some(world.now + wait), None)
        }
    } else {
        (None, None)
    };
    let machine_type = body["machineType"]
        .as_str()
        .and_then(|s| s.rsplit('/').next())
        .unwrap_or("n2-standard-4")
        .to_owned();

    let wire = json!({
        "name": name,
        "zone": zone,
        "ready_at": ready_at,
        "queue_expired_at": queue_expired_at,
        "machineType": machine_type,
        "labels": body["labels"],
        "provisioningModel": provisioning,
    });
    let tags = ManagedTags {
        owner: managed.owner,
        generation: managed.generation,
        kind: managed.kind.into(),
        ceiling: managed.ceiling,
    };
    let resource = world.new_resource(tags, wire, false);
    world.cloud.add(id.clone(), resource);
    world.log(format!("gcp: instance {id} created ({provisioning})"));

    let op_name = if queued {
        format!("op-queued-{}", world.cloud.next_number())
    } else {
        format!("op-done-{}", world.cloud.next_number())
    };
    let response = respond(
        200,
        &json!({
            "kind": "compute#operation",
            "name": op_name,
            "zone": format!("{API_URL}compute/v1/projects/{PROJECT}/zones/{zone}"),
            "operationType": "insert",
            "status": if queued { "RUNNING" } else { "DONE" },
        }),
    );
    world
        .cloud
        .client_tokens
        .insert(token_key, response.body.clone());
    response
}

fn check_insert_invariants(world: &mut World, body: &Value) {
    let disks = body["disks"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if disks.iter().any(|disk| disk["autoDelete"] != json!(true)) {
        world
            .violations
            .push("gcp: disk created without autoDelete=true".to_owned());
    }
    if body["scheduling"]["automaticRestart"] != json!(false)
        || body["scheduling"]["onHostMaintenance"] != json!("TERMINATE")
    {
        world.violations.push(
            "gcp: scheduling missing automaticRestart=false or onHostMaintenance=TERMINATE"
                .to_owned(),
        );
    }
    let service_accounts = body["serviceAccounts"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for account in service_accounts {
        if account["scopes"] != json!([]) {
            world
                .violations
                .push("gcp: VM service account granted non-empty OAuth scopes".to_owned());
        }
    }
}

fn get_operation(zone: &str, name: &str) -> HttpResponse {
    if name.starts_with("op-stockout-") {
        return respond(
            200,
            &json!({
                "kind": "compute#operation",
                "name": name,
                "zone": format!("{API_URL}compute/v1/projects/{PROJECT}/zones/{zone}"),
                "operationType": "insert",
                "status": "DONE",
                "httpErrorStatusCode": 503,
                "error": {
                    "errors": [{
                        "code": "ZONE_RESOURCE_POOL_EXHAUSTED",
                        "message": format!("no capacity in {zone}"),
                    }]
                }
            }),
        );
    }
    if name.starts_with("op-queued-") {
        return respond(
            200,
            &json!({
                "kind": "compute#operation",
                "name": name,
                "zone": format!("{API_URL}compute/v1/projects/{PROJECT}/zones/{zone}"),
                "operationType": "insert",
                "status": "RUNNING",
            }),
        );
    }
    respond(
        200,
        &json!({
            "kind": "compute#operation",
            "name": name,
            "zone": format!("{API_URL}compute/v1/projects/{PROJECT}/zones/{zone}"),
            "operationType": "insert",
            "status": "DONE",
        }),
    )
}

fn get_instance(world: &World, zone: &str, name: &str) -> HttpResponse {
    let found = instance_id(zone, name).and_then(|id| {
        let resource = world.cloud.resources.get(&id)?;
        (is_gcp(resource) && resource.is_readable(world.now))
            .then(|| render_instance(world.now, &resource.wire))
    });
    match found {
        Some(instance) => respond(200, &instance),
        None => gcp_error(404, "notFound", "The resource was not found"),
    }
}

fn delete_instance(world: &mut World, zone: &str, name: &str) -> HttpResponse {
    let Some(id) = instance_id(zone, name) else {
        return gcp_error(404, "notFound", "The resource was not found");
    };
    let readable = world
        .cloud
        .resources
        .get(&id)
        .is_some_and(|resource| is_gcp(resource) && resource.is_readable(world.now));
    if !readable {
        return gcp_error(404, "notFound", "The resource was not found");
    }
    world.start_delete(&id);
    world.log(format!("gcp: instance {id} deleting"));
    respond(
        200,
        &json!({
            "kind": "compute#operation",
            "name": format!("op-delete-{}", world.cloud.next_number()),
            "status": "RUNNING",
        }),
    )
}

fn aggregated_list(world: &mut World, request: &HttpRequest, sent: u64) -> HttpResponse {
    let snapshot = world.snapshot_at(sent);
    let start: usize = request
        .url
        .query_pairs()
        .find(|(key, _)| key == "pageToken")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);

    // in degraded weather, occasionally report an unreachable zone so the sweep exercises
    // fail-closed inventory handling
    if world.http_faults && world.health == Health::Degraded && world.rng.chance(150) {
        return respond(
            200,
            &json!({
                "kind": "compute#instanceAggregatedList",
                "items": {},
                "unreachables": ["zones/us-west4-a"],
            }),
        );
    }

    let all: Vec<Value> = world
        .cloud
        .resources
        .values()
        .filter(|resource| is_gcp(resource) && resource.is_listed(snapshot))
        .map(|resource| render_instance(snapshot, &resource.wire))
        .collect();
    let end = (start + PAGE_SIZE).min(all.len());
    let mut items: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for instance in &all[start.min(all.len())..end] {
        let zone = instance["zone"]
            .as_str()
            .and_then(|s| s.rsplit('/').next())
            .unwrap_or("us-central1-a");
        items
            .entry(format!("zones/{zone}"))
            .or_default()
            .push(instance.clone());
    }
    let mut items_map = serde_json::Map::new();
    for (scope, instances) in items {
        items_map.insert(scope, json!({ "instances": instances }));
    }
    let mut body = json!({
        "kind": "compute#instanceAggregatedList",
        "items": items_map,
    });
    if end < all.len() {
        body["nextPageToken"] = json!(end.to_string());
    }
    respond(200, &body)
}

#[cfg(test)]
mod tests {
    use std::{rc::Rc, time::Duration};

    use cloudlease_core::{
        ids::{Generation, OwnerId, ResourceId},
        tags::{Ceiling, OwnerTags},
        time::UnixMillis,
    };
    use cloudlease_machines::provider::{MachineKind, MachineLiveness, MachineSpec};
    use cloudlease_provider::{
        gcp::{
            GcpBootDisk, GcpDiskType, GcpFlexQueue, GcpImageRef, GcpInstanceSpec, GcpMachineType,
            GcpNetworkConfig, GcpNetworkName, GcpProvisioningModel, GcpServiceAccountEmail,
            GcpStartupScript, GcpZone, GcpZones,
        },
        provider::{CloudProvider, Presence},
    };

    use super::{GcpApi, VM_ACCOUNT, provider};
    use crate::{
        Faults,
        api::providers,
        http::{SimHttp, SimRuntime},
        test_support::{block_on, world},
        world::{Health, Sim, mins, secs},
    };

    fn owner(sim: &Sim) -> OwnerTags {
        let ceiling = sim.borrow().now + secs(7_200);
        OwnerTags {
            owner: OwnerId::parse("run-1").unwrap(),
            generation: Generation::FIRST,
            ceiling: Some(Ceiling::at_or_before(UnixMillis::new(ceiling).unwrap())),
        }
    }

    fn spec(provisioning: GcpProvisioningModel, zones: &[&str]) -> MachineSpec {
        let gcp_zones =
            GcpZones::new(zones.iter().map(|z| GcpZone::parse(*z).unwrap()).collect()).unwrap();
        let instance = GcpInstanceSpec {
            zones: gcp_zones,
            machine_type: GcpMachineType::parse("n2-standard-4").unwrap(),
            provisioning,
            source_image: GcpImageRef::parse(
                "projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64",
            )
            .unwrap(),
            boot_disk: GcpBootDisk::new(50, GcpDiskType::PdBalanced).unwrap(),
            local_ssd_count: 0,
            accelerators: Vec::new(),
            network: GcpNetworkConfig {
                network: GcpNetworkName::parse("cloudlease-machines").unwrap(),
                subnetwork: None,
                assign_public_ip: true,
                gvnic: false,
            },
            vm_service_account: Some(GcpServiceAccountEmail::parse(VM_ACCOUNT).unwrap()),
            startup_script: GcpStartupScript::parse("#!/bin/sh\n").unwrap(),
        };

        MachineSpec::Gcp(Box::new(instance))
    }

    fn instances(sim: &Sim) -> Vec<ResourceId> {
        sim.borrow()
            .cloud
            .resources
            .iter()
            .filter(|(_, resource)| resource.tags.kind == MachineKind::GcpInstance)
            .map(|(id, _)| id.clone())
            .collect()
    }

    #[test]
    fn an_instance_round_trips_through_the_real_adapter() {
        let sim = world(1, Faults::default());
        let providers = providers(&sim, None);
        let owner = owner(&sim);
        let gcp_spec = spec(GcpProvisioningModel::Spot, &["us-central1-a", "us-east1-b"]);

        let id = block_on(&sim, providers.create(&owner, &gcp_spec)).unwrap();
        assert!(id.as_str().contains("__sim-"), "{id}");
        assert_eq!(instances(&sim), vec![id.clone()]);
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::GcpInstance, &id)).unwrap(),
            Presence::Present
        );

        // repeating the same owner + generation derives the same requestId and returns the
        // first instance without creating a twin
        let again = block_on(&sim, providers.create(&owner, &gcp_spec)).unwrap();
        assert_eq!(again, id);
        assert_eq!(instances(&sim), vec![id.clone()]);

        // past the list lag, tag search and inventory both see it
        sim.borrow_mut().now += mins(2);
        let found = block_on(
            &sim,
            providers.find(&owner.owner, owner.generation, MachineKind::GcpInstance),
        )
        .unwrap();
        assert_eq!(found, vec![id.clone()]);
        let inventory = block_on(&sim, providers.inventory()).unwrap();
        assert_eq!(inventory.managed.len(), 1);
        assert_eq!(inventory.managed[0].id, id);
        assert_eq!(inventory.managed[0].tags.kind, MachineKind::GcpInstance);
        assert!(inventory.unrecognized.is_empty());

        block_on(&sim, providers.delete(MachineKind::GcpInstance, &id)).unwrap();
        sim.borrow_mut().now += mins(6);
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::GcpInstance, &id)).unwrap(),
            Presence::Absent
        );
        let inventory = block_on(&sim, providers.inventory()).unwrap();
        assert!(inventory.managed.is_empty());
        assert!(sim.borrow().violations.is_empty());
    }

    #[test]
    fn queued_flex_start_starts_pending_then_runs_or_terminates() {
        let sim = world(2, Faults::default());
        let providers = providers(&sim, None);
        let owner = owner(&sim);
        let queue = GcpFlexQueue::new(Duration::from_secs(300)).unwrap();

        let id = block_on(
            &sim,
            providers.create(
                &owner,
                &spec(GcpProvisioningModel::FlexStart(queue), &["us-central1-a"]),
            ),
        )
        .unwrap();
        let now = sim.borrow().now;
        assert_eq!(
            super::instance_status(now, &sim.borrow().cloud.resources.get(&id).unwrap().wire),
            "PENDING"
        );
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::GcpInstance, &id)).unwrap(),
            Presence::Present
        );
        assert!(
            block_on(
                &sim,
                providers.is_machine_live(MachineKind::GcpInstance, &id)
            )
            .unwrap()
        );

        // once capacity arrives, the VM enters RUNNING
        let ready_at = sim.borrow().cloud.resources.get(&id).unwrap().wire["ready_at"]
            .as_u64()
            .expect("queued VM has ready_at");
        sim.borrow_mut().now = ready_at;
        assert_eq!(
            super::instance_status(
                ready_at,
                &sim.borrow().cloud.resources.get(&id).unwrap().wire
            ),
            "RUNNING"
        );
        assert!(
            block_on(
                &sim,
                providers.is_machine_live(MachineKind::GcpInstance, &id)
            )
            .unwrap()
        );

        // if a VM transitions to TERMINATED (e.g. queue timeout or host maintenance), presence
        // still reports Present so cleanup waits for disk deletion, while liveness reports false
        // so the lease ends as interrupted right away
        let expired_at = ready_at + secs(60);
        sim.borrow_mut().cloud.resources.get_mut(&id).unwrap().wire["queue_expired_at"] =
            serde_json::json!(expired_at);
        sim.borrow_mut().now = expired_at;
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::GcpInstance, &id)).unwrap(),
            Presence::Present
        );
        assert!(
            !block_on(
                &sim,
                providers.is_machine_live(MachineKind::GcpInstance, &id)
            )
            .unwrap()
        );
    }

    #[test]
    fn unreachable_zones_in_degraded_weather_fail_inventory_closed() {
        let sim = world(3, Faults::default());
        {
            let mut w = sim.borrow_mut();
            w.http_faults = true;
            w.health = Health::Degraded;
        }
        let gcp = provider(
            SimHttp {
                sim: sim.clone(),
                api: Rc::new(GcpApi),
                owner: None,
            },
            SimRuntime { sim: sim.clone() },
        );

        let saw_error = (0..50).any(|_| block_on(&sim, gcp.inventory()).is_err());
        assert!(
            saw_error,
            "expected at least one fail-closed unreachable inventory"
        );
    }
}
