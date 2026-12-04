//! A fake DigitalOcean v2 API: droplets with tags, read by ID, listed by tag in pages, and
//! deleted asynchronously

use cloudlease_core::{
    ids::ResourceId,
    tags::{ManagedTags, TagMatch},
};
use cloudlease_machines::provider::MachineKind;
use cloudlease_provider::{
    digitalocean::DoKind,
    http::{HttpMethod, HttpRequest, HttpResponse},
};
use serde_json::{Value, json};

use crate::{
    cloud::{Resource, scheme},
    http::{FakeApi, respond},
    world::World,
};

/// The API base the simulated adapter is configured with
pub(crate) const BASE_URL: &str = "https://api.digitalocean.test/v2/";

/// The page size of droplet lists, small so the adapter follows `links.pages.next`
const PAGE_SIZE: usize = 5;

pub(crate) struct DigitalOceanApi;

impl FakeApi for DigitalOceanApi {
    fn name(&self) -> &'static str {
        "digitalocean"
    }

    fn creates(&self, request: &HttpRequest) -> bool {
        request.method == HttpMethod::Post
    }

    fn serve(&self, world: &mut World, request: &HttpRequest, sent: u64) -> HttpResponse {
        let path = request.url.path().trim_start_matches("/v2/").to_owned();
        let segments: Vec<&str> = path.split('/').collect();
        match (request.method, segments.as_slice()) {
            (HttpMethod::Get, ["droplets"]) => list(world, request, sent),
            (HttpMethod::Get, ["droplets", id]) => read(world, id),
            (HttpMethod::Delete, ["droplets", id]) => delete(world, id),
            (HttpMethod::Post, ["droplets"]) => create(world, request),
            _ => not_found(),
        }
    }
}

fn not_found() -> HttpResponse {
    respond(
        404,
        &json!({ "id": "not_found", "message": "The resource you were accessing could not be found." }),
    )
}

/// The droplet with `id`, if the ID could name one
fn droplet_id(id: &str) -> Option<ResourceId> {
    id.parse::<u64>().ok()?;

    ResourceId::parse(id).ok()
}

fn is_droplet(resource: &Resource) -> bool {
    resource.tags.kind == MachineKind::Droplet
}

fn render(id: &ResourceId, wire: &Value, status: &str) -> Value {
    json!({
        "id": id.as_str().parse::<u64>().expect("droplet IDs are numbers"),
        "name": wire["name"],
        "status": status,
        "tags": wire["tags"],
    })
}

fn create(world: &mut World, request: &HttpRequest) -> HttpResponse {
    let body: Value = serde_json::from_slice(request.body.as_deref().unwrap_or_default())
        .expect("the adapter sends a JSON body");
    let tags: Vec<String> =
        serde_json::from_value(body["tags"].clone()).expect("the adapter sends a tag list");
    let TagMatch::Managed(managed) = scheme().classify::<DoKind>(&tags) else {
        panic!("the adapter tagged a droplet the scheme does not recognize: {tags:?}");
    };
    let number = 100_000 + world.cloud.next_number();
    let id = ResourceId::parse(number.to_string()).expect("a valid droplet ID");
    let wire = json!({ "name": body["name"], "tags": tags });
    let rendered = render(&id, &wire, "new");
    let tags = ManagedTags {
        owner: managed.owner,
        generation: managed.generation,
        kind: managed.kind.into(),
        ceiling: managed.ceiling,
    };
    let resource = world.new_resource(tags, wire, false);
    world.cloud.add(id.clone(), resource);
    world.log(format!("digitalocean: droplet {id} created"));

    respond(202, &json!({ "droplet": rendered }))
}

fn read(world: &World, id: &str) -> HttpResponse {
    let now = world.now;
    let found = droplet_id(id).and_then(|id| {
        let resource = world.cloud.resources.get(&id)?;
        (is_droplet(resource) && resource.is_readable(now))
            .then(|| render(&id, &resource.wire, "active"))
    });
    match found {
        Some(droplet) => respond(200, &json!({ "droplet": droplet })),
        None => not_found(),
    }
}

