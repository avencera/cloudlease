//! A fake EC2 Query API: instant Spot fleets that replay their client token, instances read
//! by ID and listed by tag in pages, terminated asynchronously and still described for an
//! hour after, and the untagged one-time Spot requests behind them
//!
//! Every answer is EC2's XML. The SigV4 signature the adapter adds is not checked.

use std::collections::BTreeMap;

use cloudlease_core::{
    ids::{Generation, OwnerId, ResourceId},
    sweep::Inventory,
    tags::{ManagedTags, OwnerTags, TagMatch},
};
use cloudlease_machines::provider::MachineKind;
use cloudlease_provider::{
    aws::{
        Aws, AwsCredentials, AwsInstance, AwsKind, AwsRegion, AwsRegions, AwsSpotProvider,
        Ec2Client, Ec2ClientOptions, LaunchedInstance, NAME_TAG_KEY, RegionalSpec, SpotPricePoint,
        SpotPriceQuery,
    },
    error::ProviderResult,
    http::{HttpRequest, HttpResponse},
    provider::{CloudProvider, Presence},
    trust::Trusted,
};
use serde_json::{Value, json};
use url::{Url, form_urlencoded};

use crate::{
    cloud::{Resource, scheme},
    http::{FakeApi, SimHttp, SimRuntime},
    world::{World, mins, secs},
};

/// The one region the simulated app launches in and sweeps
pub(crate) const REGION: &str = "us-east-1";

/// The EC2 endpoint the simulated adapter is configured with
pub(crate) const ENDPOINT: &str = "https://ec2.us-east-1.amazonaws.test/";

/// The page size of instance lists, small so the adapter follows `nextToken`
const PAGE_SIZE: usize = 5;

/// How long EC2 keeps describing a terminated instance, about an hour
const TERMINATED_SHOWN: u64 = mins(60);

/// How long a new instance stays `pending` before it is `running`
const BOOTING: u64 = secs(15);

/// The launch template's security group, which the fake reports on every instance
const SECURITY_GROUP: &str = "sg-0123456789abcdef0";

/// The prefix of the tag keys EC2 adds itself and no caller may set
const AWS_TAG_PREFIX: &str = "aws:";

/// The fake EC2 API of [`REGION`]
pub(crate) struct Ec2Api;

impl FakeApi for Ec2Api {
    fn name(&self) -> &'static str {
        "ec2"
    }

    fn creates(&self, request: &HttpRequest) -> bool {
        Params::parse(request).get("Action") == Some("CreateFleet")
    }

    fn serve(&self, world: &mut World, request: &HttpRequest, sent: u64) -> HttpResponse {
        let params = Params::parse(request);
        match params.get("Action").unwrap_or_default() {
            "CreateFleet" => create_fleet(world, &params),
            "DescribeInstances" if params.get("InstanceId.1").is_some() => {
                describe_by_id(world, &params)
            }
            "DescribeInstances" => list(world, &params, sent),
            "TerminateInstances" => terminate(world, &params),
            "DescribeSpotInstanceRequests" => describe_spot_requests(world, &params),
            "CancelSpotInstanceRequests" => cancel_spot_requests(world, &params),
            "DescribeSpotPriceHistory" => spot_price_history(world, &params),
            action => error(
                400,
                "InvalidAction",
                &format!("The action {action} is not valid for this web service."),
            ),
        }
    }

    fn error_body(&self, status: u16) -> Vec<u8> {
        let (code, message) = match status {
            429 => ("RequestLimitExceeded", "Request limit exceeded."),
            503 => (
                "Unavailable",
                "The service is unavailable. Please try again shortly.",
            ),
            _ => ("InternalError", "An internal error has occurred."),
        };

        error_document(code, message)
    }
}

/// The simulated app's AWS provider: [`REGION`] alone, over [`SimHttp`] and [`Ec2Api`],
/// combined through [`AwsRegions`] as the Worker combines its regions
pub(crate) struct SimAws {
    region: AwsRegion,
    aws: Aws<Ec2Client<SimHttp, SimRuntime>>,
}

impl SimAws {
    /// Builds the adapter against [`ENDPOINT`] with dummy credentials, which the fake
    /// never checks
    pub(crate) fn new(http: SimHttp, runtime: SimRuntime) -> Self {
        let region = AwsRegion::parse(REGION).expect("a valid region");
        let credentials =
            AwsCredentials::new("SIMACCESSKEY", "sim-secret", None).expect("valid credentials");
        let options = Ec2ClientOptions::new(credentials, region.clone())
            .and_then(|options| options.with_endpoint(Url::parse(ENDPOINT).expect("a URL")))
            .expect("valid EC2 options");
        let client = Ec2Client::new(options, http, runtime).expect("a valid EC2 client");

        Self {
            region,
            aws: Aws::new(client, scheme()),
        }
    }

    fn regions(&self) -> ProviderResult<AwsRegions<'_, Ec2Client<SimHttp, SimRuntime>>> {
        AwsRegions::new([(self.region.clone(), &self.aws)])
    }
}

impl CloudProvider for SimAws {
    type Trust = Trusted;
    type Kind = AwsKind;
    type Spec = RegionalSpec;

