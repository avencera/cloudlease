//! Request and response bodies of the HTTP contract and its error codes
//!
//! The contract is the "Temporary machines contract" section of the cloudlease design note;
//! homebased is its only client. Every body is JSON with snake_case fields, times are
//! RFC 3339 in UTC, and every error is `{ "error": { code, message, retryable } }`.
//!
//! [`RunCall`] is internal: the public Worker authenticates a request, parses its body into a
//! typed action and sends it to the run's Durable Object, which trusts it.

use std::num::NonZeroU64;

use cloudlease_core::ids::Generation;
use serde::{Deserialize, Serialize};

use crate::{
    boot::BootPayload,
    cpu::CpuWindow,
    ids::{AppName, ClassName, Hostname, MachineId, RequestId, RunId, RunName},
    money::Dollars,
    time::Timestamp,
    token::TokenHash,
};

/// `POST /v1/runs`
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRunRequest {
    /// The client's idempotency key
    pub request_id: RequestId,
    /// A display name, such as the pool's
    pub name: RunName,
    /// The machine class every lease of the run uses
    pub class: ClassName,
    /// The most leases of the run that may be live at once
    pub max_machines: u16,
    /// No lease of the run outlives this
    pub deadline_at: Timestamp,
    /// The most the run may spend, in US cents; at most the config's `run_spend_cap_usd`,
    /// which applies when it is absent
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_cap_cents: Option<NonZeroU64>,
}

/// `POST /v1/runs/{run_id}/machines`
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateMachineRequest {
    /// The client's idempotency key, homebased's slot ID
    pub request_id: RequestId,
    /// The machine's hostname and droplet name
    pub hostname: Hostname,
    /// Files to write and commands to run at first boot
    pub boot: BootPayload,
    /// How long the machine must be able to work once booted, such as the job's kill-after;
    /// a create whose run deadline or spend cap leaves less is refused before any capacity
    /// is bought
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_runtime_secs: Option<NonZeroU64>,
}

/// Why a client releases a run
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunReleaseReason {
    /// The client asked
    Requested,
}

/// `POST /v1/runs/{run_id}/release`
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseRunRequest {
    /// Why
    pub reason: RunReleaseReason,
}

/// Why a client or a machine releases a lease
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseReleaseReason {
    /// The client or the machine asked
    Requested,
    /// The machine had no work for its idle limit
    Idle,
    /// The machine's work is done
    Done,
}

/// `POST /v1/leases/{lease_id}/release`
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseLeaseRequest {
    /// Why
    pub reason: LeaseReleaseReason,
}

/// `POST /v1/leases/{lease_id}/renew`, whose body is `{}`
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RenewRequest {}

/// Where a run is in its life
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// It takes new machines
    Open,
    /// It takes no new machines and some of its machines may still exist
    Releasing,
    /// It takes no new machines and every machine of it is confirmed gone
    Released,
}

/// Where a lease is in its life
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseState {
    /// The droplet is being created or has not been recorded, and the machine has not renewed
    Provisioning,
    /// The droplet exists or the machine has renewed
    Running,
    /// The lease ended and its resources are being deleted
    Releasing,
    /// Every resource of the lease is confirmed gone
    Released,
}

/// Why a lease ended
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseReason {
    /// The client or the machine asked
    Requested,
    /// The machine had no work for its idle limit
    Idle,
    /// The machine's work is done
    Done,
    /// The machine stopped renewing
    HeartbeatLapsed,
    /// The lease reached its hard deadline
    HardDeadline,
    /// The client released the run
    RunReleased,
    /// The run reached its spend cap
    SpendCap,
    /// The provider refused to create the machine
    CreateFailed,
    /// The provider took the machine back while its lease was live, such as an AWS Spot
    /// interruption, or it disappeared some other way
    Interrupted,
}

impl From<LeaseReleaseReason> for ReleaseReason {
    fn from(reason: LeaseReleaseReason) -> Self {
        match reason {
            LeaseReleaseReason::Requested => Self::Requested,
            LeaseReleaseReason::Idle => Self::Idle,
            LeaseReleaseReason::Done => Self::Done,
        }
    }
}

/// Who ended a lease
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleasedBy {
    /// The client app, with its client token
    Client,
    /// The machine, with its lease token
    Machine,
    /// cloudlease: a deadline, a lapsed heartbeat, a cap or a failed create
    Cloudlease,
}

/// A started release
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReleaseView {
    /// Why
    pub reason: ReleaseReason,
    /// Who
    pub by: ReleasedBy,
    /// When
    pub at: Timestamp,
    /// Whether the provider refused the create for lack of capacity in every place the
    /// class names, so nothing was created or billed and its hourly-cap permit is due back
    /// at once (the run's alarm retries a return that failed)
    ///
    /// The reason is `create_failed`, or the reason the lease had already ended with when
    /// the refusal came, such as `run_released` for a run released during the create.
    #[serde(default)]
    pub out_of_stock: bool,
}

