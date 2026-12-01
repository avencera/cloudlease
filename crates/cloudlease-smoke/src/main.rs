//! Protocol smoke test that drives a live cloudlease deployment over real HTTP
//!
//! This is a binary rather than a `#[test]` for two reasons: it needs a running
//! control plane, so `cargo test --workspace` must stay hermetic, and the same
//! flows have to run against a deployed URL as well as a local `wrangler dev`.
//! `scripts/smoke.sh` owns the local lifecycle and runs both phases with a
//! control-plane restart between them.
//!
//! Usage:
//!
//! ```text
//! cloudlease-smoke --base http://127.0.0.1:8799 --phase full --state-file smoke.json
//! ```
//!
//! `CLOUDECK_ADMIN_TOKEN` and `CLOUDECK_OPERATOR_TOKEN` supply the two
//! deployment authorities. Every flow prints one PASS or FAIL line and the
//! process exits nonzero when any check fails.

mod fixture;
mod full;
mod harness;
mod post_restart;
mod state;

use std::{
    env,
    path::{Path, PathBuf},
    process::ExitCode,
};

use cloudlease_client::WorkClient;
use thiserror::Error;
use url::Url;

use harness::RawHttp;

/// Deployment-wide authorities and transports shared by every flow
pub struct Deployment {
    /// Deployment base URL
    pub base: Url,
    /// Deployment administrator secret
    pub admin: String,
    /// Deployment operator secret
    pub operator: String,
    /// Untyped transport for adversarial and exact-byte flows
    pub raw: RawHttp,
    /// The shipping typed client, exercised on every worker flow
    pub client: WorkClient,
}

/// Which half of the smoke run to drive
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Every protocol flow against a fresh control plane
    Full,
    /// Durable persistence and migration idempotency after a restart
    PostRestart,
}

/// Parsed command line
struct Options {
    base: Url,
    phase: Phase,
    state_file: PathBuf,
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("cloudlease-smoke: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<bool, SmokeError> {
    let options = Options::from_args(env::args().skip(1))?;
    let deployment = Deployment::from_env(options.base)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(SmokeError::Io)?;
    runtime.block_on(async {
        match options.phase {
            Phase::Full => full::run(&deployment, &options.state_file).await,
            Phase::PostRestart => post_restart::run(&deployment, &options.state_file).await,
        }
    })
}

impl Options {
    /// Parses the three supported flags without a command-line dependency
    fn from_args(args: impl Iterator<Item = String>) -> Result<Self, SmokeError> {
        let mut base = None;
        let mut phase = None;
        let mut state_file = None;
        let mut args = args;
        while let Some(flag) = args.next() {
            match flag.as_str() {
                "--base" => base = Some(next_value(&mut args, "--base")?),
                "--phase" => phase = Some(next_value(&mut args, "--phase")?),
                "--state-file" => state_file = Some(next_value(&mut args, "--state-file")?),
                other => return Err(SmokeError::Usage(format!("unknown argument {other}"))),
            }
        }
        let base = base.ok_or_else(|| SmokeError::Usage("--base is required".to_owned()))?;
        let base = normalized_base(base.parse().map_err(SmokeError::InvalidUrl)?);
        let phase = match phase.as_deref() {
            Some("full") | None => Phase::Full,
            Some("post-restart") => Phase::PostRestart,
            Some(other) => {
                return Err(SmokeError::Usage(format!(
                    "--phase must be full or post-restart, not {other}"
                )));
            }
        };
        let state_file = state_file
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new("cloudlease-smoke-state.json").to_path_buf());
        Ok(Self {
            base,
            phase,
            state_file,
        })
    }
}

impl Deployment {
    /// Loads the two deployment secrets and builds both transports
    fn from_env(base: Url) -> Result<Self, SmokeError> {
        let admin = required_env("CLOUDECK_ADMIN_TOKEN")?;
        let operator = required_env("CLOUDECK_OPERATOR_TOKEN")?;
        let raw = RawHttp::new(base.clone())?;
        let client = WorkClient::new().map_err(SmokeError::Client)?;
        Ok(Self {
            base,
            admin,
            operator,
            raw,
            client,
        })
    }

    /// Binds one queue credential to the deployment for the typed client
    ///
    /// The client refuses plain HTTP unless the host is loopback, which is
    /// exactly the local `wrangler dev` case this harness usually drives.
    pub fn work_endpoint(
        &self,
        queue_id: cloudlease_queue::WorkQueueId,
        token: &str,
    ) -> Result<cloudlease_client::WorkEndpoint, SmokeError> {
        let credential = cloudlease_client::WorkCredential::new(token)
            .map_err(|error| SmokeError::Fixture(error.to_string()))?;
        let endpoint = if self.base.scheme() == "https" {
            cloudlease_client::WorkEndpoint::new(self.base.clone(), queue_id, credential)
        } else {
            cloudlease_client::WorkEndpoint::loopback_http(self.base.clone(), queue_id, credential)
        };
        endpoint.map_err(SmokeError::Client)
    }
}

fn next_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, SmokeError> {
    args.next()
        .ok_or_else(|| SmokeError::Usage(format!("{flag} needs a value")))
}

/// Keeps the base URL joinable by giving it a trailing path separator
fn normalized_base(mut url: Url) -> Url {
    let path = format!("{}/", url.path().trim_end_matches('/'));
    url.set_path(&path);
    url
}

fn required_env(name: &'static str) -> Result<String, SmokeError> {
    env::var(name).map_err(|_| SmokeError::MissingEnvironment(name))
}

/// A smoke run could not be driven to a conclusion
///
/// A failed protocol check is not an error: it is a recorded FAIL line. This
/// type covers only the cases where the harness itself cannot continue.
#[derive(Debug, Error)]
pub enum SmokeError {
    /// The command line is not usable
    #[error("usage: {0}")]
    Usage(String),
    /// A required deployment secret is absent
    #[error("environment variable {0} is missing")]
    MissingEnvironment(&'static str),
    /// The base URL is not a valid absolute URL
    #[error("base URL is not valid: {0}")]
    InvalidUrl(url::ParseError),
    /// A request could not be delivered at all
    #[error("request transport failed: {0}")]
    Transport(reqwest::Error),
    /// The typed client refused a request or reported a transport failure
    #[error("typed client failed: {0}")]
    Client(cloudlease_client::WorkClientError),
    /// A request body could not be encoded
    #[error("request encoding failed: {0}")]
    Encode(serde_json::Error),
    /// A response body could not be decoded into its typed value
    #[error("response decoding failed: {0}")]
    Decode(serde_json::Error),
    /// The state file could not be read or written
    #[error("state file access failed: {0}")]
    Io(std::io::Error),
    /// A fixture value violates a domain bound
    #[error("smoke fixture is invalid: {0}")]
    Fixture(String),
    /// A flow cannot continue because an earlier response lacked what it needs
    #[error("{0}")]
    Aborted(String),
}
