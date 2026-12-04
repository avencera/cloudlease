//! A fake phoenixNAP Bare Metal Cloud API and its OAuth token endpoint: servers with
//! `{name, value}` tags, read by ID, listed whole, refused for stock per location, and
//! deprovisioned asynchronously
//!
//! It answers the way the adapter's phoenixNAP specifics need: a read or deprovision of an
//! unknown server is refused with 403 rather than 404, a deprovision of a server already
//! going is 409, a location without stock answers 406, and the server list is a bare array
//! with no pagination. A deprovision that does not ask to delete the server's IP blocks
//! breaks the run, since the block bought with the server would go on billing. Bearer tokens carry their own expiry, so the API can answer an
//! expired one with the gateway's 401 without keeping any token state.

use cloudlease_core::{
    ids::ResourceId,
    tags::{ManagedTags, TagMatch},
};
use cloudlease_machines::provider::MachineKind;
use cloudlease_provider::{
    http::{HttpMethod, HttpRequest, HttpResponse},
    phoenixnap::PnapKind,
};
use serde_json::{Value, json};

use crate::{
    cloud::{Resource, scheme},
    http::{FakeApi, respond},
    world::{World, secs},
};

/// The API root the simulated adapter is configured with
pub(crate) const API_URL: &str = "https://api.phoenixnap.test/";

/// The OAuth token endpoint the simulated adapter is configured with
pub(crate) const TOKEN_URL: &str =
    "https://auth.phoenixnap.test/auth/realms/BMC/protocol/openid-connect/token";

/// How long an issued bearer token lasts, in seconds, as phoenixNAP's did when checked
const TOKEN_LIFETIME_SECS: u64 = 900;

/// The bearer token prefix, followed by the token's expiry in simulated milliseconds
const TOKEN_PREFIX: &str = "sim-pnap-";

/// The fake phoenixNAP API
pub(crate) struct PhoenixNapApi;

impl FakeApi for PhoenixNapApi {
    fn name(&self) -> &'static str {
        "phoenixnap"
    }

    fn creates(&self, request: &HttpRequest) -> bool {
        // only a server create may bring a resource into being; token, tag and deprovision
        // requests are POSTs too
        request.method == HttpMethod::Post && request.url.path() == "/bmc/v1/servers"
    }

    fn serve(&self, world: &mut World, request: &HttpRequest, sent: u64) -> HttpResponse {
        if request.url.as_str() == TOKEN_URL {
            return issue_token(world);
        }
        if !authorized(world, request) {
            return expired_token();
        }

        let path = request.url.path().trim_start_matches('/').to_owned();
        let segments: Vec<&str> = path.split('/').collect();
        match (request.method, segments.as_slice()) {
            (HttpMethod::Get, ["bmc", "v1", "servers"]) => list(world, sent),
            (HttpMethod::Get, ["bmc", "v1", "servers", id]) => read(world, id),
            (HttpMethod::Post, ["bmc", "v1", "servers"]) => create(world, request),
            (HttpMethod::Post, ["bmc", "v1", "servers", id, "actions", "deprovision"]) => {
                deprovision(world, id, request)
            }
            (HttpMethod::Get, ["tag-manager", "v1", "tags"]) => list_tags(request),
            (HttpMethod::Post, ["tag-manager", "v1", "tags"]) => tag_exists(),
            _ => respond(404, &json!({ "message": "no route" })),
        }
    }

    fn error_body(&self, status: u16) -> Vec<u8> {
        let body = json!({ "message": format!("sim: {status}"), "validationErrors": [] });

        serde_json::to_vec(&body).expect("JSON encodes")
    }
}

/// Issues a token that names its own expiry, so checking it needs no stored state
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

/// Whether the request carries a token this fake issued that has not expired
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

/// The API gateway's 401, in its own fault shape rather than phoenixNAP's error schema
fn expired_token() -> HttpResponse {
    respond(
        401,
        &json!({ "fault": { "faultstring": "Invalid access token" } }),
    )
}