    async fn create(&self, owner: &OwnerTags, spec: &RegionalSpec) -> ProviderResult<ResourceId> {
        self.regions()?.create(owner, spec).await
    }

    async fn delete(&self, kind: AwsKind, id: &ResourceId) -> ProviderResult<()> {
        self.regions()?.delete(kind, id).await
    }

    async fn presence(&self, kind: AwsKind, id: &ResourceId) -> ProviderResult<Presence> {
        self.regions()?.presence(kind, id).await
    }

    async fn find(
        &self,
        owner: &OwnerId,
        generation: Generation,
        kind: AwsKind,
    ) -> ProviderResult<Vec<ResourceId>> {
        self.regions()?.find(owner, generation, kind).await
    }

    async fn inventory(&self) -> ProviderResult<Inventory<AwsKind>> {
        self.regions()?.inventory().await
    }
}

impl AwsSpotProvider for SimAws {
    async fn launch(
        &self,
        owner: &OwnerTags,
        spec: &RegionalSpec,
    ) -> ProviderResult<LaunchedInstance> {
        self.regions()?.launch(owner, spec).await
    }

    async fn describe_spot_price_history(
        &self,
        region: &AwsRegion,
        query: SpotPriceQuery,
    ) -> ProviderResult<Vec<SpotPricePoint>> {
        self.regions()?
            .describe_spot_price_history(region, query)
            .await
    }

    async fn describe_instance(
        &self,
        region: &AwsRegion,
        id: &ResourceId,
    ) -> ProviderResult<AwsInstance> {
        self.regions()?.describe_instance(region, id).await
    }
}

/// The form parameters of one EC2 Query request
struct Params(BTreeMap<String, String>);

impl Params {
    fn parse(request: &HttpRequest) -> Self {
        Self(
            form_urlencoded::parse(request.body.as_deref().unwrap_or_default())
                .into_owned()
                .collect(),
        )
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// The values of a numbered list such as `InstanceId.1`, `InstanceId.2`, …
    fn list(&self, prefix: &str) -> Vec<&str> {
        (1..)
            .map_while(|index| self.get(&format!("{prefix}.{index}")))
            .collect()
    }

    /// The key and value tags a `TagSpecification` gives one resource type
    fn tags_for(&self, resource_type: &str) -> Vec<(String, String)> {
        let Some(prefix) = (1..)
            .map(|index| format!("TagSpecification.{index}"))
            .take_while(|prefix| self.get(&format!("{prefix}.ResourceType")).is_some())
            .find(|prefix| self.get(&format!("{prefix}.ResourceType")) == Some(resource_type))
        else {
            return Vec::new();
        };

        (1..)
            .map_while(|index| {
                let key = self.get(&format!("{prefix}.Tag.{index}.Key"))?;
                let value = self.get(&format!("{prefix}.Tag.{index}.Value"))?;
                Some((key.to_owned(), value.to_owned()))
            })
            .collect()
    }
}

/// One Spot pool a fleet offers: an override of its launch template
struct Pool {
    /// The instance type
    instance_type: String,
    /// The Availability Zone
    zone: String,
    /// The subnet in the zone
    subnet: String,
    /// The AMI of the type's architecture
    image: String,
    /// The AMI's root device, which the root volume mapping names
    root_device: String,
}

impl Pool {
    /// Every override of the fleet's one launch template config, in the order sent
    fn offered(params: &Params) -> Vec<Self> {
        (1..)
            .map_while(|index| {
                let prefix = format!("LaunchTemplateConfigs.1.Overrides.{index}");
                let field = |name: &str| params.get(&format!("{prefix}.{name}")).map(str::to_owned);
                Some(Self {
                    instance_type: field("InstanceType")?,
                    zone: field("AvailabilityZone")?,
                    subnet: field("SubnetId")?,
                    image: field("ImageId")?,
                    root_device: field("BlockDeviceMapping.1.DeviceName")?,
                })
            })
            .collect()
    }

    /// The override as EC2 echoes it in a fleet's instances and errors
    fn overrides(&self) -> String {
        format!(
            "<launchTemplateAndOverrides><overrides><instanceType>{}</instanceType>\
             <availabilityZone>{}</availabilityZone><subnetId>{}</subnetId></overrides>\
             </launchTemplateAndOverrides>",
            escape(&self.instance_type),
            escape(&self.zone),
            escape(&self.subnet),
        )
    }
}

/// Whether a resource of the shared cloud is an EC2 instance, the only kind this fake serves
fn is_instance(resource: &Resource) -> bool {
    resource.tags.kind == MachineKind::AwsInstance
}

/// A string field the fake stored in a resource's wire record
fn text<'a>(wire: &'a Value, field: &str) -> &'a str {
    wire[field]
        .as_str()
        .unwrap_or_else(|| panic!("the fake stores {field} as a string"))
}

