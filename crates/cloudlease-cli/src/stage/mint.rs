//! `stage mint`: mints one run's staging credentials and writes them as the env file homebased
//! hands a pool's machines (`homebased pool create --env-file`), for `cloudlease stage`
//!
//! Run it as an IAM user that may write the bucket, such as the Mac mini's default profile:
//! GetFederationToken returns that user's permissions cut down to the session policy here,
//! which reaches only `<prefix><run>/` and only from the machines VPC's S3 endpoint. Nothing
//! can list, read or write another run with them, and a copy taken off the machine is useless
//! outside the VPC

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use aws_config::BehaviorVersion;
use aws_config::meta::region::RegionProviderChain;
use aws_sdk_sts::config::Region;
use aws_sdk_sts::error::DisplayErrorContext;
use aws_sdk_sts::primitives::DateTimeFormat;
use tempfile::NamedTempFile;
use thiserror::Error;

use crate::env::{Env, MissingEnv};
use crate::output::StdoutError;
use crate::types::{
    AwsRegion, AwsRegionError, BucketName, BucketNameError, RunName, RunNameError, StagePrefix,
    StagePrefixError,
};

/// The longest credentials last when `STAGE_HOURS` is unset
pub const DEFAULT_HOURS: u8 = 12;

/// The longest `STAGE_HOURS` may ask for
pub const MAX_HOURS: u8 = 36;

/// The longest name GetFederationToken takes
pub const MAX_FEDERATION_NAME: usize = 32;

/// A VPC endpoint ID, `vpce-` and 8 to 17 hex digits
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VpcEndpointId(String);

impl VpcEndpointId {
    /// Parses `^vpce-[0-9a-f]{8,17}$`
    pub fn parse(raw: &str) -> Result<Self, MintError> {
        let valid = raw.strip_prefix("vpce-").is_some_and(|hex| {
            (8..=17).contains(&hex.len())
                && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        });
        if valid {
            Ok(Self(raw.to_owned()))
        } else {
            Err(MintError::Endpoint(raw.to_owned()))
        }
    }

    /// The ID as text
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// How long minted credentials last, 1 to 36 hours
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageHours(u8);

impl StageHours {
    /// Parses `^[1-9][0-9]*$` up to 36
    pub fn parse(raw: &str) -> Result<Self, MintError> {
        let digits =
            !raw.is_empty() && !raw.starts_with('0') && raw.bytes().all(|b| b.is_ascii_digit());
        digits
            .then(|| raw.parse::<u8>().ok())
            .flatten()
            .filter(|hours| *hours <= MAX_HOURS)
            .map(Self)
            .ok_or(MintError::Hours)
    }

    /// The duration in seconds
    pub fn seconds(self) -> i32 {
        i32::from(self.0) * 3600
    }
}

impl Default for StageHours {
    fn default() -> Self {
        Self(DEFAULT_HOURS)
    }
}

/// The environment `mint` reads: `terraform output mint_env`, and `STAGE_HOURS`
#[derive(Debug, Clone)]
pub struct MintEnv {
    /// `STAGE_BUCKET`
    pub bucket: BucketName,
    /// `STAGE_REGION`
    pub region: AwsRegion,
    /// `STAGE_PREFIX`
    pub prefix: StagePrefix,
    /// `STAGE_VPC_ENDPOINT`
    pub endpoint: VpcEndpointId,
    /// `STAGE_HOURS`, default 12
    pub hours: StageHours,
}

impl MintEnv {
    /// Reads the four required variables, then checks the run and each value in the bash
    /// order: run, bucket, region, prefix, endpoint, hours
    pub fn parse(env: &Env, run: &str) -> Result<(Self, RunName), MintError> {
        let bucket = env.required("STAGE_BUCKET")?;
        let region = env.required("STAGE_REGION")?;
        let prefix = env.required("STAGE_PREFIX")?;
        let endpoint = env.required("STAGE_VPC_ENDPOINT")?;
        let run = RunName::parse(run).map_err(MintError::Run)?;
        let mint = Self {
            bucket: BucketName::parse(bucket.as_str())?,
            region: AwsRegion::parse(region.as_str())?,
            prefix: StagePrefix::parse(prefix.as_str())?,
            endpoint: VpcEndpointId::parse(endpoint.as_str())?,
            hours: env.parse_or("STAGE_HOURS", StageHours::default, StageHours::parse)?,
        };
        Ok((mint, run))
    }

