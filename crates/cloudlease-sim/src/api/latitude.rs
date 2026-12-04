//! A fake Latitude.sh API: user data records and the servers that boot from them, in
//! JSON:API form, read by ID, listed by project and hostname in numbered pages, and deleted
//! asynchronously
//!
//! The adapter records ownership in a user data record's description, not in tags, so a
//! server's cloudlease tags are the ones of the record it was created from, with the server
//! kind.

use chrono::{DateTime, SecondsFormat};
use cloudlease_core::{
    ids::ResourceId,
    tags::{ManagedTags, TagMatch},
};
use cloudlease_machines::provider::MachineKind;
use cloudlease_provider::{
    http::{HttpMethod, HttpRequest, HttpResponse},
    latitude::LatKind,
};
use serde_json::{Value, json};

use crate::{
    cloud::{Resource, scheme},
    http::{FakeApi, respond},
    world::World,
};

/// The API base the simulated adapter is configured with
pub(crate) const BASE_URL: &str = "https://api.latitude.test/";

/// The project the simulated adapter creates, finds and sweeps in
pub(crate) const PROJECT: &str = "proj_sim";

/// The most items a page holds whatever size the adapter asks for, small so the adapter
/// reads several pages and the empty one that ends a list
const PAGE_CAP: usize = 5;

/// The fake Latitude.sh API, serving user data records and servers from the world's cloud
pub(crate) struct LatitudeApi;

impl FakeApi for LatitudeApi {
    fn name(&self) -> &'static str {
        "latitude"
    }

    fn creates(&self, request: &HttpRequest) -> bool {
        request.method == HttpMethod::Post
            && Collection::parse(request.url.path().trim_start_matches('/')).is_some()
    }

    fn serve(&self, world: &mut World, request: &HttpRequest, sent: u64) -> HttpResponse {
        let path = request.url.path().trim_start_matches('/').to_owned();
        let segments: Vec<&str> = path.split('/').collect();
        let (collection, id) = match segments.as_slice() {
            [collection] => (Collection::parse(collection), None),
            [collection, id] => (Collection::parse(collection), Some(*id)),
            _ => (None, None),
        };
        let Some(collection) = collection else {
            return not_found();
        };
        match (request.method, id) {
            (HttpMethod::Get, None) => list(world, collection, request, sent),
            (HttpMethod::Get, Some(id)) => read(world, collection, id),
            (HttpMethod::Delete, Some(id)) => delete(world, collection, id),
            (HttpMethod::Post, None) => match collection {
                Collection::UserData => create_user_data(world, request),
                Collection::Servers => create_server(world, request),
            },
            _ => not_found(),
        }
    }

    fn error_body(&self, status: u16) -> Vec<u8> {
        let body = error(status, "SIM", &format!("sim: {status}"));

        serde_json::to_vec(&body).expect("JSON encodes")
    }
}

/// One of the two resource collections the adapter uses
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Collection {
    /// `servers`, billed
    Servers,
    /// `user_data`, the unbilled records that name a server's owner
    UserData,
}

impl Collection {
    /// The collection a path segment names
    fn parse(segment: &str) -> Option<Self> {
        match segment {
            "servers" => Some(Self::Servers),
            "user_data" => Some(Self::UserData),
            _ => None,
        }
    }

    /// The machine kind of this collection's resources in the shared cloud
    const fn kind(self) -> MachineKind {
        match self {
            Self::Servers => MachineKind::LatServer,
            Self::UserData => MachineKind::LatUserData,
        }
    }

    /// The prefix of this collection's IDs, as in `sv_ZWr75Zbjr5A91` or `ud_r0MK4O4kDa95w`
    const fn id_prefix(self) -> &'static str {
        match self {
            Self::Servers => "sv_",
            Self::UserData => "ud_",
        }
    }

    /// The JSON:API `type` of this collection's resources
    const fn wire_type(self) -> &'static str {
        match self {
            Self::Servers => "servers",
            Self::UserData => "user_data",
        }
    }

    /// The resource with `id` in this collection, if the ID could name one
    fn resource_id(self, id: &str) -> Option<ResourceId> {
        id.strip_prefix(self.id_prefix())?.parse::<u64>().ok()?;

        ResourceId::parse(id).ok()
    }

    /// A fresh ID, numbered from the shared cloud so it never collides with another
    /// provider's
    fn new_id(self, world: &mut World) -> ResourceId {
        let number = world.cloud.next_number();

        ResourceId::parse(format!("{}{number}", self.id_prefix())).expect("a valid Latitude.sh ID")
    }

    /// Whether a resource in the shared cloud belongs to this collection
    fn holds(self, resource: &Resource) -> bool {
        resource.tags.kind == self.kind()
    }

    /// The JSON:API resource object Latitude.sh answers for a stored resource
    fn render(self, id: &ResourceId, wire: &Value) -> Value {
        let attributes = match self {
            Self::Servers => json!({
                "hostname": wire["hostname"],
                "status": "on",
                "created_at": wire["created_at"],
                "site": wire["site"],
                "plan": wire["plan"],
            }),
            Self::UserData => json!({ "description": wire["description"] }),
        };

        json!({ "id": id.as_str(), "type": self.wire_type(), "attributes": attributes })
    }
}

