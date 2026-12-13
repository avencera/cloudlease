//! Deterministic simulation testing for cloudlease
//!
//! [`run`] drives the machines app's run objects, the tag sweep and the capacity gate
//! against fake provider APIs that lose create responses, delay visibility in lists, page,
//! refuse creates for stock, reclaim servers and fail in seeded weather, with a clock that
//! skips straight to the next event. Every choice comes from one seed, so a failing seed
//! replays exactly.
//!
//! The run objects are the real handlers of [`cloudlease_machines::object`], over storage and
//! alarms shaped like a Durable Object's that fail writes, lose unflushed writes on a reset
//! and fire late, early or twice. They create through the real DigitalOcean, phoenixNAP,
//! Latitude.sh, EC2 and GCP adapters, whose requests cross a seeded HTTP transport that answers
//! 5xx and 429, refuses, times out, and loses answers after the provider acted. The sweep is
//! [`cloudlease_provider::sweep::run_sweep`]. What is simulated around them is the clients,
//! the gate's storage, the network between objects and the providers.
//!
//! After every step the run checks that:
//!
//! - the gate never holds more units than its limit, nor two permits for one generation
//! - no permit an object holds is counted for another object or held by one too
//! - every billed resource still running belongs to an admitted machine and is counted by
//!   its permit at the run's units, and no machine bills for two, so a permit is never
//!   returned, by its object or by the sweep, while its server can still bill
//! - no resource outlives the holding that recorded it as released
//! - every object with a lease, a release, a pending create or a permit return pending has
//!   an alarm in time, and an alarm pass ends every expired lease before its first provider
//!   call
//! - no lease stays leased more than [`MAX_EXPIRY_LAG`] after it expired, whatever the
//!   provider is doing
//!
//! After the active period the cloud turns healthy and clients ask for no new machines. Work
//! already under way goes on: a machine asked for earlier may still be admitted and created,
//! and running clients still heartbeat and release. Once the drain ends, nothing may be left
//! in the cloud or pending, every holding must be released and every permit back.

mod api;
mod app;
mod check;
mod client;
mod cloud;
mod driver;
mod exec;
mod gate;
pub mod github;
mod http;
mod rng;
mod store;
mod world;

pub use check::{MAX_EXPIRY_LAG, MAX_TWIN_LIFE};
pub use driver::{Config, Failure, Summary, run};
pub use world::{PerProvider, Stats};

#[cfg(test)]
mod test_support;

/// A deliberate bug in the simulated app, so a test can show the checks catch it
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sabotage {
    /// Owners return a permit as soon as the client releases its lease, before the
    /// resources are confirmed gone
    ReturnPermitOnRelease,
    /// Owners never return their permits, which the sweep must then release once they turn
    /// suspect
    KeepPermits,
    /// A run object's alarm never moves earlier, as if it ignored a sooner wake
    AlarmNeverEarlier,
}

/// Faults beyond the provider contract cloudlease relies on, off by default
///
/// Each one models a real provider behavior outside what the core assumes, so a run with it
/// on shows what the gap costs rather than checking the code.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Faults {
    /// Reads and deletes by ID miss a new resource for up to 20 seconds after its create
    /// answered, as EC2's `DescribeInstances` and `TerminateInstances` may answer
    /// `InvalidInstanceID.NotFound` right after a launch
    pub id_read_lag: bool,
    /// A create request the network delivers twice makes two resources for one generation,
    /// as a provider or proxy that retries a non-idempotent POST would
    ///
    /// The holding records only the ID its response named, so once that ID is recorded the
    /// twin is unclaimed and only the sweep deletes it: it may outlive its holding's release,
    /// and a billed twin may run after the permit counting it is returned, until the sweep
    /// reaches it. A run with this on checks every twin is gone within [`MAX_TWIN_LIFE`] of
    /// its holding last claiming it instead.
    pub twin_creates: bool,
}
