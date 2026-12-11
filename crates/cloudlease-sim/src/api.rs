//! The real provider adapters the simulated app uses, each over [`SimHttp`] and its fake
//! API, combined as the machines app combines them

pub(crate) mod aws;
pub(crate) mod digitalocean;
pub(crate) mod gcp;
pub(crate) mod latitude;
pub(crate) mod phoenixnap;

use std::rc::Rc;

use cloudlease_core::ids::OwnerId;
use cloudlease_machines::provider::{Optional, Providers};
use cloudlease_provider::{
    digitalocean::{ClientOptions, DigitalOcean, DigitalOceanClient, DigitalOceanToken},
    latitude::{ClientOptions as LatitudeOptions, Latitude, LatitudeApiKey, LatitudeClient, Slug},
    phoenixnap::{self as pnap, PhoenixNap, PhoenixNapClient, PnapCredentials},
};
use url::Url;

use crate::{
    cloud::scheme,
    http::{FakeApi, SimHttp, SimRuntime},
    world::Sim,
};

/// Every provider of the simulated app
pub(crate) type SimProviders = Providers<
    DigitalOcean<SimHttp, SimRuntime>,
    PhoenixNap<SimHttp, SimRuntime>,
    Latitude<SimHttp, SimRuntime>,
    aws::SimAws,
    gcp::SharedGcp,
>;

/// Builds the providers whose requests leave through `owner`'s output gate, or through none
/// for the sweep
pub(crate) fn providers(sim: &Sim, owner: Option<&OwnerId>) -> SimProviders {
    let runtime = SimRuntime { sim: sim.clone() };
    let http = |api: Rc<dyn FakeApi>| SimHttp {
        sim: sim.clone(),
        api,
        owner: owner.cloned(),
    };

    let options = ClientOptions::new(DigitalOceanToken::parse("sim-token").expect("a token"))
        .and_then(|options| {
            options.with_base_url(Url::parse(digitalocean::BASE_URL).expect("a URL"))
        })
        .expect("valid DigitalOcean options");
    let digitalocean = DigitalOcean::new(
        DigitalOceanClient::new(
            options,
            http(Rc::new(digitalocean::DigitalOceanApi)),
            runtime.clone(),
        ),
        scheme(),
    );

    let options = PnapCredentials::parse("sim-client", "sim-secret")
        .and_then(pnap::ClientOptions::new)
        .and_then(|options| options.with_api_url(Url::parse(phoenixnap::API_URL).expect("a URL")))
        .and_then(|options| {
            options.with_token_url(Url::parse(phoenixnap::TOKEN_URL).expect("a URL"))
        })
        .expect("valid phoenixNAP options");
    let phoenixnap = PhoenixNap::new(
        PhoenixNapClient::new(
            options,
            http(Rc::new(phoenixnap::PhoenixNapApi)),
            runtime.clone(),
        ),
        scheme(),
    );

    let options = LatitudeOptions::new(LatitudeApiKey::parse("sim-key").expect("a key"))
        .and_then(|options| options.with_base_url(Url::parse(latitude::BASE_URL).expect("a URL")))
        .expect("valid Latitude.sh options");
    let latitude = Latitude::new(
        LatitudeClient::new(
            options,
            http(Rc::new(latitude::LatitudeApi)),
            runtime.clone(),
        ),
        scheme(),
        Slug::parse(latitude::PROJECT).expect("a project slug"),
    );

    let aws = aws::SimAws::new(http(Rc::new(aws::Ec2Api)), runtime);
    let gcp = gcp::cached_provider(sim, owner);

    Providers::new(
        Optional::Configured(digitalocean),
        Optional::Configured(phoenixnap),
        Optional::Configured(latitude),
        Optional::Configured(aws),
        Optional::Configured(gcp),
    )
}
