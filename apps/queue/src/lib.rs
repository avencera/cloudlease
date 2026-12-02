//! The untrusted cloudlease queue Worker: leased-work queues and managed worker pools
//!
//! One deployment, `cloudlease-queue`, holds the queue gateway and its Durable Objects. It
//! rents machines only from untrusted providers: Vast.ai instances inside this Worker, and
//! Modal sandboxes through the external command-only adapter. It holds no key of a trusted
//! provider, so a leaked worker credential or a hostile host reaches nothing the trusted
//! `cloudlease-machines` Worker owns.
//!
//! - [`gateway`] routes every `/v1/*` request and forwards the exact request bytes to the
//!   queue's Durable Object, so protocol v2 and v3 digests stay byte for byte
//! - [`queue_object`] owns one queue: authentication, transitions, mutation replay, the event
//!   audit and lease-expiry alarms; [`service`] holds those transitions as synchronous
//!   functions over a [`store::QueueStore`], so they run under plain `cargo test`
//! - [`catalog_object`] and [`profile_object`] hold the queue catalog and the immutable
//!   worker profiles
//! - [`pool_object`] owns one managed pool. A Vast.ai worker is a `cloudlease-core` holding
//!   whose instance carries the pool's tags in its label, counted against the hourly spend
//!   gate and the pool's own spend cap until its absence is proved
//! - [`gate`] is the hourly spend gate, the `cloudlease-core` capacity gate weighted in
//!   cents per hour
//! - [`monitor`] keeps sweep failure streaks, and [`sweep`] runs the 5-minute Vast.ai tag
//!   sweep from the cron trigger
//! - [`alert`] decides what alerts and how often; [`alerts`] posts them to ntfy

#![deny(missing_docs)]

pub mod alert;
pub mod alerts;
pub mod authority;
pub mod catalog_object;
pub mod gate;
pub mod gateway;
pub mod monitor;
pub mod pool_object;
pub mod profile_object;
pub mod queue_object;
pub mod service;
pub mod spend;
pub mod store;
pub mod sweep;
pub mod wire;

use std::time::Duration;

use cloudlease_provider::sweep::ConfirmPolicy;
use cloudlease_worker::{capacity::CapacityConfig, sweep::SweepConfig, vast::VastBindings};
use worker::{
    Context, Date, Env, Request, Response, Result, ScheduleContext, ScheduledEvent, event,
};

/// The namespace binding of the managed pool objects, addressed by pool ID
pub const MANAGED_POOLS: &str = "MANAGED_POOLS";
/// The namespace binding of the hourly spend gate
pub const GATE: &str = "GATE";
/// The name of the one gate object
pub const GATE_OBJECT: &str = "global";
/// The namespace binding of the sweep monitor
pub const MONITOR: &str = "MONITOR";
/// The name of the one monitor object
pub const MONITOR_OBJECT: &str = "global";

/// The variable holding the tag prefix of every Vast.ai instance this Worker rents
pub const TAG_PREFIX: &str = "CLOUDLEASE_TAG_PREFIX";
/// The variable holding the default spend cap of a pool that names none, in US cents
pub const QUEUE_RUN_SPEND_CAP_CENTS: &str = "QUEUE_RUN_SPEND_CAP_CENTS";
/// The pool spend cap when [`QUEUE_RUN_SPEND_CAP_CENTS`] is not set, which fails closed at $10
pub const DEFAULT_RUN_SPEND_CAP_CENTS: u64 = 1_000;
/// The secret holding the ntfy topic URL
pub const NTFY_URL: &str = "NTFY_URL";
/// The optional secret holding an ntfy access token
pub const NTFY_TOKEN: &str = "NTFY_TOKEN";

/// The Vast.ai bindings; a Worker without `VAST_API_KEY` refuses Vast.ai pools and skips
/// the sweep
pub const VAST: VastBindings<'static> = VastBindings {
    api_key: "VAST_API_KEY",
    api_url: Some("VAST_API_URL"),
    tag_prefix: TAG_PREFIX,
};

/// The longest worker lifetime a profile may set, seven days
pub const MAX_WORKER_SECONDS: u64 = 7 * 24 * 60 * 60;

/// The hourly spend gate: every Vast.ai permit weighs its profile's highest hourly price in
/// cents, and the limit is the most the pool workers not yet proven gone may cost per hour
pub const GATE_CONFIG: CapacityConfig = CapacityConfig {
    limit_var: "HOURLY_SPEND_CAP_CENTS",
    // a missing setting fails closed at $1/hour
    default_limit: 100,
    max_limit: u16::MAX,
    // a permit lives as long as the longest worker can, plus a margin for deletion
    max_ttl: Duration::from_secs(MAX_WORKER_SECONDS + pool_object::PERMIT_MARGIN.as_secs()),
};

/// The Vast.ai tag sweep
pub const SWEEP: SweepConfig<'static> = SweepConfig {
    owner_binding: MANAGED_POOLS,
    capacity: Some((GATE, GATE_OBJECT)),
    confirm: ConfirmPolicy {
        reads: 10,
        pause: Duration::from_secs(3),
    },
    // a pool object answers from its own SQLite, so 5 seconds means it is stalled; a timeout
    // only keeps its instances below their ceiling until the next sweep
    owner_timeout: Duration::from_secs(5),
};

/// Serves every inbound HTTP request through the stateless gateway
#[event(fetch)]
pub async fn fetch(request: Request, env: Env, _context: Context) -> Result<Response> {
    let response = gateway::route(request, env).await?;
    // Durable Object fetch responses have immutable header guards
    let headers = response.headers().clone();
    headers.set("cache-control", "private, no-store")?;
    headers.set("vary", "authorization")?;

    Ok(response.with_headers(headers))
}

/// Runs the Vast.ai tag sweep on the cron trigger
#[event(scheduled)]
pub async fn scheduled(_event: ScheduledEvent, env: Env, _context: ScheduleContext) {
    sweep::run(&env).await;
}

/// Returns the runtime's current time in whole Unix seconds
///
/// Time comes from the Workers runtime rather than from a domain type, so
/// nothing in [`service`] or [`cloudlease_queue`] reads a clock.
#[must_use]
pub fn unix_seconds() -> i64 {
    i64::try_from(Date::now().as_millis() / 1_000).unwrap_or(i64::MAX)
}