/// Every key and value tag of an instance, `Name` and EC2's own `aws:` tags included
fn wire_tags(wire: &Value) -> impl Iterator<Item = (&str, &str)> {
    wire["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|tag| (text(tag, "key"), text(tag, "value")))
}

/// The state EC2 describes an instance in at `at`, or `None` once it describes it no more
///
/// A reclaim ends an instance at once, so it goes straight to `terminated`; a terminate is
/// `shutting-down` until the instance is gone. Only `terminated` reads as absent to the
/// adapter, and not found reads as unseen.
fn state_at(resource: &Resource, at: u64) -> Option<&'static str> {
    match resource.gone_at {
        Some(gone) if gone <= at => (at < gone + TERMINATED_SHOWN).then_some("terminated"),
        _ if resource.wire["terminating"] == true => Some("shutting-down"),
        _ if at < resource.wire["launched_at"].as_u64().unwrap_or_default() + BOOTING => {
            Some("pending")
        }
        _ => Some("running"),
    }
}

/// The instance `id` and its state, when a read by ID at `world.now` finds it
///
/// Unlike [`Resource::is_readable`], this still finds an instance for an hour after it is
/// gone, as `terminated`, since EC2 describes it that long. A read lagging behind a new
/// launch misses it like one long gone.
fn read<'a>(world: &'a World, id: &str) -> Option<(ResourceId, &'a Resource, &'static str)> {
    let id = ResourceId::parse(id).ok()?;
    let resource = world.cloud.resources.get(&id)?;
    if !is_instance(resource) || resource.readable_at > world.now {
        return None;
    }
    let state = state_at(resource, world.now)?;

    Some((id, resource, state))
}

/// Answers an instant `CreateFleet` for one Spot instance
fn create_fleet(world: &mut World, params: &Params) -> HttpResponse {
    let token = params
        .get("ClientToken")
        .expect("the adapter sends a client token")
        .to_owned();
    // EC2 answers a repeated client token with the first answer and acts on nothing, so a
    // retried or duplicated launch never makes a second instance, and a refused one stays
    // refused rather than launching after the adapter was told it failed
    if let Some(body) = world.cloud.client_tokens.get(&token).cloned() {
        world.log(format!("ec2: replayed fleet for client token {token}"));
        return ok(body);
    }

    let pools = Pool::offered(params);
    assert!(!pools.is_empty(), "the adapter offers at least one pool");
    let fleet_id = format!("fleet-{:017x}", world.cloud.next_number());
    let mut errors = String::new();
    let mut launched = String::new();
    // EC2 tries the pools it would pick one after another, so each pool tried may be out of
    // stock, and the first with stock launches
    for pool in &pools {
        if world.refuses_stock() {
            errors.push_str(&format!(
                "<item><errorCode>InsufficientInstanceCapacity</errorCode><errorMessage>There \
                 is no Spot capacity available that matches your request.</errorMessage>{}\
                 <lifecycle>spot</lifecycle></item>",
                pool.overrides()
            ));
            continue;
        }
        let id = launch(world, params, pool, &fleet_id, &token);
        // an instant fleet reports the zone and subnet beside the override too
        launched = format!(
            "<item><instanceIds><item>{id}</item></instanceIds><instanceType>{}</instanceType>\
             <availabilityZone>{}</availabilityZone><subnetId>{}</subnetId>{}\
             <lifecycle>spot</lifecycle></item>",
            escape(&pool.instance_type),
            escape(&pool.zone),
            escape(&pool.subnet),
            pool.overrides()
        );
        break;
    }
    if launched.is_empty() {
        world.log(format!(
            "ec2: fleet {fleet_id} refused for stock in every pool"
        ));
    }

    // a fleet that launched nothing is still HTTP 200, with only errors
    let body = document(
        "CreateFleetResponse",
        &format!(
            "<fleetId>{fleet_id}</fleetId><errorSet>{errors}</errorSet>\
             <fleetInstanceSet>{launched}</fleetInstanceSet>"
        ),
    );
    world.cloud.client_tokens.insert(token, body.clone());

    ok(body)
}

/// Launches one instance in `pool` and records it, with its one-time Spot request
fn launch(
    world: &mut World,
    params: &Params,
    pool: &Pool,
    fleet_id: &str,
    token: &str,
) -> ResourceId {
    let template = "LaunchTemplateConfigs.1.LaunchTemplateSpecification";
    let mut tags = params.tags_for("instance");
    // EC2 adds its own launch template and fleet tags to a fleet's instance
    tags.extend([
        (
            "aws:ec2launchtemplate:id".to_owned(),
            params
                .get(&format!("{template}.LaunchTemplateId"))
                .unwrap_or_default()
                .to_owned(),
        ),
        (
            "aws:ec2launchtemplate:version".to_owned(),
            params
                .get(&format!("{template}.Version"))
                .unwrap_or_default()
                .to_owned(),
        ),
        ("aws:ec2:fleet-id".to_owned(), fleet_id.to_owned()),
    ]);
    let pairs: Vec<(String, String)> = tags
        .iter()
        .filter(|(key, _)| key != NAME_TAG_KEY && !key.starts_with(AWS_TAG_PREFIX))
        .cloned()
        .collect();
    let TagMatch::Managed(managed) = scheme().classify_pairs::<AwsKind>(&pairs) else {
        panic!("the adapter tagged an instance the scheme does not recognize: {pairs:?}");
    };

    let number = world.cloud.next_number();
    let id = ResourceId::parse(format!("i-{number:017x}")).expect("a valid instance ID");
    let wire = json!({
        "client_token": token,
        "fleet_id": fleet_id,
        "spot_request_id": format!("sir-{number:08x}"),
        "volume_id": format!("vol-{number:017x}"),
        "instance_type": pool.instance_type,
        "zone": pool.zone,
        "subnet": pool.subnet,
        "image": pool.image,
        "root_device": pool.root_device,
        "tags": tags
            .iter()
            .map(|(key, value)| json!({ "key": key, "value": value }))
            .collect::<Vec<_>>(),
        "launched_at": world.now,
        "terminating": false,
    });
    let tags = ManagedTags {
        owner: managed.owner,
        generation: managed.generation,
        kind: managed.kind.into(),
        ceiling: managed.ceiling,
    };
    // EC2's reads by ID may miss a new instance, when the world's faults allow it
    let resource = world.new_resource(tags, wire, true);
    world.cloud.add(id.clone(), resource);
    world.log(format!(
        "ec2: instance {id} launched as {} in {}",
        pool.instance_type, pool.zone
    ));

    id
}