/// phoenixNAP's answer for a server ID it does not know, which is 403 rather than 404
fn refused() -> HttpResponse {
    respond(
        403,
        &json!({
            "message": "The request failed since this resource cannot be accessed by the provided credentials.",
            "validationErrors": [],
        }),
    )
}

/// The server `id` names, if it is shaped like a phoenixNAP ID: 24 lowercase hex digits
fn server_id(id: &str) -> Option<ResourceId> {
    let hex = id.len() == 24
        && id
            .chars()
            .all(|character| character.is_ascii_digit() || matches!(character, 'a'..='f'));

    hex.then(|| ResourceId::parse(id).ok()).flatten()
}

fn is_server(resource: &Resource) -> bool {
    resource.tags.kind == MachineKind::PnapServer
}

/// The server's status at `at`: `deleting` from its deprovision on, `powered-on` before
fn status_at(wire: &Value, at: u64) -> &'static str {
    match wire["deprovisionedAt"].as_u64() {
        Some(deprovisioned) if deprovisioned <= at => "deleting",
        _ => "powered-on",
    }
}

fn render(id: &ResourceId, wire: &Value, status: &str) -> Value {
    json!({
        "id": id.as_str(),
        "hostname": wire["hostname"],
        "status": status,
        "type": wire["type"],
        "location": wire["location"],
        "tags": wire["tags"],
    })
}

fn create(world: &mut World, request: &HttpRequest) -> HttpResponse {
    let body: Value = serde_json::from_slice(request.body.as_deref().unwrap_or_default())
        .expect("the adapter sends a JSON body");
    let assigned = body["tags"]
        .as_array()
        .expect("the adapter sends a tag list");
    // the inverse of the adapter's table for the assignments it sends: a valueless name is
    // the marker and `{name}-{value}` is every other core tag
    let flat: Vec<String> = assigned
        .iter()
        .map(|tag| {
            let name = tag["name"].as_str().expect("a tag has a name");
            tag["value"]
                .as_str()
                .map_or_else(|| name.to_owned(), |value| format!("{name}-{value}"))
        })
        .collect();
    let TagMatch::Managed(managed) = scheme().classify::<PnapKind>(&flat) else {
        panic!("the adapter tagged a server the scheme does not recognize: {flat:?}");
    };
    let location = body["location"].as_str().unwrap_or_default().to_owned();
    let server_type = body["type"].as_str().unwrap_or_default().to_owned();

    // a refusal acts on nothing, and phoenixNAP's 406 is what the adapter reads as no stock
    if world.refuses_stock() {
        world.log(format!(
            "phoenixnap: no {server_type} in stock at {location}"
        ));
        return respond(
            406,
            &json!({
                "message": format!("Server type {server_type} is out of stock at {location}"),
                "validationErrors": [],
            }),
        );
    }

    // a letter in the fixed prefix keeps these IDs apart from DigitalOcean's decimal ones
    let id = ResourceId::parse(format!("5fa1{:020x}", world.cloud.next_number()))
        .expect("a valid server ID");
    let tags: Vec<Value> = assigned
        .iter()
        .map(|tag| {
            json!({
                "id": format!("tag-{}", tag["name"].as_str().unwrap_or_default()),
                "name": tag["name"],
                "value": tag.get("value"),
                "isBillingTag": false,
                "createdBy": "USER",
            })
        })
        .collect();
    let wire = json!({
        "hostname": body["hostname"],
        "location": location,
        "type": server_type,
        "tags": tags,
        "deprovisionedAt": null,
    });
    let rendered = render(&id, &wire, "creating");
    let tags = ManagedTags {
        owner: managed.owner,
        generation: managed.generation,
        kind: managed.kind.into(),
        ceiling: managed.ceiling,
    };
    let resource = world.new_resource(tags, wire, false);
    world.cloud.add(id.clone(), resource);
    world.log(format!("phoenixnap: server {id} created at {location}"));

    respond(200, &rendered)
}