/// A lease as the API returns it
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct LeaseView {
    /// The lease
    pub lease_id: MachineId,
    /// Its run
    pub run_id: RunId,
    /// The create's idempotency key
    pub request_id: RequestId,
    /// The machine's hostname
    pub hostname: Hostname,
    /// Where it is in its life
    pub state: LeaseState,
    /// When cloudlease created it
    pub created_at: Timestamp,
    /// When it ends whatever happens
    pub hard_deadline_at: Timestamp,
    /// When it ends unless renewed; its last value once ended
    pub heartbeat_deadline_at: Timestamp,
    /// Its release, once started
    pub release: Option<ReleaseView>,
    /// When every resource was confirmed gone
    pub gone_at: Option<Timestamp>,
    /// Where EC2 launched an AWS Spot machine and what it actually costs, once the launch
    /// named its pool; absent for other providers
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spot: Option<AwsSpotView>,
}

/// An AWS Spot machine's pool, price and actual cost
///
/// The actual cost is what AWS bills for the instance, its root volume and public IPv4
/// address: per second with a one minute minimum, each instance hour at the Spot price in
/// effect when it starts, and no instance charge when EC2 interrupts it in its first hour. It
/// never replaces the ceiling the run's caps count.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AwsSpotView {
    /// The instance type EC2 chose
    pub instance_type: String,
    /// The Availability Zone EC2 chose
    pub availability_zone: String,
    /// The Spot price in effect when the machine was gone, or now while it may exist;
    /// absent when it could not be read
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spot_price_per_hour_usd: Option<Dollars>,
    /// What the root volume and public IPv4 address cost per hour
    pub overhead_per_hour_usd: Dollars,
    /// What the machine has cost so far, or in all once it is gone; absent when its Spot
    /// price could not be read
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_cost_usd: Option<Dollars>,
    /// Whether `actual_cost_usd` is exact: priced from the pool's price history over the
    /// machine's whole life, rather than estimated at its launch price
    pub finalized: bool,
}

/// A run as the API returns it
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RunView {
    /// The run
    pub run_id: RunId,
    /// Its display name
    pub name: RunName,
    /// Its machine class
    pub class: ClassName,
    /// The most live leases at once
    pub max_machines: u16,
    /// No lease outlives this
    pub deadline_at: Timestamp,
    /// Where it is in its life
    pub state: RunState,
    /// When it was created
    pub created_at: Timestamp,
    /// What its machines cost at the class's ceiling price, from creation until each was
    /// gone or now: the spend its cap is held to
    pub accrued_usd: Dollars,
    /// What an AWS Spot run's machines actually cost so far; absent for other providers,
    /// and when any machine's cost is unknown, so it is never a partial sum
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_cost_usd: Option<Dollars>,
    /// Whether `actual_cost_usd` is exact for every machine, rather than estimated at a
    /// launch price for some; present with it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_cost_final: Option<bool>,
    /// Every lease of the run, oldest first
    pub machines: Vec<LeaseView>,
}

/// The answer to a renew
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct RenewView {
    /// The lease ends at this time unless renewed again
    pub heartbeat_deadline_at: Timestamp,
    /// The lease ends at this time whatever happens
    pub hard_deadline_at: Timestamp,
    /// An idle machine may stay until this time without adding to its bill, as the rest of
    /// a provider hour already paid for; `null` when holding it gains nothing
    pub idle_hold_until: Option<Timestamp>,
}

/// A stable error code, with its status and whether a retry may succeed
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The body or a path parameter is malformed
    InvalidRequest,
    /// The boot data breaks the contract's limits
    InvalidBoot,
    /// The run deadline is past the app's maximum lifetime
    DeadlineTooFar,
    /// The app may not use the class
    UnknownClass,
    /// No valid credential
    Unauthorized,
    /// A valid credential that may not make this call
    Forbidden,
    /// No such run for this app
    RunNotFound,
    /// No such lease for this caller
    LeaseNotFound,
    /// No such route
    NotFound,
    /// The run already has `max_machines` live leases
    RunFull,
    /// The request ID was used with a different body
    RequestConflict,
    /// The run takes no new machines
    RunEnded,
    /// The lease is releasing or released
    LeaseEnded,
    /// A create would break the run's or the hourly spend cap
    SpendCapReached,
    /// The same request is still being handled
    Busy,
    /// cloudlease failed
    Internal,
}