    /// The session policy: object access under the run's prefix and a listing of only that
    /// prefix, both only through the VPC endpoint
    ///
    /// DeleteObject lets `stage put` clear parts a file no longer has; the lifecycle rule does
    /// the rest. The text is fixed byte for byte, not serialized, so its order never moves
    pub fn session_policy(&self, run: &RunName) -> String {
        let (bucket, prefix, endpoint) = (&self.bucket, &self.prefix, self.endpoint.as_str());
        format!(
            r#"{{"Version":"2012-10-17","Statement":[{{"Effect":"Allow","Action":["s3:AbortMultipartUpload","s3:DeleteObject","s3:GetObject","s3:ListMultipartUploadParts","s3:PutObject"],"Resource":"arn:aws:s3:::{bucket}/{prefix}{run}/*","Condition":{{"StringEquals":{{"aws:SourceVpce":"{endpoint}"}}}}}},{{"Effect":"Allow","Action":"s3:ListBucket","Resource":"arn:aws:s3:::{bucket}","Condition":{{"StringEquals":{{"aws:SourceVpce":"{endpoint}"}},"StringLike":{{"s3:prefix":"{prefix}{run}/*"}}}}}}]}}"#
        )
    }

    /// The env file's text: seven `NAME=value` lines, each ending in a newline
    pub fn env_file(&self, run: &RunName, credentials: &MintedCredentials) -> String {
        format!(
            "STAGE_BUCKET={}\nSTAGE_REGION={}\nSTAGE_PREFIX={}\nSTAGE_RUN={run}\nAWS_ACCESS_KEY_ID={}\nAWS_SECRET_ACCESS_KEY={}\nAWS_SESSION_TOKEN={}\n",
            self.bucket,
            self.region,
            self.prefix,
            credentials.access_key_id,
            credentials.secret_access_key,
            credentials.session_token,
        )
    }
}

/// The federated user's name, which shows in CloudTrail: `stage-<run>`, cut to the 32
/// characters STS allows
pub fn federation_name(run: &RunName) -> String {
    let mut name = format!("stage-{run}");
    // a run is ASCII, so any byte is a character boundary
    name.truncate(MAX_FEDERATION_NAME);
    name
}

/// Credentials GetFederationToken returned
#[derive(Clone, PartialEq, Eq)]
pub struct MintedCredentials {
    /// `AWS_ACCESS_KEY_ID`
    pub access_key_id: String,
    /// `AWS_SECRET_ACCESS_KEY`
    pub secret_access_key: String,
    /// `AWS_SESSION_TOKEN`
    pub session_token: String,
    /// When they stop working, RFC 3339 UTC
    pub expiration: String,
}

impl std::fmt::Debug for MintedCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MintedCredentials")
            .field("access_key_id", &self.access_key_id)
            .field("expiration", &self.expiration)
            .finish_non_exhaustive()
    }
}

/// Where the env file goes
#[derive(Debug)]
enum Target {
    Stdout,
    /// A new file beside the target, renamed over it once written, so an existing file's
    /// looser mode never carries over to the credentials
    File {
        path: PathBuf,
        temp: NamedTempFile,
    },
}

impl Target {
    // makes the temp file before any credentials exist, so a bad directory fails first
    fn open(out: &OsStr) -> Result<Self, MintError> {
        if out == "-" {
            return Ok(Self::Stdout);
        }
        let path = PathBuf::from(out);
        let dir = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.to_owned(),
            _ => PathBuf::from("."),
        };
        let mut prefix = path.file_name().unwrap_or(out).to_owned();
        prefix.push(".");
        let temp = tempfile::Builder::new()
            .prefix(&prefix)
            .rand_bytes(6)
            .permissions(fs::Permissions::from_mode(0o600))
            .tempfile_in(&dir)
            .map_err(|error| MintError::Write(path.display().to_string(), error))?;
        Ok(Self::File { path, temp })
    }

    fn write(self, text: &str) -> Result<(), MintError> {
        match self {
            Self::Stdout => {
                let mut stdout = io::stdout().lock();
                stdout
                    .write_all(text.as_bytes())
                    .and_then(|()| stdout.flush())
                    .map_err(StdoutError::from)?;
                Ok(())
            }
            Self::File { path, mut temp } => {
                let shown = path.display().to_string();
                let write = |temp: &mut NamedTempFile| -> io::Result<()> {
                    // the mode is set again in case a umask or ACL loosened it
                    temp.as_file()
                        .set_permissions(fs::Permissions::from_mode(0o600))?;
                    temp.write_all(text.as_bytes())?;
                    temp.flush()
                };
                write(&mut temp).map_err(|error| MintError::Write(shown.clone(), error))?;
                temp.persist(&path)
                    .map_err(|error| MintError::Write(shown, error.error))?;
                Ok(())
            }
        }
    }
}

