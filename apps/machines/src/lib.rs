//! The cloudlease machines Worker: temporary DigitalOcean, phoenixNAP, Latitude.sh, AWS
//! Spot and GCP Compute Engine machines whose lifetime Cloudflare enforces, so no machine
//! depends on an agent to be deleted
//!
//! It serves the temporary machines contract (`/v1/runs`, `/v1/leases`) to homebased:
//!
//! - **`Run`** Durable Object, one per run: the owner of every machine of the run. It keeps
//!   the run and machine records, the core holdings, and the hashes of the lease tokens. Its
//!   alarm ends leases at their heartbeat or hard deadline, releases the run's machines when
//!   they spend the run's cap, deletes and confirms their resources, and returns their
//!   permits.
//! - **`Gate`** Durable Object: the core capacity gate, weighted in cents per hour, whose
//!   limit is the hourly spend cap.
//! - **`RunIndex`** Durable Object: every run, recorded before the run admits a machine, so
//!   the operator's spend report (`GET /v1/spend`) and the runs report (`GET /v1/runs`) can
//!   find the runs to ask.
//! - **`Monitor`** Durable Object: consecutive sweep failures, so a failing owner alerts on
//!   its third sweep in a row rather than on every one.
//! - A cron sweep every 5 minutes that deletes every resource with the app's tag prefix that
//!   no live lease claims, droplets, phoenixNAP servers, Latitude.sh servers and
//!   their user data, EC2 instances in every region of `AWS_REGIONS`, and Compute Engine
//!   instances in `GCP_PROJECT` alike, and alerts on orphans.
//!
//! Each machine class names its provider. Alerts go to the ntfy topic in `NTFY_URL`. The
//! Worker has an optional DigitalOcean token, optional phoenixNAP credentials, an optional
//! Latitude.sh key and project, optional AWS keys for its own IAM user, optional GCP service
//! account key pinned to one project, and its own tag prefix, so it cannot touch another
//! app's resources.

#[cfg(target_arch = "wasm32")]
mod app;

use std::time::Duration;

use cloudlease_machines::object::MAX_PERMIT_TTL;
use cloudlease_provider::sweep::ConfirmPolicy;
use cloudlease_worker::{
    aws::AwsBindings, capacity::CapacityConfig, digitalocean::DigitalOceanBindings,
    gcp::GcpBindings, latitude::LatitudeBindings, phoenixnap::PhoenixNapBindings,
    sweep::SweepConfig,
};

/// The namespace binding of the run objects
pub const RUNS: &str = "RUNS";
/// The namespace binding of the hourly spend gate
pub const GATE: &str = "GATE";
/// The name of the one gate object
pub const GATE_OBJECT: &str = "global";
/// The namespace binding of the sweep monitor
pub const MONITOR: &str = "MONITOR";
/// The name of the one monitor object
pub const MONITOR_OBJECT: &str = "global";

/// The namespace binding of the run index
pub const RUN_INDEX: &str = "RUN_INDEX";
/// The name of the one run index object
pub const RUN_INDEX_OBJECT: &str = "global";

/// The variable holding the JSON configuration
pub const CONFIG_VAR: &str = "MACHINES_CONFIG";
/// The secret mapping each client app to the SHA-256 of its token
pub const CLIENT_TOKENS: &str = "CLIENT_TOKENS";
/// The optional secret holding the SHA-256 (lowercase hex) of the operator token, the
/// read-only bearer of `GET /v1/spend`, `GET /v1/classes` and `GET /v1/runs`; without it the
/// spend report refuses every caller
pub const OPERATOR_TOKEN_SHA256: &str = "OPERATOR_TOKEN_SHA256";
/// The secret holding the ntfy topic URL
pub const NTFY_URL: &str = "NTFY_URL";
/// The optional secret holding an ntfy access token
pub const NTFY_TOKEN: &str = "NTFY_TOKEN";

/// The DigitalOcean bindings
pub const DIGITALOCEAN: DigitalOceanBindings<'static> = DigitalOceanBindings {
    token: "DIGITALOCEAN_TOKEN",
    api_url: Some("DIGITALOCEAN_API_URL"),
    tag_prefix: "CLOUDLEASE_TAG_PREFIX",
};

/// The phoenixNAP bindings; a Worker without the two secrets refuses phoenixNAP classes
pub const PHOENIXNAP: PhoenixNapBindings<'static> = PhoenixNapBindings {
    client_id: "PNAP_CLIENT_ID",
    client_secret: "PNAP_CLIENT_SECRET",
    api_url: Some("PNAP_API_URL"),
    token_url: Some("PNAP_TOKEN_URL"),
    tag_prefix: "CLOUDLEASE_TAG_PREFIX",
};

