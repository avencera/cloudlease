//! `cloudlease stage`: stages one run's outputs in the staging bucket from an AWS machine, for
//! `cloudlease pull` to fetch through CloudFront
//!
//! - `put <file> [<name>]` uploads one finished output as `<name>` (default: the file's name),
//!   skipped when it is already staged unchanged. A file over `STAGE_PART_BYTES` (24 GiB) goes
//!   up as `<name>.part-0000`, `-0001`, ... so pulls resume part by part and no object comes
//!   near CloudFront's 50 GB response limit
//! - `has <name>` exits 0 when `<name>` is staged in full, 1 when it is not
//! - `seal` writes the run's `BLAKE3SUMS` (and `ASSEMBLE` for split files) and prints the
//!   BLAKE3 hash of `BLAKE3SUMS`
//! - `watch [<flag>]` waits for a Spot interruption notice, then creates `<flag>`
//! - `mint <run> <env-file>` mints a run's credentials as the env file the others read
//!
//! Every object carries `blake3` metadata, and every part also `whole-blake3` and
//! `whole-parts`, so `seal` builds the manifests from metadata alone

mod has;
pub mod mint;
mod put;
mod s3;
mod seal;
mod watch;

use std::num::{NonZeroU64, NonZeroUsize};
use std::path::PathBuf;

use reqwest::Url;
use thiserror::Error;

use crate::env::{Env, MissingEnv, positive};
use crate::output::StdoutError;
use crate::types::{
    AwsRegion, AwsRegionError, BucketName, BucketNameError, ObjectName, ObjectNameError, RunName,
    RunNameError, StagePrefix, StagePrefixError,
};

pub use s3::S3Error;

/// The largest part a split file is cut into, and the default `STAGE_PART_BYTES`
pub const MAX_PART_BYTES: u64 = 24 * 1024 * 1024 * 1024;

/// Multipart uploads in flight per object when `STAGE_CONCURRENCY` is unset
pub const DEFAULT_CONCURRENCY: usize = 32;

/// The multipart chunk size, the 128 MB `multipart_chunksize` the AWS CLI was given
pub const CHUNK_BYTES: u64 = 128 * 1024 * 1024;

/// Objects this large or larger go up as multipart uploads, the AWS CLI's default threshold
pub const MULTIPART_THRESHOLD: u64 = 8 * 1024 * 1024;

/// The flag `watch` creates when it is given none
pub const DEFAULT_FLAG: &str = "/run/cloudlease-interrupted";

/// The instance metadata service `watch` polls
pub const DEFAULT_IMDS: &str = "http://169.254.169.254/latest";

/// The most bytes one part of a split file holds, 1 to 24 GiB
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartBytes(NonZeroU64);

impl PartBytes {
    /// Parses a decimal byte count from 1 to [`MAX_PART_BYTES`]
    pub fn parse(raw: &str) -> Result<Self, StageError> {
        positive(raw)
            .filter(|bytes| bytes.get() <= MAX_PART_BYTES)
            .map(Self)
            .ok_or(StageError::PartBytes)
    }

    /// The byte count
    pub fn get(self) -> u64 {
        self.0.get()
    }
}

impl Default for PartBytes {
    fn default() -> Self {
        Self(NonZeroU64::new(MAX_PART_BYTES).unwrap_or(NonZeroU64::MIN))
    }
}

/// Where the run's keys live: `<prefix><run>/`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageRoot(String);

impl StageRoot {
    /// The root of `run` under `prefix`
    pub fn new(prefix: &StagePrefix, run: &RunName) -> Self {
        Self(format!("{prefix}{run}/"))
    }

    /// The key of a name under this root
    pub fn key(&self, name: &str) -> String {
        format!("{}{name}", self.0)
    }

