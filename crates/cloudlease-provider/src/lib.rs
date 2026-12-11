//! The cloud provider boundary for cloudlease, the cleanup that drives it, and the
//! DigitalOcean, phoenixNAP, Latitude.sh, AWS, GCP and Vast.ai adapters
//!
//! Nothing here depends on a Worker runtime: clients take an injected [`http::HttpTransport`]
//! and [`http::Runtime`], so the cleanup rules run under plain `cargo test`.
//!
//! - [`provider::CloudProvider`]: create, delete, presence, find by tags, inventory
//! - [`trust`]: the trusted and untrusted zones, and the boot data each accepts
//! - [`owner`]: the owner side of a lease over any [`owner::OwnerStore`]: save, create, alarm
//! - [`reaper::reap`]: one delete-and-confirm pass over a releasing holding
//! - [`sweep::run_sweep`]: one tag sweep over any owners and capacity gate
//! - [`sweep::delete_doomed`]: deletes the resources a sweep doomed, lowest rank first
//! - [`firewall::IngressPolicy`]: inbound access for one generation, an optional capability
//! - [`digitalocean`]: droplets over the DigitalOcean v2 API
//! - [`phoenixnap`]: Bare Metal Cloud servers over the phoenixNAP BMC v1 API
//! - [`latitude`]: bare metal servers and their user data over the Latitude.sh API
//! - [`aws`]: EC2 Spot instances over the EC2 Query API, and security group ingress
//! - [`gcp`]: Spot, On-Demand and Flex-start Compute Engine VMs in one pinned project
//! - [`vast`]: rented GPU instances over the Vast.ai REST API, tagged by label
//! - [`rest`]: retry, backoff and URL rules the REST clients share

pub mod aws;
pub mod digitalocean;
pub mod error;
pub mod firewall;
pub mod gcp;
pub mod http;
pub mod latitude;
pub mod owner;
pub mod phoenixnap;
pub mod provider;
pub mod reaper;
pub mod rest;
pub mod sweep;
pub mod trust;
mod validated;
pub mod vast;