/// Latitude.sh's JSON:API error document
fn error(status: u16, code: &str, detail: &str) -> Value {
    json!({ "errors": [{
        "code": code,
        "status": status.to_string(),
        "title": "Error",
        "detail": detail,
        "meta": {},
    }] })
}

/// Latitude.sh's answer for an ID that names nothing, which the adapter reads as absent
fn not_found() -> HttpResponse {
    respond(404, &error(404, "not_found", "Specified Record Not Found"))
}

/// The JSON body of a create
fn body(request: &HttpRequest) -> Value {
    serde_json::from_slice(request.body.as_deref().unwrap_or_default())
        .expect("the adapter sends a JSON body")
}

/// `now` as Latitude.sh renders `created_at`, to the second
fn timestamp(now: u64) -> String {
    let millis = i64::try_from(now).expect("the sim clock fits an i64");

    DateTime::from_timestamp_millis(millis)
        .expect("the sim clock is a valid time")
        .to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// Creates a user data record, classified from the tag set in its description
fn create_user_data(world: &mut World, request: &HttpRequest) -> HttpResponse {
    let body = body(request);
    let attributes = &body["data"]["attributes"];
    let description = attributes["description"]
        .as_str()
        .expect("the adapter sends a description");
    let tags: Vec<String> = description.split_whitespace().map(str::to_owned).collect();
    let TagMatch::Managed(managed) = scheme().classify::<LatKind>(&tags) else {
        panic!("the adapter described user data the scheme does not recognize: {tags:?}");
    };
    let id = Collection::UserData.new_id(world);
    let wire = json!({
        "project": attributes["project"],
        "description": description,
        "content": attributes["content"],
    });
    let rendered = Collection::UserData.render(&id, &wire);
    let tags = ManagedTags {
        owner: managed.owner,
        generation: managed.generation,
        kind: managed.kind.into(),
        ceiling: managed.ceiling,
    };
    let resource = world.new_resource(tags, wire, false);
    world.cloud.add(id.clone(), resource);
    world.log(format!("latitude: user data {id} created"));

    respond(201, &json!({ "data": rendered }))
}

/// Creates a server from an existing record, unless its site refuses for lack of stock
fn create_server(world: &mut World, request: &HttpRequest) -> HttpResponse {
    let now = world.now;
    let body = body(request);
    let attributes = &body["data"]["attributes"];
    let user_data = attributes["user_data"]
        .as_str()
        .expect("the adapter sends a user data ID");
    // the server takes its owner from the record it boots from, as the sweep does
    let Some(record) = Collection::UserData
        .resource_id(user_data)
        .and_then(|id| world.cloud.resources.get(&id))
        .filter(|record| Collection::UserData.holds(record) && record.is_readable(now))
    else {
        return respond(422, &error(422, "NOT_FOUND", "User data not found"));
    };
    let tags = ManagedTags {
        kind: LatKind::Server.into(),
        ..record.tags.clone()
    };
    let site = attributes["site"].as_str().unwrap_or_default().to_owned();
    if world.refuses_stock() {
        world.log(format!("latitude: no stock at {site}"));
        return respond(
            422,
            &error(422, "SERVERS_OUT_OF_STOCK", "No servers available in stock"),
        );
    }

    let id = Collection::Servers.new_id(world);
    let wire = json!({
        "project": attributes["project"],
        "hostname": attributes["hostname"],
        "site": site,
        "plan": attributes["plan"],
        "user_data": user_data,
        "created_at": timestamp(now),
    });
    let rendered = Collection::Servers.render(&id, &wire);
    let resource = world.new_resource(tags, wire, false);
    world.cloud.add(id.clone(), resource);
    world.log(format!("latitude: server {id} created at {site}"));

    respond(201, &json!({ "data": rendered }))
}

/// Reads one resource by ID
fn read(world: &World, collection: Collection, id: &str) -> HttpResponse {
    let now = world.now;
    let found = collection.resource_id(id).and_then(|id| {
        let resource = world.cloud.resources.get(&id)?;
        (collection.holds(resource) && resource.is_readable(now))
            .then(|| collection.render(&id, &resource.wire))
    });
    match found {
        Some(rendered) => respond(200, &json!({ "data": rendered })),
        None => not_found(),
    }
}

/// Starts deleting one resource by ID
fn delete(world: &mut World, collection: Collection, id: &str) -> HttpResponse {
    let now = world.now;
    let Some(id) = collection.resource_id(id) else {
        return not_found();
    };
    if !world
        .cloud
        .resources
        .get(&id)
        .is_some_and(|resource| collection.holds(resource) && resource.is_readable(now))
    {
        return not_found();
    }
    world.start_delete(&id);

    respond(204, &Value::Null)
}

/// The value of one query parameter
fn query(request: &HttpRequest, name: &str) -> Option<String> {
    request
        .url
        .query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// Lists one page of a collection, filtered by project and, for servers, by hostname
fn list(
    world: &mut World,
    collection: Collection,
    request: &HttpRequest,
    sent: u64,
) -> HttpResponse {
    // without a project filter Latitude.sh lists the whole team
    let project = query(request, "filter[project]");
    let hostname = match collection {
        Collection::Servers => query(request, "filter[hostname][eql]"),
        Collection::UserData => None,
    };
    let size = query(request, "page[size]")
        .and_then(|size| size.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, PAGE_CAP);
    let number = query(request, "page[number]")
        .and_then(|number| number.parse::<usize>().ok())
        .unwrap_or(1)
        .max(1);
    let snapshot = world.snapshot_at(sent);
    // each page is cut from its own snapshot, so a resource that appears or goes between two
    // pages can shift the next page's start as it would at Latitude.sh
    let page: Vec<Value> = world
        .cloud
        .resources
        .iter()
        .filter(|(_, resource)| {
            collection.holds(resource)
                && resource.is_listed(snapshot)
                && project
                    .as_ref()
                    .is_none_or(|project| resource.wire["project"] == project.as_str())
                && hostname
                    .as_ref()
                    .is_none_or(|hostname| resource.wire["hostname"] == hostname.as_str())
        })
        .skip((number - 1) * size)
        .take(size)
        .map(|(id, resource)| collection.render(id, &resource.wire))
        .collect();

    respond(200, &json!({ "data": page, "meta": {} }))
}

#[cfg(test)]
mod tests {
    use cloudlease_core::{
        ids::{Generation, OwnerId, ResourceId},
        tags::{Ceiling, CeilingTag, ManagedTags, OwnerTags},
        time::UnixMillis,
    };
    use cloudlease_machines::provider::{
        LatPlacement, LatitudeSpec, Locations, MachineKind, MachineSpec,
    };
    use cloudlease_provider::{
        error::ProviderErrorCode,
        latitude::{BootScript, ServerSpec, Slug, UserDataSpec},
        provider::{CloudProvider, Presence},
    };

    use crate::{
        Faults,
        api::providers,
        test_support::{block_on, world},
        world::mins,
    };

    /// The first generation of owner `name`, with a ceiling far ahead
    fn owner(name: &str) -> OwnerTags {
        OwnerTags {
            owner: OwnerId::parse(name).unwrap(),
            generation: Generation::FIRST,
            ceiling: Some(Ceiling::at_or_before(
                UnixMillis::new(2_000_000_000_000).unwrap(),
            )),
        }
    }

    /// A user data record with a small boot script
    fn user_data() -> MachineSpec {
        MachineSpec::Latitude(LatitudeSpec::UserData(UserDataSpec {
            boot: BootScript::shell("echo hi\n").unwrap(),
        }))
    }

    /// A server booting from `user_data`, tried at `sites` in order
    fn server(user_data: &ResourceId, sites: &[&str]) -> MachineSpec {
        MachineSpec::Latitude(LatitudeSpec::Server(LatPlacement {
            server: ServerSpec {
                plan: Slug::parse("m4-metal-medium").unwrap(),
                site: Slug::parse(sites[0]).unwrap(),
                operating_system: Slug::parse("ubuntu_24_04_x64_lts").unwrap(),
                user_data: user_data.clone(),
                ssh_key_ids: Vec::new(),
            },
            sites: Locations::new(
                sites
                    .iter()
                    .map(|site| Slug::parse(*site).unwrap())
                    .collect(),
            )
            .unwrap(),
        }))
    }

    #[test]
    fn a_record_and_its_server_round_trip_through_the_real_adapter() {
        let sim = world(1, Faults::default());
        let providers = providers(&sim, None);
        let owner = owner("run-a");

        let record = block_on(&sim, providers.create(&owner, &user_data())).unwrap();
        let server = block_on(&sim, providers.create(&owner, &server(&record, &["DAL"]))).unwrap();
        assert!(record.as_str().starts_with("ud_"), "{record}");
        assert!(server.as_str().starts_with("sv_"), "{server}");
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::LatUserData, &record)).unwrap(),
            Presence::Present
        );
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::LatServer, &server)).unwrap(),
            Presence::Present
        );
        // an ID of the other kind names nothing
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::LatServer, &record)).unwrap(),
            Presence::Absent
        );

        // past the list lag, the hostname and record searches and the inventory see both
        sim.borrow_mut().now += mins(2);
        assert_eq!(
            block_on(
                &sim,
                providers.find(&owner.owner, owner.generation, MachineKind::LatServer)
            )
            .unwrap(),
            vec![server.clone()]
        );
        assert_eq!(
            block_on(
                &sim,
                providers.find(&owner.owner, owner.generation, MachineKind::LatUserData)
            )
            .unwrap(),
            vec![record.clone()]
        );
        let inventory = block_on(&sim, providers.inventory()).unwrap();
        assert!(inventory.unrecognized.is_empty(), "{inventory:?}");
        let mut managed: Vec<_> = inventory
            .managed
            .into_iter()
            .map(|observed| (observed.id, observed.tags))
            .collect();
        managed.sort_by_key(|(_, tags)| tags.kind);
        let tags = |kind| ManagedTags {
            owner: owner.owner.clone(),
            generation: owner.generation,
            kind,
            ceiling: CeilingTag::At(owner.ceiling.unwrap()),
        };
        assert_eq!(
            managed,
            vec![
                (server.clone(), tags(MachineKind::LatServer)),
                (record.clone(), tags(MachineKind::LatUserData)),
            ]
        );

        block_on(&sim, providers.delete(MachineKind::LatServer, &server)).unwrap();
        block_on(&sim, providers.delete(MachineKind::LatUserData, &record)).unwrap();
        sim.borrow_mut().now += mins(6);
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::LatServer, &server)).unwrap(),
            Presence::Absent
        );
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::LatUserData, &record)).unwrap(),
            Presence::Absent
        );
        // a delete of a server already gone is a success to the adapter
        block_on(&sim, providers.delete(MachineKind::LatServer, &server)).unwrap();
    }

    #[test]
    fn a_site_out_of_stock_falls_through_to_the_next() {
        let sites = ["DAL", "NYC", "LAX"];
        // stock refusals are seeded and rare, so look for the first seed whose first site
        // refuses; a seed whose create answers after the adapter's timeout, which a healthy
        // network still does now and then, shows nothing about stock
        let (sim, server) = (0..2_000)
            .find_map(|seed| {
                let sim = world(seed, Faults::default());
                let providers = providers(&sim, None);
                let owner = owner("run-b");
                let record = block_on(&sim, providers.create(&owner, &user_data())).ok()?;
                let server = block_on(&sim, providers.create(&owner, &server(&record, &sites)));
                let answered = server.as_ref().map_or_else(
                    |error| error.code == ProviderErrorCode::NoCapacity,
                    |_| true,
                );
                let refused = sim.borrow().stats.out_of_stock > 0;
                (answered && refused).then_some((sim, server))
            })
            .expect("some seed refuses stock at the first site");

        let refused = usize::try_from(sim.borrow().stats.out_of_stock).unwrap();
        let world = sim.borrow();
        let servers: Vec<_> = world
            .cloud
            .resources
            .iter()
            .filter(|(_, resource)| resource.tags.kind == MachineKind::LatServer)
            .collect();
        if refused < sites.len() {
            // every refused site created nothing, and the next one created the only server
            let server = server.unwrap();
            assert_eq!(servers.len(), 1);
            assert_eq!(servers[0].0, &server);
            assert_eq!(servers[0].1.wire["site"], sites[refused]);
            assert_eq!(servers[0].1.tags.owner, OwnerId::parse("run-b").unwrap());
        } else {
            assert_eq!(server.unwrap_err().code, ProviderErrorCode::NoCapacity);
            assert!(servers.is_empty());
        }
    }

    #[test]
    fn a_server_from_missing_user_data_is_refused_and_creates_nothing() {
        let sim = world(3, Faults::default());
        let providers = providers(&sim, None);
        let missing = ResourceId::parse("ud_999999").unwrap();

        let error = block_on(
            &sim,
            providers.create(&owner("run-c"), &server(&missing, &["DAL"])),
        )
        .unwrap_err();
        assert_eq!(error.code, ProviderErrorCode::Validation);
        assert_eq!(error.status, Some(422));
        assert!(sim.borrow().cloud.resources.is_empty());
    }
}