    /// The root as text, ending in a slash
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The S3 endpoint every request goes to
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum S3Endpoint {
    /// `https://s3.<region>.amazonaws.com`, which resolves to the addresses the VPC's gateway
    /// endpoint routes
    Regional(String),
    /// A test endpoint from the hidden `STAGE_S3_ENDPOINT`, addressed path-style
    Override(String),
}

/// How `put` uploads one object
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadSettings {
    /// Multipart chunks in flight at once, `STAGE_CONCURRENCY`
    pub concurrency: NonZeroUsize,
    /// The multipart chunk size: 128 MiB, or the hidden test-only `STAGE_CHUNK_BYTES`
    pub chunk_bytes: NonZeroU64,
}

/// The environment every `stage` command but `mint` reads, parsed before the command runs
#[derive(Debug, Clone)]
pub struct StageEnv {
    /// `STAGE_BUCKET`
    pub bucket: BucketName,
    /// `STAGE_REGION`, default `us-east-1`
    pub region: AwsRegion,
    /// `<STAGE_PREFIX><STAGE_RUN>/`
    pub root: StageRoot,
    /// `STAGE_PART_BYTES`, default 24 GiB
    pub part_bytes: PartBytes,
    /// `STAGE_CONCURRENCY` and the multipart chunk size
    pub upload: UploadSettings,
    /// The pinned regional endpoint, or the test override
    pub endpoint: S3Endpoint,
    /// The metadata service `watch` polls: `STAGE_IMDS_URL`, a hidden test hook
    pub imds: String,
}

impl StageEnv {
    /// Reads and checks the environment: the required variables first, then each value, so a
    /// missing variable is reported before a malformed one
    pub fn parse(env: &Env) -> Result<Self, StageError> {
        let bucket = env.required("STAGE_BUCKET")?;
        let run = env.required("STAGE_RUN")?;
        let bucket = BucketName::parse(bucket.as_str())?;
        let region = env.parse_or("STAGE_REGION", AwsRegion::default, AwsRegion::parse)?;
        let prefix = env.parse_or("STAGE_PREFIX", StagePrefix::default, StagePrefix::parse)?;
        let part_bytes = env.parse_or("STAGE_PART_BYTES", PartBytes::default, PartBytes::parse)?;
        let run = RunName::parse(run.as_str()).map_err(StageError::Run)?;
        let concurrency = env.parse_or(
            "STAGE_CONCURRENCY",
            || NonZeroUsize::new(DEFAULT_CONCURRENCY).unwrap_or(NonZeroUsize::MIN),
            |raw| {
                positive(raw)
                    .and_then(|count| NonZeroUsize::try_from(count).ok())
                    .ok_or(StageError::Concurrency)
            },
        )?;
        let chunk_bytes = env.parse_or(
            "STAGE_CHUNK_BYTES",
            || NonZeroU64::new(CHUNK_BYTES).unwrap_or(NonZeroU64::MIN),
            |raw| positive(raw).ok_or(StageError::ChunkBytes),
        )?;
        let endpoint = match env.get("STAGE_S3_ENDPOINT") {
            Some(url) => S3Endpoint::Override(
                http_url(url.as_str())
                    .ok_or_else(|| StageError::Url("STAGE_S3_ENDPOINT", url.into_string()))?,
            ),
            None => S3Endpoint::Regional(region.s3_endpoint()),
        };
        let imds = match env.get("STAGE_IMDS_URL") {
            Some(url) => http_url(url.as_str())
                .ok_or_else(|| StageError::Url("STAGE_IMDS_URL", url.into_string()))?,
            None => DEFAULT_IMDS.to_owned(),
        };
        Ok(Self {
            bucket,
            region,
            root: StageRoot::new(&prefix, &run),
            part_bytes,
            upload: UploadSettings {
                concurrency,
                chunk_bytes,
            },
            endpoint,
            imds,
        })
    }
}

// an http or https URL, without the trailing slash requests append their own path after
pub(crate) fn http_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| raw.trim_end_matches('/').to_owned())
}

/// One `stage` command other than `mint`
#[derive(Debug, Clone)]
pub enum StageCommand {
    /// Upload a file, by default under its own name
    Put {
        /// The file to upload; a symlink uploads its target's bytes under the link's name
        file: PathBuf,
        /// The name to stage it as; empty means the file's name
        name: Option<String>,
    },
    /// Check a name is staged in full
    Has {
        /// The staged name
        name: String,
    },
    /// Write the run's manifests and print the hash of `BLAKE3SUMS`
    Seal,
    /// Wait for a Spot interruption notice and create a flag file
    Watch {
        /// The flag to create; empty means [`DEFAULT_FLAG`]
        flag: Option<PathBuf>,
    },
}

/// How a `stage` command ended without an error
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageOutcome {
    /// It did what it was asked
    Done,
    /// `has` found the name not staged in full, which exits 1 with no message
    NotStaged,
}

