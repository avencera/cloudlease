//! Rules of the cloudlease machines app: temporary machines for batch jobs, each one a
//! lease that Cloudflare ends even when no agent is running
//!
//! A client app (homebased) opens a **run** with a machine class, a size limit and a
//! deadline, then asks for **machines**. Each machine is one generation of the run's owner
//! object, so the core's holdings, tags, sweep and capacity rules apply unchanged. This crate
//! holds everything that needs no Worker runtime:
//!
//! - [`alert`]: what the Worker alerts on, and how often
//! - [`config`]: classes, providers, prices, caps and the lease policy
//! - [`catalog`]: what an AWS class needs, and the instance types and zones that meet it
//! - [`money`]: prices, billing, accrued spend and when a run reaches its cap
//! - [`provider`]: the providers a class can name, behind one cloud provider
//! - [`ids`]: run and lease identifiers that route themselves to their run object
//! - [`token`]: client and lease tokens, stored only as hashes
//! - [`boot`]: validating the client's boot data and rendering the droplet's user data
//! - [`run`]: run and machine records, admission, release reasons and the wire views
//! - [`spend`]: accrued spend across runs, for the operator's spend report
//! - [`spot`]: what an AWS Spot machine actually cost, beside the ceiling the caps count
//! - [`inspect`]: the classes and runs reports, scoped to the caller
//! - [`wire`]: request and response bodies of the HTTP contract and its error codes
//! - [`time`]: RFC 3339 times on the wire

pub mod alert;
pub mod boot;
pub mod catalog;
pub mod config;
pub mod cpu;
pub mod github;
pub mod ids;
pub mod inspect;
pub mod money;
pub mod object;
pub mod provider;
pub mod run;
pub mod spend;
pub mod spot;
pub mod time;
pub mod token;
pub mod wire;