/// The Latitude.sh bindings; a Worker without the key and project refuses Latitude.sh classes
pub const LATITUDE: LatitudeBindings<'static> = LatitudeBindings {
    api_key: "LATITUDE_API_KEY",
    project: "LATITUDE_PROJECT",
    api_url: Some("LATITUDE_API_URL"),
    tag_prefix: "CLOUDLEASE_TAG_PREFIX",
};

/// The AWS bindings; a Worker without the two key secrets refuses AWS classes, and one whose
/// `AWS_REGIONS` does not list a class's region refuses that class
pub const AWS: AwsBindings<'static> = AwsBindings {
    access_key_id: "AWS_ACCESS_KEY_ID",
    secret_access_key: "AWS_SECRET_ACCESS_KEY",
    regions: "AWS_REGIONS",
    endpoint: Some("AWS_EC2_URL"),
    tag_prefix: "CLOUDLEASE_TAG_PREFIX",
};

/// The GCP bindings; a Worker without the service account key and pinned project refuses GCP
/// classes, and a key or project that disagrees with `gcp_launch` fails health and creates
pub const GCP: GcpBindings<'static> = GcpBindings {
    service_account_key: "GCP_SERVICE_ACCOUNT_KEY",
    project: "GCP_PROJECT",
    service_account_email: Some("GCP_SERVICE_ACCOUNT_EMAIL"),
    endpoint: Some("GCP_API_BASE"),
    token_endpoint: Some("GCP_TOKEN_URL"),
    tag_prefix: "CLOUDLEASE_TAG_PREFIX",
};

/// The hourly spend gate: every permit weighs its class's price in cents per hour, and the
/// limit is the most the app's machines may cost per hour, counting each until its resources
/// are confirmed gone
pub const GATE_CONFIG: CapacityConfig = CapacityConfig {
    limit_var: "HOURLY_SPEND_CAP_CENTS",
    // a missing setting fails closed at $1/hour
    default_limit: 100,
    max_limit: u16::MAX,
    // a permit lives as long as its lease can, plus a margin for deletion
    max_ttl: MAX_PERMIT_TTL,
};

/// The tag sweep
pub const SWEEP: SweepConfig<'static> = SweepConfig {
    owner_binding: RUNS,
    capacity: Some((GATE, GATE_OBJECT)),
    confirm: ConfirmPolicy {
        reads: 10,
        pause: Duration::from_secs(3),
    },
    // a run object answers from its own SQLite, so 5 seconds means it is stalled; a timeout
    // only keeps its resources below their ceiling until the next sweep
    owner_timeout: Duration::from_secs(5),
};

/// How long the spend and runs reports wait on one run object before listing it as
/// unanswered
///
/// A run object answers from its own SQLite, as it does the sweep, so 5 seconds means it is
/// stalled.
pub const RUN_ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// The longest the spend and runs reports spend asking run objects; a run not asked or not
/// answered by then is listed as unanswered, so a partial report still reaches a client whose
/// read gives up after 30 seconds, as `cloudlease` does
pub const RUN_FANOUT_BUDGET: Duration = Duration::from_secs(20);

/// How many run objects the spend and runs reports ask at once, the Workers limit on
/// simultaneous open connections, so a call waiting for a connection never runs down its own
/// timeout
pub const RUN_FANOUT: usize = 6;

/// The Worker's build version, such as `0.1.0+0123456789ab`, stamped by `build.rs`: the
/// package version, the commit, and `-dirty` when tracked files differed from it
pub const BUILD_VERSION: &str = env!("CLOUDLEASE_BUILD_VERSION");

#[cfg(target_arch = "wasm32")]
pub use app::GithubJobs;

/// Namespace for the GitHub job coordinator
pub const GITHUB_JOBS: &str = "GITHUB_JOBS";
/// One coordinator enforces capacity across repositories
pub const GITHUB_JOBS_OBJECT: &str = "global";
/// Optional runner policy and label routes
pub const GITHUB_ACTIONS_CONFIG: &str = "GITHUB_ACTIONS_CONFIG";
/// Shared secret for webhook signatures
pub const GITHUB_WEBHOOK_SECRET: &str = "GITHUB_WEBHOOK_SECRET";
/// GitHub App issuer
pub const GITHUB_APP_ID: &str = "GITHUB_APP_ID";
/// GitHub App signing key
pub const GITHUB_APP_PRIVATE_KEY: &str = "GITHUB_APP_PRIVATE_KEY";
/// Alternative fine-grained token
pub const GITHUB_ACTIONS_TOKEN: &str = "GITHUB_ACTIONS_TOKEN";
/// Optional GitHub REST endpoint
pub const GITHUB_API_BASE: &str = "GITHUB_API_BASE";