/// Parses the environment, then runs `command`
pub fn run(command: StageCommand, env: &Env) -> Result<StageOutcome, StageError> {
    let stage = StageEnv::parse(env)?;
    crate::runtime::block_on(async move {
        match command {
            StageCommand::Put { file, name } => {
                let name = name.filter(|name| !name.is_empty());
                let bucket = s3::Bucket::connect(&stage).await;
                put::put(&stage, &bucket, &file, name).await?;
                Ok(StageOutcome::Done)
            }
            StageCommand::Has { name } => {
                let name = ObjectName::parse(&name)?;
                let bucket = s3::Bucket::connect(&stage).await;
                Ok(if has::has(&stage, &bucket, &name).await? {
                    StageOutcome::Done
                } else {
                    StageOutcome::NotStaged
                })
            }
            StageCommand::Seal => {
                let bucket = s3::Bucket::connect(&stage).await;
                let hash = seal::seal(&stage, &bucket).await?;
                crate::output::line(&hash.to_string())?;
                Ok(StageOutcome::Done)
            }
            StageCommand::Watch { flag } => {
                let flag = flag
                    .filter(|flag| !flag.as_os_str().is_empty())
                    .unwrap_or_else(|| PathBuf::from(DEFAULT_FLAG));
                watch::watch(&stage.imds, &flag).await?;
                Ok(StageOutcome::Done)
            }
        }
    })
    .map_err(StageError::Runtime)?
}