fn delete(world: &mut World, id: &str) -> HttpResponse {
    let now = world.now;
    let Some(id) = droplet_id(id) else {
        return not_found();
    };
    if !world
        .cloud
        .resources
        .get(&id)
        .is_some_and(|resource| is_droplet(resource) && resource.is_readable(now))
    {
        return not_found();
    }
    world.start_delete(&id);

    respond(204, &Value::Null)
}

fn list(world: &mut World, request: &HttpRequest, sent: u64) -> HttpResponse {
    let tag = request
        .url
        .query_pairs()
        .find(|(name, _)| name == "tag_name")
        .map(|(_, value)| value.into_owned());
    let page: usize = request
        .url
        .query_pairs()
        .find(|(name, _)| name == "page")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(1);
    let snapshot = world.snapshot_at(sent);
    let matching: Vec<Value> = world
        .cloud
        .resources
        .iter()
        .filter(|(_, resource)| {
            is_droplet(resource)
                && resource.is_listed(snapshot)
                && tag.as_ref().is_none_or(|tag| {
                    resource.wire["tags"]
                        .as_array()
                        .is_some_and(|tags| tags.iter().any(|candidate| candidate == tag))
                })
        })
        .map(|(id, resource)| render(id, &resource.wire, "active"))
        .collect();
    // pages are cut from this snapshot, so a resource created between two pages can shift
    // the next page's start as it would at DigitalOcean
    let start = (page.saturating_sub(1) * PAGE_SIZE).min(matching.len());
    let end = (start + PAGE_SIZE).min(matching.len());
    let next = (end < matching.len()).then(|| {
        let mut url = request.url.clone();
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(name, _)| name != "page")
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        url.query_pairs_mut()
            .clear()
            .extend_pairs(pairs)
            .append_pair("page", &(page + 1).to_string());
        url.to_string()
    });

    respond(
        200,
        &json!({ "droplets": matching[start..end], "links": { "pages": { "next": next } } }),
    )
}

#[cfg(test)]
mod tests {
    use cloudlease_core::{
        ids::{Generation, OwnerId},
        tags::{Ceiling, OwnerTags},
        time::UnixMillis,
    };
    use cloudlease_machines::provider::{MachineKind, MachineSpec};
    use cloudlease_provider::{
        digitalocean::{BootScript, DoSpec, DropletImage, DropletSpec, ResourceName, Slug},
        provider::{CloudProvider, Presence},
    };

    use crate::{
        Faults,
        api::providers,
        test_support::{block_on, world},
        world::mins,
    };

    #[test]
    fn a_droplet_round_trips_through_the_real_adapter() {
        let sim = world(1, Faults::default());
        let providers = providers(&sim, None);
        let owner = OwnerTags {
            owner: OwnerId::parse("run-a").unwrap(),
            generation: Generation::FIRST,
            ceiling: Some(Ceiling::at_or_before(
                UnixMillis::new(2_000_000_000_000).unwrap(),
            )),
        };
        let spec = MachineSpec::DigitalOcean(DoSpec::Droplet(DropletSpec {
            name: ResourceName::parse("sim-a-1").unwrap(),
            region: Slug::parse("nyc3").unwrap(),
            size: Slug::parse("s-1vcpu-1gb").unwrap(),
            image: DropletImage::Slug(Slug::parse("ubuntu-24-04-x64").unwrap()),
            boot: BootScript::parse("#!/bin/sh\n").unwrap(),
            ssh_key_ids: Vec::new(),
        }));

        let id = block_on(&sim, providers.create(&owner, &spec)).unwrap();
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::Droplet, &id)).unwrap(),
            Presence::Present
        );
        // past the list lag, a tag search and the inventory both see it
        sim.borrow_mut().now += mins(2);
        let found = block_on(
            &sim,
            providers.find(&owner.owner, owner.generation, MachineKind::Droplet),
        )
        .unwrap();
        assert_eq!(found, vec![id.clone()]);
        let inventory = block_on(&sim, providers.inventory()).unwrap();
        assert_eq!(inventory.managed.len(), 1);
        assert_eq!(inventory.managed[0].id, id);
        assert_eq!(inventory.managed[0].tags.kind, MachineKind::Droplet);

        block_on(&sim, providers.delete(MachineKind::Droplet, &id)).unwrap();
        sim.borrow_mut().now += mins(6);
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::Droplet, &id)).unwrap(),
            Presence::Absent
        );
    }
}