/// One instance as `DescribeInstances` reports it, in a reservation of its own
fn instance_xml(id: &ResourceId, wire: &Value, state: &str) -> String {
    let tags: String = wire_tags(wire)
        .map(|(key, value)| {
            format!(
                "<item><key>{}</key><value>{}</value></item>",
                escape(key),
                escape(value)
            )
        })
        .collect();
    let common = format!(
        "<instanceId>{id}</instanceId><instanceState><name>{state}</name></instanceState>\
         <instanceType>{}</instanceType><placement><availabilityZone>{}</availabilityZone>\
         </placement><spotInstanceRequestId>{}</spotInstanceRequestId><tagSet>{tags}</tagSet>",
        escape(text(wire, "instance_type")),
        escape(text(wire, "zone")),
        text(wire, "spot_request_id"),
    );
    // a retiring instance has no network or volume fields, as EC2 describes it
    let live = if matches!(state, "shutting-down" | "terminated") {
        String::new()
    } else {
        format!(
            "<imageId>{}</imageId><subnetId>{}</subnetId><groupSet><item><groupId>\
             {SECURITY_GROUP}</groupId></item></groupSet><instanceLifecycle>spot\
             </instanceLifecycle><metadataOptions><httpTokens>required</httpTokens>\
             </metadataOptions><blockDeviceMapping><item><deviceName>{}</deviceName><ebs>\
             <volumeId>{}</volumeId><status>attached</status></ebs></item>\
             </blockDeviceMapping>",
            escape(text(wire, "image")),
            escape(text(wire, "subnet")),
            escape(text(wire, "root_device")),
            text(wire, "volume_id"),
        )
    };

    format!("<item><instancesSet><item>{common}{live}</item></instancesSet></item>")
}

/// Answers `DescribeInstances` for instance IDs
fn describe_by_id(world: &World, params: &Params) -> HttpResponse {
    let mut reservations = String::new();
    // EC2 fails the whole read when it cannot find any one of the instances
    for id in params.list("InstanceId") {
        let Some((id, resource, state)) = read(world, id) else {
            return instance_not_found(id);
        };
        reservations.push_str(&instance_xml(&id, &resource.wire, state));
    }

    ok(document(
        "DescribeInstancesResponse",
        &format!("<reservationSet>{reservations}</reservationSet>"),
    ))
}

/// Answers one page of `DescribeInstances` for a tag filter, from a snapshot taken while
/// the request was in flight
fn list(world: &mut World, params: &Params, sent: u64) -> HttpResponse {
    let name = params.get("Filter.1.Name").unwrap_or_default();
    let value = params.get("Filter.1.Value.1").unwrap_or_default();
    let matches = |wire: &Value| match name {
        "" => true,
        "tag-key" => wire_tags(wire).any(|(key, _)| key == value),
        name => name
            .strip_prefix("tag:")
            .is_some_and(|wanted| wire_tags(wire).any(|(key, tag)| key == wanted && tag == value)),
    };
    if !name.is_empty() && name != "tag-key" && !name.starts_with("tag:") {
        return error(
            400,
            "InvalidParameterValue",
            &format!("The filter '{name}' is invalid"),
        );
    }
    let start: usize = match params.get("NextToken") {
        Some(token) => match token
            .strip_prefix("sim-page-")
            .and_then(|start| start.parse().ok())
        {
            Some(start) => start,
            None => return error(400, "InvalidParameterValue", "The token is invalid"),
        },
        None => 0,
    };

    let snapshot = world.snapshot_at(sent);
    // the instances `Resource::is_listed` lists, plus those terminated in the last hour,
    // which EC2 still lists as terminated and the adapter leaves out
    let matching: Vec<String> = world
        .cloud
        .resources
        .iter()
        .filter(|(_, resource)| {
            is_instance(resource) && resource.visible_at <= snapshot && matches(&resource.wire)
        })
        .filter_map(|(id, resource)| {
            let state = state_at(resource, snapshot)?;
            Some(instance_xml(id, &resource.wire, state))
        })
        .collect();
    // pages are cut from this snapshot, so an instance launched between two pages can shift
    // the next page's start, as an offset token would
    let start = start.min(matching.len());
    let end = (start + PAGE_SIZE).min(matching.len());
    let next = if end < matching.len() {
        format!("<nextToken>sim-page-{end}</nextToken>")
    } else {
        String::new()
    };

    ok(document(
        "DescribeInstancesResponse",
        &format!(
            "<reservationSet>{}</reservationSet>{next}",
            matching[start..end].concat()
        ),
    ))
}