impl ErrorCode {
    /// Returns the HTTP status
    #[must_use]
    pub const fn status(self) -> u16 {
        match self {
            Self::InvalidRequest
            | Self::InvalidBoot
            | Self::DeadlineTooFar
            | Self::UnknownClass => 400,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::RunNotFound | Self::LeaseNotFound | Self::NotFound => 404,
            Self::RunFull | Self::RequestConflict | Self::RunEnded => 409,
            Self::LeaseEnded => 410,
            Self::SpendCapReached => 429,
            Self::Internal => 500,
            Self::Busy => 503,
        }
    }

    /// Returns the code as it appears on the wire
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::InvalidBoot => "invalid_boot",
            Self::DeadlineTooFar => "deadline_too_far",
            Self::UnknownClass => "unknown_class",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::RunNotFound => "run_not_found",
            Self::LeaseNotFound => "lease_not_found",
            Self::NotFound => "not_found",
            Self::RunFull => "run_full",
            Self::RequestConflict => "request_conflict",
            Self::RunEnded => "run_ended",
            Self::LeaseEnded => "lease_ended",
            Self::SpendCapReached => "spend_cap_reached",
            Self::Busy => "busy",
            Self::Internal => "internal",
        }
    }

    /// Reports whether the same call may succeed later
    #[must_use]
    pub const fn retryable(self) -> bool {
        matches!(self, Self::Busy | Self::Internal)
    }
}

/// An error answer
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiError {
    /// The code
    pub code: ErrorCode,
    /// A message for operators
    pub message: String,
}

impl ApiError {
    /// Creates an error
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Whether each setting of the Worker works, as `GET /v1/health` answers it
///
/// The route takes no credential, so it says only whether each setting works, never why. An
/// optional provider is `null` when it has no settings and no class uses it, and the operator
/// token `null` when it is unset.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HealthReport {
    /// Whether every required setting works, so the Worker answers `200` rather than `503`
    pub ok: bool,
    /// The Worker's build version, such as `0.1.0+0123456789ab`
    pub version: String,
    /// `MACHINES_CONFIG` and its class vars
    pub config: bool,
    /// `CLIENT_TOKENS`
    pub client_tokens: bool,
    /// The DigitalOcean token, `None` when disabled and unused
    pub digitalocean: Option<bool>,
    /// The phoenixNAP credentials
    pub phoenixnap: Option<bool>,
    /// The Latitude.sh key and project
    pub latitude: Option<bool>,
    /// The AWS keys and regions
    pub aws: Option<bool>,
    /// The GCP service account key and pinned project
    #[serde(default)]
    pub gcp: Option<bool>,
    /// GitHub Actions configuration and credentials when enabled
    #[serde(default)]
    pub github_actions: Option<bool>,
    /// Whether `NTFY_URL` is set; alerts still reach the log without it
    pub ntfy: bool,
    /// `OPERATOR_TOKEN_SHA256`
    pub operator: Option<bool>,
}

/// The checks of a [`HealthReport`], from which it derives `ok`
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
pub struct HealthChecks {
    /// `MACHINES_CONFIG` and its class vars
    pub config: bool,
    /// `CLIENT_TOKENS`
    pub client_tokens: bool,
    /// The DigitalOcean token, `None` when disabled and unused
    pub digitalocean: Option<bool>,
    /// The phoenixNAP credentials, `None` when unset and unused
    pub phoenixnap: Option<bool>,
    /// The Latitude.sh key and project, `None` when unset and unused
    pub latitude: Option<bool>,
    /// The AWS keys and regions, `None` when unset and unused
    pub aws: Option<bool>,
    /// The GCP service account key and pinned project, `None` when unset and unused
    pub gcp: Option<bool>,
    /// GitHub Actions configuration and credentials when enabled
    #[serde(default)]
    pub github_actions: Option<bool>,
    /// Whether `NTFY_URL` is set
    pub ntfy: bool,
    /// `OPERATOR_TOKEN_SHA256`, `None` when unset
    pub operator: Option<bool>,
}

impl HealthReport {
    /// Builds the report, ok when every required check passes; ntfy is reported but not
    /// required
    #[must_use]
    pub fn new(checks: HealthChecks, version: String) -> Self {
        let ok = checks.config
            && checks.client_tokens
            && checks.digitalocean != Some(false)
            && checks.phoenixnap != Some(false)
            && checks.latitude != Some(false)
            && checks.aws != Some(false)
            && checks.gcp != Some(false)
            && checks.github_actions != Some(false)
            && checks.operator != Some(false);

        Self {
            ok,
            version,
            config: checks.config,
            client_tokens: checks.client_tokens,
            digitalocean: checks.digitalocean,
            phoenixnap: checks.phoenixnap,
            latitude: checks.latitude,
            aws: checks.aws,
            gcp: checks.gcp,
            github_actions: checks.github_actions,
            ntfy: checks.ntfy,
            operator: checks.operator,
        }
    }
}

