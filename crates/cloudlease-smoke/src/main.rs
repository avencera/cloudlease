//! Protocol smoke test that drives a live cloudlease deployment over real HTTP
//!
//! This is a binary rather than a `#[test]` for two reasons: it needs a running
//! control plane, so `cargo test --workspace` must stay hermetic, and the same
//! flows have to run against a deployed URL as well as a local `wrangler dev`.
//! Run `--phase full`, restart the control plane, then run `--phase post-restart`
//! with the same state file.
//!
//! Usage:
//!
//! ```text
//! cloudlease-smoke --base http://127.0.0.1:8799 --phase full --state-file smoke.json
//! ```
//!
//! `CLOUDLEASE_ADMIN_TOKEN` and `CLOUDLEASE_OPERATOR_TOKEN` supply the two
//! deployment authorities; each falls back to its CloudDeck name
//! (`CLOUDECK_ADMIN_TOKEN`, `CLOUDECK_OPERATOR_TOKEN`) when unset, as the queue
//! Worker and the CLI do. Every flow prints one PASS or FAIL line and the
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

/// What the command line asks for
enum Command {
    /// Print the usage text and exit successfully
    Help,
    /// Drive one smoke phase
    Run(Options),
}

/// Usage text printed by `--help`
const USAGE: &str = "\
Usage: cloudlease-smoke --base <URL> [--phase full|post-restart] [--state-file <PATH>]

Drives a live cloudlease queue deployment over real HTTP and prints one PASS
or FAIL line per check.

Options:
  --base <URL>          deployment origin, https:// or loopback http://
  --phase <PHASE>       full (default) or post-restart, run after a restart
                        with the state file the full phase wrote
  --state-file <PATH>   state handed from full to post-restart
                        (default cloudlease-smoke-state.json)
  -h, --help            print this help

Environment:
  CLOUDLEASE_ADMIN_TOKEN      deployment admin token
  CLOUDLEASE_OPERATOR_TOKEN   deployment operator token
  Each falls back to its CloudDeck name (CLOUDECK_ADMIN_TOKEN,
  CLOUDECK_OPERATOR_TOKEN) when unset; the CLOUDLEASE_ name wins when both
  are set.
";

/// A deployment secret, read under its cloudlease name and then its CloudDeck name
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Secret {
    /// The deployment administrator token
    AdminToken,
    /// The deployment operator token
    OperatorToken,
}

impl Secret {
    /// Returns the cloudlease name, which error messages point to
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::AdminToken => "CLOUDLEASE_ADMIN_TOKEN",
            Self::OperatorToken => "CLOUDLEASE_OPERATOR_TOKEN",
        }
    }

    /// Returns the CloudDeck name read when the cloudlease one is unset
    #[must_use]
    pub const fn legacy_name(self) -> &'static str {
        match self {
            Self::AdminToken => "CLOUDECK_ADMIN_TOKEN",
            Self::OperatorToken => "CLOUDECK_OPERATOR_TOKEN",
        }
    }

    /// Reads the secret through `lookup`, preferring the cloudlease name
    fn read_from(self, lookup: impl Fn(&str) -> Option<String>) -> Result<String, SmokeError> {
        lookup(self.name())
            .or_else(|| lookup(self.legacy_name()))
            .ok_or(SmokeError::MissingSecret(self))
    }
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
    let options = match Command::from_args(env::args().skip(1))? {
        Command::Help => {
            print!("{USAGE}");
            return Ok(true);
        }
        Command::Run(options) => options,
    };
    let deployment = Deployment::from_env(options.base, |name| env::var(name).ok())?;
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

impl Command {
    /// Parses the supported flags without a command-line dependency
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
                "-h" | "--help" => return Ok(Self::Help),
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
        Ok(Self::Run(Options {
            base,
            phase,
            state_file,
        }))
    }
}

impl Deployment {
    /// Loads the two deployment secrets through `lookup` and builds both transports
    fn from_env(base: Url, lookup: impl Fn(&str) -> Option<String>) -> Result<Self, SmokeError> {
        let admin = Secret::AdminToken.read_from(&lookup)?;
        let operator = Secret::OperatorToken.read_from(&lookup)?;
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

/// A smoke run could not be driven to a conclusion
///
/// A failed protocol check is not an error: it is a recorded FAIL line. This
/// type covers only the cases where the harness itself cannot continue.
#[derive(Debug, Error)]
pub enum SmokeError {
    /// The command line is not usable
    #[error("usage: {0}")]
    Usage(String),
    /// A required deployment secret is absent under both of its names
    #[error(
        "environment variable {} (or its fallback {}) is missing",
        .0.name(),
        .0.legacy_name()
    )]
    MissingSecret(Secret),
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{Command, Deployment, SmokeError};

    fn lookup(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: BTreeMap<String, String> = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        move |name| vars.get(name).cloned()
    }

    fn base() -> url::Url {
        "http://127.0.0.1:8799/".parse().unwrap()
    }

    #[test]
    fn tokens_prefer_cloudlease_names_and_fall_back_to_cloudeck_names() {
        let both = lookup(&[
            ("CLOUDLEASE_ADMIN_TOKEN", "new-admin"),
            ("CLOUDECK_ADMIN_TOKEN", "old-admin"),
            ("CLOUDECK_OPERATOR_TOKEN", "old-operator"),
        ]);
        let deployment = Deployment::from_env(base(), both).unwrap();
        assert_eq!(deployment.admin, "new-admin");
        assert_eq!(deployment.operator, "old-operator");

        let missing = lookup(&[("CLOUDLEASE_ADMIN_TOKEN", "new-admin")]);
        let error = Deployment::from_env(base(), missing).err().unwrap();
        assert_eq!(
            error.to_string(),
            "environment variable CLOUDLEASE_OPERATOR_TOKEN (or its fallback \
             CLOUDECK_OPERATOR_TOKEN) is missing"
        );
        assert!(matches!(error, SmokeError::MissingSecret(_)));
    }

    #[test]
    fn help_needs_no_base_and_names_both_token_spellings() {
        let command = Command::from_args(["--help".to_owned()].into_iter()).unwrap();
        assert!(matches!(command, Command::Help));
        for name in [
            "CLOUDLEASE_ADMIN_TOKEN",
            "CLOUDLEASE_OPERATOR_TOKEN",
            "CLOUDECK_ADMIN_TOKEN",
            "CLOUDECK_OPERATOR_TOKEN",
        ] {
            assert!(super::USAGE.contains(name), "{name}");
        }
    }
}