/// Answers `TerminateInstances`, starting each live instance's shutdown
fn terminate(world: &mut World, params: &Params) -> HttpResponse {
    let ids = params.list("InstanceId");
    let mut found = Vec::with_capacity(ids.len());
    // EC2 terminates nothing when it cannot find any one instance, including one launched
    // too recently for its reads
    for id in ids {
        match read(world, id) {
            Some((id, _, state)) => found.push((id, state)),
            None => return instance_not_found(id),
        }
    }

    let mut items = String::new();
    for (id, previous) in found {
        // a repeat finds it shutting down or terminated and changes nothing
        let current = match previous {
            "terminated" => "terminated",
            "shutting-down" => "shutting-down",
            _ => {
                if let Some(resource) = world.cloud.resources.get_mut(&id) {
                    resource.wire["terminating"] = json!(true);
                }
                world.start_delete(&id);
                world.log(format!("ec2: instance {id} shutting down"));
                "shutting-down"
            }
        };
        items.push_str(&format!(
            "<item><instanceId>{id}</instanceId><currentState><name>{current}</name>\
             </currentState><previousState><name>{previous}</name></previousState></item>"
        ));
    }

    ok(document(
        "TerminateInstancesResponse",
        &format!("<instancesSet>{items}</instancesSet>"),
    ))
}

/// The state of an instance's one-time Spot request at `now`
///
/// A reclaim closes it. One whose instance was terminated was seen to stay `active`
/// (cloudlease-provider `aws.rs`, `cancel_one_time`), so the adapter's cleanup tries to
/// cancel it on every pass.
fn spot_state(resource: &Resource, now: u64) -> &'static str {
    match resource.gone_at {
        Some(gone) if gone <= now && resource.wire["terminating"] != true => "closed",
        _ => "active",
    }
}

/// The fleets' Spot requests named by ID or filtered by instance, or EC2's error when an ID
/// names no request
fn spot_requests<'a>(
    world: &'a World,
    params: &Params,
) -> Result<Vec<(&'a ResourceId, &'a Resource)>, HttpResponse> {
    let ids = params.list("SpotInstanceRequestId");
    let instances = match params.get("Filter.1.Name") {
        None => None,
        Some("instance-id") => Some(params.list("Filter.1.Value")),
        Some(name) => {
            return Err(error(
                400,
                "InvalidParameterValue",
                &format!("The filter '{name}' is invalid"),
            ));
        }
    };
    if let Some(missing) = ids.iter().find(|id| {
        !world
            .cloud
            .resources
            .values()
            .any(|resource| is_instance(resource) && resource.wire["spot_request_id"] == **id)
    }) {
        return Err(error(
            400,
            "InvalidSpotInstanceRequestID.NotFound",
            &format!("The spot instance request ID '{missing}' does not exist"),
        ));
    }

    Ok(world
        .cloud
        .resources
        .iter()
        .filter(|(id, resource)| {
            is_instance(resource)
                && (ids.is_empty()
                    || ids
                        .iter()
                        .any(|wanted| resource.wire["spot_request_id"] == *wanted))
                && instances
                    .as_ref()
                    .is_none_or(|instances| instances.contains(&id.as_str()))
        })
        .collect())
}

/// Answers `DescribeSpotInstanceRequests` by request ID or by instance
fn describe_spot_requests(world: &World, params: &Params) -> HttpResponse {
    let requests = match spot_requests(world, params) {
        Ok(requests) => requests,
        Err(response) => return response,
    };
    // a fleet cannot tag its Spot request, so every one has an empty tag set
    let items: String = requests
        .into_iter()
        .map(|(id, resource)| {
            format!(
                "<item><spotInstanceRequestId>{}</spotInstanceRequestId><instanceId>{id}\
                 </instanceId><state>{}</state><type>one-time</type>\
                 <instanceInterruptionBehavior>terminate</instanceInterruptionBehavior>\
                 <tagSet/></item>",
                text(&resource.wire, "spot_request_id"),
                spot_state(resource, world.now),
            )
        })
        .collect();

    ok(document(
        "DescribeSpotInstanceRequestsResponse",
        &format!("<spotInstanceRequestSet>{items}</spotInstanceRequestSet>"),
    ))
}