/// Mints credentials for `run` and writes the env file to `out` (`-` for stdout), then
/// returns the line `mint` prints to stderr about their expiry
pub fn run(run: &str, out: &OsStr, env: &Env) -> Result<String, MintError> {
    let (mint, run) = MintEnv::parse(env, run)?;
    let target = Target::open(out)?;
    let credentials = crate::runtime::block_on(get_federation_token(&mint, &run))
        .map_err(MintError::Runtime)??;
    target.write(&mint.env_file(&run, &credentials))?;
    Ok(format!(
        "credentials for run {run} expire {}",
        credentials.expiration
    ))
}

async fn get_federation_token(
    mint: &MintEnv,
    run: &RunName,
) -> Result<MintedCredentials, MintError> {
    // the profile's region when it has one, as the AWS CLI took it, else the bucket's
    let region = RegionProviderChain::default_provider()
        .or_else(Region::new(mint.region.as_str().to_owned()));
    let shared = aws_config::defaults(BehaviorVersion::latest())
        .region(region)
        .load()
        .await;
    let output = aws_sdk_sts::Client::new(&shared)
        .get_federation_token()
        .name(federation_name(run))
        .duration_seconds(mint.hours.seconds())
        .policy(mint.session_policy(run))
        .send()
        .await
        .map_err(|error| MintError::NoCredentials(format!(": {}", DisplayErrorContext(error))))?;
    let credentials = output
        .credentials()
        .ok_or_else(|| MintError::NoCredentials(String::new()))?;
    let expiration = credentials
        .expiration()
        .fmt(DateTimeFormat::DateTime)
        .map_err(|error| MintError::NoCredentials(format!(": {error}")))?;
    Ok(MintedCredentials {
        access_key_id: credentials.access_key_id().to_owned(),
        secret_access_key: credentials.secret_access_key().to_owned(),
        session_token: credentials.session_token().to_owned(),
        expiration,
    })
}