/// Why a `stage` command failed, displayed after the `cloudlease stage: ` prefix
#[derive(Debug, Error)]
pub enum StageError {
    /// A required variable is unset or empty
    #[error(transparent)]
    Missing(#[from] MissingEnv),
    /// `STAGE_BUCKET` is not a bucket name
    #[error(transparent)]
    Bucket(#[from] BucketNameError),
    /// `STAGE_REGION` is not a region
    #[error(transparent)]
    Region(#[from] AwsRegionError),
    /// `STAGE_PREFIX` is not one segment ending in a slash
    #[error(transparent)]
    Prefix(#[from] StagePrefixError),
    /// `STAGE_PART_BYTES` is out of range
    #[error("STAGE_PART_BYTES must be 1 to {MAX_PART_BYTES}")]
    PartBytes,
    /// `STAGE_RUN` breaks the run rule
    #[error("STAGE_RUN {0}")]
    Run(RunNameError),
    /// `STAGE_CONCURRENCY` is not a positive number
    #[error("STAGE_CONCURRENCY must be a positive number")]
    Concurrency,
    /// `STAGE_CHUNK_BYTES` is not a positive number
    #[error("STAGE_CHUNK_BYTES must be a positive number")]
    ChunkBytes,
    /// A URL variable is not an http or https URL
    #[error("{0} must be an http or https URL: {1}")]
    Url(&'static str, String),
    /// The name to stage or check breaks a name rule
    #[error(transparent)]
    Name(#[from] ObjectNameError),
    /// `put` was given something other than a regular file
    #[error("not a file: {0}")]
    NotAFile(String),
    /// The file would need more parts than a 4-digit suffix can name
    #[error("{0} needs more than 9999 parts")]
    TooManyParts(String),
    /// The file could not be read
    #[error("cannot read {0}: {1}")]
    Read(String, std::io::Error),
    /// An S3 request failed with something other than "not found"
    #[error(transparent)]
    S3(#[from] S3Error),
    /// A listed object carries no BLAKE3 hash
    #[error("{0} has no blake3 hash; stage it with cloudlease stage put")]
    NoHash(String),
    /// A listed part carries no whole-file hash or part count
    #[error("{0} is a part without its file's blake3 hash; stage it with cloudlease stage put")]
    PartWithoutWhole(String),
    /// A listed key is not a name `put` writes, so pull would refuse the whole run
    #[error("{0} is not a name stage put writes")]
    ForeignKey(String),
    /// Nothing is staged under the run
    #[error("nothing staged under {0}")]
    NothingStaged(String),
    /// The parts of one name disagree on the file they came from
    #[error("{0} was staged from different files; stage it again")]
    DifferentFiles(String),
    /// A name is staged whole and as parts at once
    #[error("{0} is staged both whole and as parts; stage it again")]
    WholeAndParts(String),
    /// A split file's parts are not exactly `0000` up to its part count
    #[error("{0} has missing parts; stage it again")]
    MissingParts(String),
    /// Two staged names cannot both land when the run is pulled, so pull would refuse it
    #[error("{0}; stage one of them under another name")]
    Tree(crate::types::TreeConflict),
    /// The HTTP client `watch` polls with could not start
    #[error("cannot start the HTTP client: {0}")]
    HttpClient(reqwest::Error),
    /// `watch` could not create its flag
    #[error("cannot create {0}: {1}")]
    Flag(String, std::io::Error),
    /// stdout could not be written
    #[error(transparent)]
    Stdout(#[from] StdoutError),
    /// The async runtime could not start
    #[error("cannot start the async runtime: {0}")]
    Runtime(std::io::Error),
}

impl StageError {
    /// Whether the failure is only the reader of stdout going away
    pub fn is_broken_pipe(&self) -> bool {
        matches!(self, Self::Stdout(error) if error.is_broken_pipe())
    }
}

#[cfg(test)]
mod tests {
    use super::{PartBytes, S3Endpoint, StageEnv};
    use crate::env::Env;

    fn parse(pairs: &[(&str, &str)]) -> Result<StageEnv, String> {
        StageEnv::parse(&Env::from_pairs(pairs.iter().copied())).map_err(|e| e.to_string())
    }

    #[test]
    fn defaults_fill_empty_variables() {
        let stage = parse(&[
            ("STAGE_BUCKET", "bucket"),
            ("STAGE_RUN", "run-1"),
            ("STAGE_PREFIX", ""),
            ("STAGE_REGION", ""),
        ])
        .unwrap();
        assert_eq!(stage.root.as_str(), "staging/run-1/");
        assert_eq!(stage.root.key("a.bin"), "staging/run-1/a.bin");
        assert_eq!(
            stage.endpoint,
            S3Endpoint::Regional("https://s3.us-east-1.amazonaws.com".into())
        );
        assert_eq!(stage.part_bytes, PartBytes::default());
        assert_eq!(stage.upload.concurrency.get(), 32);
        assert_eq!(stage.upload.chunk_bytes.get(), 128 * 1024 * 1024);
        assert_eq!(stage.imds, "http://169.254.169.254/latest");
    }

    #[test]
    fn each_variable_is_checked_in_order() {
        let base = [("STAGE_BUCKET", "bucket"), ("STAGE_RUN", "run-1")];
        let with = |extra: (&str, &str)| {
            let mut pairs = base.to_vec();
            pairs.push(extra);
            parse(&pairs).unwrap_err()
        };
        assert_eq!(parse(&[]).unwrap_err(), "STAGE_BUCKET is required");
        assert_eq!(
            parse(&[("STAGE_BUCKET", "bucket")]).unwrap_err(),
            "STAGE_RUN is required"
        );
        assert_eq!(
            with(("STAGE_PART_BYTES", "0")),
            "STAGE_PART_BYTES must be 1 to 25769803776"
        );
        assert_eq!(
            with(("STAGE_PART_BYTES", "25769803777")),
            "STAGE_PART_BYTES must be 1 to 25769803776"
        );
        assert_eq!(
            with(("STAGE_PART_BYTES", "abc")),
            "STAGE_PART_BYTES must be 1 to 25769803776"
        );
        assert_eq!(
            with(("STAGE_PREFIX", "a/b/")),
            "STAGE_PREFIX must be one path segment ending in a slash: a/b/"
        );
        assert_eq!(
            with(("STAGE_REGION", "us-east-1\nX=1")),
            "STAGE_REGION is not an AWS region: us-east-1\nX=1"
        );
        assert_eq!(
            with(("STAGE_CONCURRENCY", "0")),
            "STAGE_CONCURRENCY must be a positive number"
        );
        assert_eq!(
            with(("STAGE_S3_ENDPOINT", "ftp://x")),
            "STAGE_S3_ENDPOINT must be an http or https URL: ftp://x"
        );
        assert_eq!(
            parse(&[("STAGE_BUCKET", "bucket"), ("STAGE_RUN", "../run")]).unwrap_err(),
            "STAGE_RUN must be letters, digits, '.', '_' and '-': ../run"
        );
        assert_eq!(
            parse(&[("STAGE_BUCKET", "Bucket"), ("STAGE_RUN", "run-1")]).unwrap_err(),
            "STAGE_BUCKET is not a bucket name: Bucket"
        );
        let stage = parse(&[
            ("STAGE_BUCKET", "bucket"),
            ("STAGE_RUN", "run-1"),
            ("STAGE_S3_ENDPOINT", "http://127.0.0.1:9/"),
            ("STAGE_PART_BYTES", "25769803776"),
        ])
        .unwrap();
        assert_eq!(
            stage.endpoint,
            S3Endpoint::Override("http://127.0.0.1:9".into())
        );
        assert_eq!(stage.part_bytes.get(), 25_769_803_776);
    }
}
