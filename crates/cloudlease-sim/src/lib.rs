//! Deterministic simulation testing for cloudlease
//!
//! [`run`] drives owners, the tag sweep and the capacity gate against a fake cloud that loses
//! create responses, delays visibility in tag searches and inventories, reclaims servers,
//! and fails in seeded weather, with a clock that skips straight to the next event. Every
//! choice comes from one seed, so a failing seed replays exactly.
//!
//! The owners run the same holding, save, create and alarm code as the Worker glue
//! ([`cloudlease_provider::owner`]), and the sweep is [`cloudlease_provider::sweep::run_sweep`].
//! What is simulated around them is the app (admission, permit return, presence checks,
//! modelled on the machines app's run object), the gate's storage, the network between
//! objects and the cloud.
//!
//! After every step the run checks that:
//!
//! - the gate never holds more units than its limit, nor two permits for one generation
//! - no permit an owner holds is counted for another owner or held by one too
//! - every billed resource still running is counted by a permit, so a permit is never
//!   returned, by its owner or by the sweep, while its server can still bill
//! - no resource outlives the holding that recorded it as released
//! - every owner with a lease, a release or a permit return pending has an alarm in time,
//!   and an alarm pass ends every expired lease before its first provider call
//! - no lease stays leased more than [`MAX_EXPIRY_LAG`] after it expired, whatever the
//!   provider is doing
//!
//! After the active period the cloud turns healthy and clients ask for no new machines. Work
//! already under way goes on: a machine asked for earlier may still be admitted and created,
//! and running clients still heartbeat and release. Once the drain ends, nothing may be left
//! in the cloud, every holding must be released and every permit back.

mod check;
mod cloud;
mod driver;
mod exec;
mod gate;
mod owner;
mod rng;
mod world;

pub use check::MAX_EXPIRY_LAG;
pub use driver::{Config, Failure, Summary, run};
pub use world::Stats;

/// A deliberate bug in the simulated app, so a test can show the checks catch it
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sabotage {
    /// Owners return a permit as soon as the client releases its lease, before the
    /// resources are confirmed gone
    ReturnPermitOnRelease,
    /// Owners never return their permits, which the sweep must then release once they turn
    /// suspect
    KeepPermits,
}

/// Faults beyond the provider contract cloudlease relies on, off by default
///
/// Each one models a real provider behavior outside what the core assumes, so a run with it
/// on shows what the gap costs rather than checking the code.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Faults {
    /// Reads and deletes by ID miss a new resource for up to 20 seconds after its create
    /// answered, as EC2's `DescribeInstances` and `TerminateInstances` may answer
    /// `InvalidInstanceID.NotFound` right after `RunInstances`
    pub id_read_lag: bool,
}