/// Who is calling, as the public Worker established it
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Caller {
    /// An app's coordinator, by its client token
    Client(AppName),
    /// A bearer that is no client token; the run object checks it against the lease's hash
    Lease(TokenHash),
}

/// What a caller asks a run object to do
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunAction {
    /// Create the run, or read it back on a same-body retry
    Create(CreateRunRequest),
    /// Read the run with every lease
    Read,
    /// Stop taking machines and release every lease
    Release(ReleaseRunRequest),
    /// Create a machine, or read it back on a same-body retry
    CreateMachine(CreateMachineRequest),
    /// Read one lease
    ReadLease(Generation),
    /// Release one lease
    ReleaseLease(Generation, ReleaseLeaseRequest),
    /// Renew one lease
    RenewLease(Generation),
    /// Save a CPU window without extending the lease
    RecordCpu(Generation, CpuWindow),
}

/// One authenticated call to a run object
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RunCall {
    /// Who is calling
    pub caller: Caller,
    /// The run object being called
    pub run: RunId,
    /// What to do
    pub action: RunAction,
}

#[cfg(test)]
mod tests {
    use super::{
        CreateRunRequest, ErrorCode, HealthChecks, HealthReport, ReleaseLeaseRequest, RenewRequest,
    };

    #[test]
    fn health_is_ok_unless_a_required_or_configured_setting_fails() {
        let checks = HealthChecks {
            config: true,
            client_tokens: true,
            digitalocean: Some(true),
            phoenixnap: None,
            latitude: Some(true),
            aws: None,
            gcp: None,
            github_actions: None,
            ntfy: false,
            operator: None,
        };
        let broken = HealthChecks {
            github_actions: Some(false),
            ..checks
        };
        assert!(!HealthReport::new(broken, "0.1.0".into()).ok);
        let report = HealthReport::new(checks, "0.1.0+0123456789ab".into());
        // ntfy is reported but not required, and an unused provider is null
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::json!({
                "ok": true,
                "version": "0.1.0+0123456789ab",
                "config": true,
                "client_tokens": true,
                "digitalocean": true,
                "phoenixnap": null,
                "latitude": true,
                "aws": null,
                "gcp": null,
                "github_actions": null,
                "ntfy": false,
                "operator": null,
            })
        );
        let broken = HealthChecks {
            aws: Some(false),
            ..checks
        };
        assert!(!HealthReport::new(broken, "0.1.0".into()).ok);
        let broken = HealthChecks {
            gcp: Some(false),
            ..checks
        };
        assert!(!HealthReport::new(broken, "0.1.0".into()).ok);
        let broken = HealthChecks {
            operator: Some(false),
            ..checks
        };
        assert!(!HealthReport::new(broken, "0.1.0".into()).ok);
    }

    #[test]
    fn requests_parse_the_contract_bodies_and_nothing_else() {
        let run: CreateRunRequest = serde_json::from_value(serde_json::json!({
            "request_id": "0193a2b4-1c2d-7e3f-8a9b-0c1d2e3f4a5b",
            "name": "afv",
            "class": "do-c16",
            "max_machines": 16,
            "deadline_at": "2026-11-25T02:00:00Z"
        }))
        .unwrap();
        assert_eq!(run.max_machines, 16);
        assert!(serde_json::from_str::<RenewRequest>("{}").is_ok());
        assert!(serde_json::from_str::<RenewRequest>(r#"{"until":"later"}"#).is_err());
        assert!(serde_json::from_str::<ReleaseLeaseRequest>(r#"{"reason":"idle"}"#).is_ok());
        assert!(serde_json::from_str::<ReleaseLeaseRequest>(r#"{"reason":"bored"}"#).is_err());
    }

    #[test]
    fn error_codes_match_the_contract_table() {
        let table = [
            (ErrorCode::InvalidBoot, 400, "invalid_boot"),
            (ErrorCode::Unauthorized, 401, "unauthorized"),
            (ErrorCode::LeaseNotFound, 404, "lease_not_found"),
            (ErrorCode::RunFull, 409, "run_full"),
            (ErrorCode::RunEnded, 409, "run_ended"),
            (ErrorCode::LeaseEnded, 410, "lease_ended"),
            (ErrorCode::SpendCapReached, 429, "spend_cap_reached"),
        ];
        for (code, status, text) in table {
            assert_eq!((code.status(), code.as_str()), (status, text));
            assert_eq!(serde_json::to_value(code).unwrap(), text);
            assert!(!code.retryable());
        }
        assert!(ErrorCode::Busy.retryable());
    }
}