fn read(world: &World, id: &str) -> HttpResponse {
    let now = world.now;
    let found = server_id(id).and_then(|id| {
        let resource = world.cloud.resources.get(&id)?;
        (is_server(resource) && resource.is_readable(now))
            .then(|| render(&id, &resource.wire, status_at(&resource.wire, now)))
    });

    found.map_or_else(refused, |server| respond(200, &server))
}

fn deprovision(world: &mut World, id: &str, request: &HttpRequest) -> HttpResponse {
    let now = world.now;
    // the server goes either way, but without this flag the public IP block bought with it
    // stays on the account and keeps billing, which nothing else in the run would notice
    let body: Value =
        serde_json::from_slice(request.body.as_deref().unwrap_or_default()).unwrap_or_default();
    if body["deleteIpBlocks"] != json!(true) {
        world.violations.push(format!(
            "phoenixnap: server {id} deprovisioned without deleteIpBlocks, leaving its IP block \
             billing"
        ));
    }
    let Some(id) = server_id(id) else {
        return refused();
    };
    let Some(resource) = world
        .cloud
        .resources
        .get_mut(&id)
        .filter(|resource| is_server(resource) && resource.is_readable(now))
    else {
        return refused();
    };
    if !resource.wire["deprovisionedAt"].is_null() {
        return respond(
            409,
            &json!({ "message": "Server is being deleted", "validationErrors": [] }),
        );
    }
    resource.wire["deprovisionedAt"] = json!(now);
    world.start_delete(&id);
    world.log(format!("phoenixnap: server {id} deprovisioning"));

    respond(
        202,
        &json!("The server has been deprovisioned and related network setup is being updated."),
    )
}

fn list(world: &mut World, sent: u64) -> HttpResponse {
    let snapshot = world.snapshot_at(sent);
    let servers: Vec<Value> = world
        .cloud
        .resources
        .iter()
        .filter(|(_, resource)| is_server(resource) && resource.is_listed(snapshot))
        .map(|(id, resource)| render(id, &resource.wire, status_at(&resource.wire, snapshot)))
        .collect();

    respond(200, &Value::Array(servers))
}

/// Answers a Tag Manager search as an account that already holds every tag asked for
///
/// The world keeps no state outside its resources, and an account whose tags exist is
/// one the adapter meets on every run after its first, so the fake never needs to create
/// one.
fn list_tags(request: &HttpRequest) -> HttpResponse {
    let tags: Vec<Value> = request
        .url
        .query_pairs()
        .filter(|(name, _)| name == "name")
        .map(|(_, tag)| json!({ "id": format!("tag-{tag}"), "name": tag, "isBillingTag": false }))
        .collect();

    respond(200, &Value::Array(tags))
}

/// Answers a tag create as phoenixNAP does for a tag that already exists
fn tag_exists() -> HttpResponse {
    respond(
        409,
        &json!({ "message": "Tag already exists", "validationErrors": [] }),
    )
}

#[cfg(test)]
mod tests {
    use cloudlease_core::{
        ids::{Generation, OwnerId, ResourceId},
        tags::{Ceiling, OwnerTags},
        time::UnixMillis,
    };
    use cloudlease_machines::provider::{Locations, MachineKind, MachineSpec, PnapPlacement};
    use cloudlease_provider::{
        error::ProviderErrorCode,
        phoenixnap::{BootScript, Hostname, Location, OsImage, ServerSpec, ServerType, SshKeyIds},
        provider::{CloudProvider, Presence},
    };