/// Why `mint` failed, displayed after the `cloudlease stage mint: ` prefix
#[derive(Debug, Error)]
pub enum MintError {
    /// A required variable is unset or empty
    #[error(transparent)]
    Missing(#[from] MissingEnv),
    /// The run breaks the run rule
    #[error("run {0}")]
    Run(RunNameError),
    /// `STAGE_BUCKET` is not a bucket name
    #[error(transparent)]
    Bucket(#[from] BucketNameError),
    /// `STAGE_REGION` is not a region
    #[error(transparent)]
    Region(#[from] AwsRegionError),
    /// `STAGE_PREFIX` is not one segment ending in a slash
    #[error(transparent)]
    Prefix(#[from] StagePrefixError),
    /// `STAGE_VPC_ENDPOINT` is not an endpoint ID
    #[error("STAGE_VPC_ENDPOINT is not an endpoint ID: {0}")]
    Endpoint(String),
    /// `STAGE_HOURS` is out of range
    #[error("STAGE_HOURS must be 1 to 36")]
    Hours,
    /// STS failed or returned no credentials; holds `: <detail>` or nothing
    #[error("GetFederationToken returned no credentials{0}")]
    NoCredentials(String),
    /// The env file could not be written
    #[error("cannot write {0}: {1}")]
    Write(String, io::Error),
    /// stdout could not be written
    #[error(transparent)]
    Stdout(#[from] StdoutError),
    /// The async runtime could not start
    #[error("cannot start the async runtime: {0}")]
    Runtime(io::Error),
}

impl MintError {
    /// Whether the failure is only the reader of stdout going away
    pub fn is_broken_pipe(&self) -> bool {
        matches!(self, Self::Stdout(error) if error.is_broken_pipe())
    }
}

#[cfg(test)]
mod tests {
    use super::{MintEnv, MintedCredentials, StageHours, VpcEndpointId, federation_name};
    use crate::env::Env;
    use crate::types::RunName;

    fn env(extra: &[(&str, &str)]) -> Env {
        let mut pairs = vec![
            ("STAGE_BUCKET", "bucket"),
            ("STAGE_REGION", "us-east-1"),
            ("STAGE_PREFIX", "staging/"),
            ("STAGE_VPC_ENDPOINT", "vpce-0123456789abcdef0"),
        ];
        pairs.extend_from_slice(extra);
        Env::from_pairs(pairs)
    }

    #[test]
    fn the_session_policy_is_byte_exact() {
        let (mint, run) = MintEnv::parse(&env(&[]), "run-1").unwrap();
        assert_eq!(
            mint.session_policy(&run),
            r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["s3:AbortMultipartUpload","s3:DeleteObject","s3:GetObject","s3:ListMultipartUploadParts","s3:PutObject"],"Resource":"arn:aws:s3:::bucket/staging/run-1/*","Condition":{"StringEquals":{"aws:SourceVpce":"vpce-0123456789abcdef0"}}},{"Effect":"Allow","Action":"s3:ListBucket","Resource":"arn:aws:s3:::bucket","Condition":{"StringEquals":{"aws:SourceVpce":"vpce-0123456789abcdef0"},"StringLike":{"s3:prefix":"staging/run-1/*"}}}]}"#
        );
        let credentials = MintedCredentials {
            access_key_id: "ASIAFAKE".into(),
            secret_access_key: "fake-secret".into(),
            session_token: "fake-token".into(),
            expiration: "2026-12-01T06:00:00Z".into(),
        };
        assert_eq!(
            mint.env_file(&run, &credentials),
            "STAGE_BUCKET=bucket\nSTAGE_REGION=us-east-1\nSTAGE_PREFIX=staging/\nSTAGE_RUN=run-1\nAWS_ACCESS_KEY_ID=ASIAFAKE\nAWS_SECRET_ACCESS_KEY=fake-secret\nAWS_SESSION_TOKEN=fake-token\n"
        );
        assert!(!format!("{credentials:?}").contains("fake-secret"));
    }

    #[test]
    fn values_are_checked_in_order() {
        let error = |extra: &[(&str, &str)], run: &str| {
            MintEnv::parse(&env(extra), run).unwrap_err().to_string()
        };
        assert_eq!(
            MintEnv::parse(&Env::default(), "run-1")
                .unwrap_err()
                .to_string(),
            "STAGE_BUCKET is required"
        );
        assert_eq!(
            error(&[("STAGE_VPC_ENDPOINT", "")], "../run"),
            "STAGE_VPC_ENDPOINT is required"
        );
        assert_eq!(
            error(&[("STAGE_BUCKET", "Bad")], "../run"),
            "run must be letters, digits, '.', '_' and '-': ../run"
        );
        assert_eq!(
            error(&[("STAGE_BUCKET", "Bad")], "run-1"),
            "STAGE_BUCKET is not a bucket name: Bad"
        );
        assert_eq!(
            error(&[("STAGE_REGION", "us-east-1\nX=y")], "run-1"),
            "STAGE_REGION is not an AWS region: us-east-1\nX=y"
        );
        assert_eq!(
            error(&[("STAGE_PREFIX", "staging")], "run-1"),
            "STAGE_PREFIX must be one path segment ending in a slash: staging"
        );
        assert_eq!(
            error(&[("STAGE_VPC_ENDPOINT", "vpce-123")], "run-1"),
            "STAGE_VPC_ENDPOINT is not an endpoint ID: vpce-123"
        );
        for hours in ["0", "37", "x", "012", "-1", "99999999999"] {
            assert_eq!(
                error(&[("STAGE_HOURS", hours)], "run-1"),
                "STAGE_HOURS must be 1 to 36",
                "{hours}"
            );
        }
        let (mint, _) = MintEnv::parse(&env(&[("STAGE_HOURS", "36")]), "run-1").unwrap();
        assert_eq!(mint.hours.seconds(), 129_600);
        let (mint, _) = MintEnv::parse(&env(&[("STAGE_HOURS", "")]), "run-1").unwrap();
        assert_eq!(mint.hours, StageHours::default());
    }

    #[test]
    fn endpoint_ids_and_federation_names() {
        assert!(VpcEndpointId::parse("vpce-01234567").is_ok());
        assert!(VpcEndpointId::parse("vpce-0123456789abcdef0").is_ok());
        assert!(VpcEndpointId::parse("vpce-0123456789abcdef01").is_err());
        assert!(VpcEndpointId::parse("vpce-0123456G").is_err());
        let run = RunName::parse("run-1").unwrap();
        assert_eq!(federation_name(&run), "stage-run-1");
        let long = RunName::parse(&"r".repeat(40)).unwrap();
        assert_eq!(federation_name(&long), format!("stage-{}", "r".repeat(26)));
        assert_eq!(federation_name(&long).len(), 32);
    }
}