/// Answers `CancelSpotInstanceRequests`
fn cancel_spot_requests(world: &World, params: &Params) -> HttpResponse {
    if let Err(response) = spot_requests(world, params) {
        return response;
    }

    // the app's cleanup policy allows cancelling only tagged requests and a fleet's are
    // untagged, so EC2 refuses every cancel the adapter sends, which it ignores
    error(
        403,
        "UnauthorizedOperation",
        "You are not authorized to perform this operation.",
    )
}

/// EC2's answer to a read or terminate naming an instance it does not describe
fn instance_not_found(id: &str) -> HttpResponse {
    error(
        400,
        "InvalidInstanceID.NotFound",
        &format!("The instance ID '{id}' does not exist"),
    )
}

/// An EC2 answer, whose root element is named for the action
fn document(root: &str, body: &str) -> Vec<u8> {
    format!(
        "<{root} xmlns=\"http://ec2.amazonaws.com/doc/2016-11-15/\"><requestId>sim</requestId>\
         {body}</{root}>"
    )
    .into_bytes()
}

/// An EC2 error body
fn error_document(code: &str, message: &str) -> Vec<u8> {
    format!(
        "<Response><Errors><Error><Code>{}</Code><Message>{}</Message></Error></Errors>\
         <RequestID>sim</RequestID></Response>",
        escape(code),
        escape(message)
    )
    .into_bytes()
}

/// How often every pool's Spot price changes
const PRICE_STEP: u64 = mins(120);

/// How many price changes one `DescribeSpotPriceHistory` page holds, few so the adapter
/// follows `nextToken`
const PRICE_PAGE: usize = 2;

/// The Spot price of every pool from the start of step `step`: $0.010 to $0.018, always
/// under the class's $0.022 cap
fn price_of_step(step: u64) -> String {
    format!("0.{:06}", 10_000 + 2_000 * (step % 5))
}

/// Answers one page of `DescribeSpotPriceHistory`: the change in effect at the start and
/// every later one up to the end, newest first as EC2 lists them, the last page ending
/// with an empty `nextToken`
fn spot_price_history(world: &World, params: &Params) -> HttpResponse {
    if world.spot_prices_refused {
        return error(
            403,
            "UnauthorizedOperation",
            "You are not authorized to perform this operation.",
        );
    }
    let time = |name: &str| {
        let value = params.get(name)?;
        let parsed = chrono::DateTime::parse_from_rfc3339(value).ok()?;
        u64::try_from(parsed.timestamp_millis()).ok()
    };
    let (Some(instance_type), Some(zone), Some(start), Some(end)) = (
        params.get("InstanceType.1"),
        params.get("AvailabilityZone"),
        time("StartTime"),
        time("EndTime"),
    ) else {
        return error(400, "MissingParameter", "a filter or time is missing");
    };
    if params.get("ProductDescription.1") != Some("Linux/UNIX") || end < start {
        return error(400, "InvalidParameterValue", "unsupported price filter");
    }
    let skip: usize = match params.get("NextToken") {
        None => 0,
        Some(token) => match token
            .strip_prefix("sim-price-")
            .and_then(|n| n.parse().ok())
        {
            Some(skip) => skip,
            None => return error(400, "InvalidNextToken", "The token is invalid"),
        },
    };
    let steps: Vec<u64> = (start / PRICE_STEP..=end / PRICE_STEP).rev().collect();
    let page: String = steps
        .iter()
        .skip(skip)
        .take(PRICE_PAGE)
        .map(|step| {
            let at = chrono::DateTime::from_timestamp_millis(
                i64::try_from(step * PRICE_STEP).unwrap_or_default(),
            )
            .unwrap_or_default()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            format!(
                "<item><instanceType>{}</instanceType>\
                 <productDescription>Linux/UNIX</productDescription>\
                 <spotPrice>{}</spotPrice><timestamp>{at}</timestamp>\
                 <availabilityZone>{}</availabilityZone></item>",
                escape(instance_type),
                price_of_step(*step),
                escape(zone)
            )
        })
        .collect();
    let next = if skip + PRICE_PAGE < steps.len() {
        format!("sim-price-{}", skip + PRICE_PAGE)
    } else {
        String::new()
    };

    ok(document(
        "DescribeSpotPriceHistoryResponse",
        &format!("<spotPriceHistorySet>{page}</spotPriceHistorySet><nextToken>{next}</nextToken>"),
    ))
}

/// A successful XML response
fn ok(body: Vec<u8>) -> HttpResponse {
    xml(200, body)
}

/// An EC2 error response
fn error(status: u16, code: &str, message: &str) -> HttpResponse {
    xml(status, error_document(code, message))
}

/// An XML response
fn xml(status: u16, body: Vec<u8>) -> HttpResponse {
    HttpResponse {
        status,
        headers: vec![(
            "content-type".to_owned(),
            "text/xml;charset=UTF-8".to_owned(),
        )],
        body,
    }
}