    use crate::{
        Faults,
        api::providers,
        test_support::{block_on, settle, world},
        world::mins,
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

    fn placement(locations: &[&str]) -> MachineSpec {
        let locations: Vec<Location> = locations
            .iter()
            .map(|location| Location::parse(*location).unwrap())
            .collect();

        MachineSpec::PhoenixNap(PnapPlacement {
            server: ServerSpec {
                hostname: Hostname::parse("sim-a-1").unwrap(),
                location: locations[0].clone(),
                server_type: ServerType::parse("s3.c3.medium").unwrap(),
                os: OsImage::parse("ubuntu/jammy").unwrap(),
                boot: BootScript::parse("#!/bin/sh\n").unwrap(),
                ssh_key_ids: SshKeyIds::new(vec![ResourceId::parse("key-1").unwrap()]).unwrap(),
            },
            locations: Locations::new(locations).unwrap(),
        })
    }

    #[test]
    fn a_server_round_trips_through_the_real_adapter() {
        let sim = world(1, Faults::default());
        let providers = providers(&sim, None);
        let owner = owner();

        let id = block_on(&sim, providers.create(&owner, &placement(&["PHX"]))).unwrap();
        assert_eq!(id.as_str().len(), 24);
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::PnapServer, &id)).unwrap(),
            Presence::Present
        );
        // past the list lag, a tag search and the inventory both see it
        sim.borrow_mut().now += mins(2);
        let found = block_on(
            &sim,
            providers.find(&owner.owner, owner.generation, MachineKind::PnapServer),
        )
        .unwrap();
        assert_eq!(found, vec![id.clone()]);
        let inventory = block_on(&sim, providers.inventory()).unwrap();
        assert_eq!(inventory.managed.len(), 1);
        assert_eq!(inventory.managed[0].id, id);
        assert_eq!(inventory.managed[0].tags.kind, MachineKind::PnapServer);
        assert_eq!(inventory.managed[0].tags.owner, owner.owner);
        assert!(inventory.unrecognized.is_empty());

        block_on(&sim, providers.delete(MachineKind::PnapServer, &id)).unwrap();
        // a second delete meets phoenixNAP's 409 and the list's `deleting` and still succeeds
        block_on(&sim, providers.delete(MachineKind::PnapServer, &id)).unwrap();
        sim.borrow_mut().now += mins(6);
        assert_eq!(
            block_on(&sim, providers.presence(MachineKind::PnapServer, &id)).unwrap(),
            Presence::Absent
        );
        // a delete of a server already gone meets the 403 and an empty list
        block_on(&sim, providers.delete(MachineKind::PnapServer, &id)).unwrap();
    }

    #[test]
    fn a_location_out_of_stock_falls_through_to_the_next() {
        let mut fell_through = 0;
        for seed in 1..=300 {
            let sim = world(seed, Faults::default());
            let providers = providers(&sim, None);

            let result = block_on(
                &sim,
                providers.create(&owner(), &placement(&["PHX", "ASH"])),
            );
            // a create slower than the adapter's timeout lands after it gave up
            settle(&sim);
            let world = sim.borrow();
            let servers: Vec<_> = world.cloud.resources.iter().collect();
            let refused = world.stats.out_of_stock;
            if refused == 2 {
                assert_eq!(
                    result.unwrap_err().code,
                    ProviderErrorCode::NoCapacity,
                    "seed {seed}"
                );
                assert!(servers.is_empty(), "seed {seed}");
                continue;
            }
            // a refusal acted on nothing, so the only server is at the first location that
            // did not refuse
            let expected = ["PHX", "ASH"][usize::try_from(refused).unwrap()];
            assert_eq!(servers.len(), 1, "seed {seed}");
            assert_eq!(servers[0].1.wire["location"], expected, "seed {seed}");
            assert_eq!(servers[0].1.tags.kind, MachineKind::PnapServer);
            match result {
                Ok(id) => assert_eq!(*servers[0].0, id, "seed {seed}"),
                // the slowest requests outlast the adapter's timeout even with HTTP faults
                // off, and the provider still acts on the create, so the server exists
                Err(error) => assert_eq!(error.code, ProviderErrorCode::Timeout, "seed {seed}"),
            }
            if refused == 1 {
                fell_through += 1;
            }
        }
        // at 3% a location, some of 300 seeds refuse at the first location
        assert!(
            fell_through > 0,
            "no seed refused stock at the first location"
        );
    }
}