/// Escapes text for an XML element
fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU16, NonZeroU32};

    use cloudlease_core::{
        ids::{Generation, OwnerId, ResourceId},
        tags::{Ceiling, OwnerTags},
        time::UnixMillis,
    };
    use cloudlease_machines::provider::{MachineKind, MachineSpec, SpotCalls};
    use cloudlease_provider::{
        aws::{
            AmiId, Architecture, AvailabilityZone, AwsInstanceSpec, AwsRegion, Gp3RootVolume,
            IdempotencyKey, InstanceName, InstanceType, LaunchImage, LaunchPools, LaunchTemplate,
            LaunchTemplateId, RegionalSpec, SpotMaxPrice, SpotPool, SpotPriceQuery, SubnetId,
            UserData,
        },
        error::ProviderErrorCode,
        provider::{CloudProvider, Presence},
    };

    use super::REGION;
    use crate::{
        Faults,
        api::providers,
        test_support::{block_on, world},
        world::{Sim, mins, secs},
    };

    fn owner() -> OwnerTags {
        OwnerTags {
            owner: OwnerId::parse("run-a").unwrap(),
            generation: Generation::FIRST,
            ceiling: Some(Ceiling::at_or_before(
                UnixMillis::new(2_000_000_000_000).unwrap(),
            )),
        }
    }

    /// A launch over the first `pools` of the shared test config's four Spot pools
    fn spec(key: &str, pools: usize) -> MachineSpec {
        let image = |architecture, image_id: &str, root: &str| LaunchImage {
            architecture,
            image_id: AmiId::parse(image_id).unwrap(),
            root_device_name: root.to_owned(),
        };
        let arm = image(Architecture::Arm64, "ami-0123456789abcdef1", "/dev/xvda");
        let x86 = image(Architecture::X86_64, "ami-0123456789abcdef0", "/dev/sda1");
        let pool = |instance_type: &str, zone: &str, subnet: &str, image: &LaunchImage| SpotPool {
            instance_type: InstanceType::parse(instance_type).unwrap(),
            availability_zone: AvailabilityZone::parse(zone).unwrap(),
            subnet_id: SubnetId::parse(subnet).unwrap(),
            image: image.clone(),
        };
        let all = vec![
            pool(
                "c7g.4xlarge",
                "us-east-1a",
                "subnet-0123456789abcdef0",
                &arm,
            ),
            pool(
                "c7g.4xlarge",
                "us-east-1b",
                "subnet-0123456789abcdef1",
                &arm,
            ),
            pool(
                "c8a.4xlarge",
                "us-east-1a",
                "subnet-0123456789abcdef0",
                &x86,
            ),
            pool(
                "c8a.4xlarge",
                "us-east-1b",
                "subnet-0123456789abcdef1",
                &x86,
            ),
        ];

        MachineSpec::Aws(RegionalSpec {
            region: AwsRegion::parse(REGION).unwrap(),
            instance: AwsInstanceSpec {
                name: InstanceName::parse("sim-a-1").unwrap(),
                pools: LaunchPools::new(all.into_iter().take(pools).collect()).unwrap(),
                launch_template: LaunchTemplate {
                    id: LaunchTemplateId::parse("lt-0123456789abcdef0").unwrap(),
                    version: NonZeroU32::new(3).unwrap(),
                },
                root_volume: Gp3RootVolume::baseline(NonZeroU16::new(20).unwrap()),
                user_data: UserData::parse("#!/bin/sh\n").unwrap(),
                idempotency_key: IdempotencyKey::parse(key).unwrap(),
                max_price: Some(SpotMaxPrice::parse("0.022").unwrap()),
            },
        })
    }

    fn instances(sim: &Sim) -> Vec<ResourceId> {
        sim.borrow()
            .cloud
            .resources
            .iter()
            .filter(|(_, resource)| resource.tags.kind == MachineKind::AwsInstance)
            .map(|(id, _)| id.clone())
            .collect()
    }

    #[test]
    fn an_instance_round_trips_through_the_real_adapter() {
        let sim = world(1, Faults::default());
        let providers = providers(&sim, None);
        let owner = owner();

        let id = block_on(&sim, providers.create(&owner, &spec("lease-1", 4))).unwrap();
        assert!(id.as_str().starts_with("i-"), "{id}");
        assert_eq!(instances(&sim), vec![id.clone()]);
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::AwsInstance, &id)).unwrap(),
            Presence::Present
        );
        // past the list lag, a tag search and the inventory both see it
        sim.borrow_mut().now += mins(2);
        let found = block_on(
            &sim,
            providers.find(&owner.owner, owner.generation, MachineKind::AwsInstance),
        )
        .unwrap();
        assert_eq!(found, vec![id.clone()]);
        let inventory = block_on(&sim, providers.inventory()).unwrap();
        assert_eq!(inventory.managed.len(), 1);
        assert_eq!(inventory.managed[0].id, id);
        assert_eq!(inventory.managed[0].tags.kind, MachineKind::AwsInstance);
        assert_eq!(inventory.managed[0].tags.owner, owner.owner);
        assert!(inventory.unrecognized.is_empty());

        block_on(&sim, providers.delete(MachineKind::AwsInstance, &id)).unwrap();
        sim.borrow_mut().now += mins(6);
        // terminated, which EC2 still describes, so the adapter reads it as absent
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::AwsInstance, &id)).unwrap(),
            Presence::Absent
        );
        let inventory = block_on(&sim, providers.inventory()).unwrap();
        assert!(inventory.managed.is_empty());
        // a second delete finds it terminated and succeeds
        block_on(&sim, providers.delete(MachineKind::AwsInstance, &id)).unwrap();
        // an hour on, EC2 has forgotten it, which reads as unseen
        sim.borrow_mut().now += mins(60);
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::AwsInstance, &id)).unwrap(),
            Presence::Unseen
        );
    }

    #[test]
    fn a_repeated_launch_returns_the_first_instance_and_creates_nothing() {
        let sim = world(2, Faults::default());
        let providers = providers(&sim, None);
        let owner = owner();

        let first = block_on(&sim, providers.create(&owner, &spec("lease-1", 4))).unwrap();
        let again = block_on(&sim, providers.create(&owner, &spec("lease-1", 4))).unwrap();
        assert_eq!(again, first);
        assert_eq!(instances(&sim), vec![first.clone()]);

        // another key is another launch
        let other = block_on(&sim, providers.create(&owner, &spec("lease-2", 4))).unwrap();
        assert_ne!(other, first);
        assert_eq!(instances(&sim).len(), 2);
    }

    #[test]
    fn a_launch_refused_for_stock_is_no_capacity_and_acts_on_nothing() {
        let sim = world(3, Faults::default());
        let providers = providers(&sim, None);
        let owner = owner();

        // one pool, so the first refusal leaves the fleet nothing to launch
        let (key, error) = (0..500)
            .find_map(|attempt| {
                let key = format!("lease-{attempt}");
                let before = instances(&sim).len();
                match block_on(&sim, providers.create(&owner, &spec(&key, 1))) {
                    Ok(_) => None,
                    Err(error) => {
                        assert_eq!(instances(&sim).len(), before, "a refusal launched");
                        Some((key, error))
                    }
                }
            })
            .expect("a seeded refusal within 500 launches");
        assert_eq!(error.code, ProviderErrorCode::NoCapacity);
        assert!(!error.retryable);
        assert!(sim.borrow().stats.out_of_stock >= 1);

        // the same client token stays refused and launches nothing
        let before = instances(&sim);
        let error = block_on(&sim, providers.create(&owner, &spec(&key, 1))).unwrap_err();
        assert_eq!(error.code, ProviderErrorCode::NoCapacity);
        assert_eq!(instances(&sim), before);
    }

    #[test]
    fn a_read_right_after_launch_may_miss_the_instance() {
        // a seed whose read lands inside the new instance's read lag
        let sim = world(
            2,
            Faults {
                id_read_lag: true,
                ..Faults::default()
            },
        );
        let providers = providers(&sim, None);
        let owner = owner();

        let id = block_on(&sim, providers.create(&owner, &spec("lease-1", 4))).unwrap();
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::AwsInstance, &id)).unwrap(),
            Presence::Unseen
        );
        // past the longest read lag, the read finds it
        sim.borrow_mut().now += secs(30);
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::AwsInstance, &id)).unwrap(),
            Presence::Present
        );
    }

    #[test]
    fn a_launch_names_its_pool_and_its_price_history_pages_oldest_first() {
        let sim = world(4, Faults::default());
        let providers = providers(&sim, None);
        let owner = owner();
        let MachineSpec::Aws(regional) = spec("lease-1", 4) else {
            unreachable!("an AWS spec");
        };

        let launched = block_on(&sim, providers.launch_aws(&owner, &regional)).unwrap();
        assert_eq!(instances(&sim), vec![launched.id().unwrap()]);
        assert!(
            regional
                .instance
                .pools
                .find(
                    launched.pool.instance_type.as_str(),
                    launched.pool.availability_zone.as_str()
                )
                .is_some()
        );

        // five hours cross three or four two-hour steps, over two pages
        let now = sim.borrow().now;
        let query = SpotPriceQuery {
            instance_type: launched.pool.instance_type.clone(),
            availability_zone: launched.pool.availability_zone.clone(),
            start: UnixMillis::new(now).unwrap(),
            end: UnixMillis::new(now + mins(300)).unwrap(),
        };
        let region = AwsRegion::parse(REGION).unwrap();
        // a price read is one bounded attempt that its caller retries later, as here
        let history = (0..5)
            .find_map(|_| block_on(&sim, providers.spot_price_history(&region, query.clone())).ok())
            .expect("a price read answers within five tries");
        let steps = (now + mins(300)) / super::PRICE_STEP - now / super::PRICE_STEP + 1;
        assert_eq!(history.len() as u64, steps);
        assert!(history[0].timestamp.as_millis() <= now);
        assert!(
            history
                .windows(2)
                .all(|pair| pair[0].timestamp < pair[1].timestamp)
        );
        for point in &history {
            assert_eq!(point.instance_type, launched.pool.instance_type.as_str());
            assert!(point.spot_price.as_str() < "0.022", "{}", point.spot_price);
        }

        // a policy without the permission is refused as such
        sim.borrow_mut().spot_prices_refused = true;
        let error = block_on(&sim, providers.spot_price_history(&region, query)).unwrap_err();
        assert_eq!(error.code, ProviderErrorCode::PermissionDenied);
    }
}
