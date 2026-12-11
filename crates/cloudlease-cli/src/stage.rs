//! `cloudlease stage`: stages one run's outputs in the staging bucket from an AWS machine, for
//! `cloudlease pull` to fetch through CloudFront
//!
//! - `put <path> [<name>]` uploads one finished output as `<name>` (default: the file's name),
//!   or every file of a directory as `<name>/<relative path>`, each skipped when it is already
//!   staged unchanged (same size, CRC-64/NVME and metadata). A file over `STAGE_PART_BYTES`
//!   (24 GiB) goes up as `<name>.part-0000`, `-0001`, ... so pulls resume part by part and no
//!   object comes near CloudFront's 50 GB response limit. A multipart upload a failed run left
//!   resumes from its journal
//! - `has <name>` exits 0 when `<name>` is staged in full, 1 when it is not
//! - `seal` writes the run's `BLAKE3SUMS` (and `ASSEMBLE` for split files) and prints the
//!   BLAKE3 hash of `BLAKE3SUMS`
//! - `watch [<flag>]` waits for a Spot interruption notice, then creates `<flag>`
//! - `mint <run> <env-file>` mints a run's credentials as the env file the others read
//!
//! Every object carries `blake3` metadata, and every part also `whole-blake3` and
//! `whole-parts`, so `seal` builds the manifests from metadata alone. The requests go through
//! blob-beam, signed with the run's own credentials and CRC-64/NVME checked end to end

mod bucket;
mod has;
pub mod mint;
mod put;
mod seal;
mod watch;

use std::num::{NonZeroU64, NonZeroUsize};
use std::path::PathBuf;
use std::time::Duration;

use blob_beam::sigv4::{AwsCredentials, Secret};
use blob_beam::upload::{
    DEFAULT_HASH_AHEAD_BYTES, DEFAULT_MAX_OPEN_UPLOADS, DEFAULT_SMALL_STREAMS, MAX_PART_SIZE,
    MIN_PART_SIZE, PartSize, StateDir,
};
use reqwest::Url;
use thiserror::Error;

use crate::env::{Env, MissingEnv, positive};
use crate::output::StdoutError;
use crate::types::{
    AwsRegion, AwsRegionError, BucketName, BucketNameError, ObjectName, ObjectNameError, RunName,
    RunNameError, StagePrefix, StagePrefixError,
};

pub use bucket::S3Error;

/// The largest part a split file is cut into, and the default `STAGE_PART_BYTES`
pub const MAX_PART_BYTES: u64 = 24 * 1024 * 1024 * 1024;

/// Connections in flight across every upload of one command when `STAGE_CONCURRENCY` is unset
pub const DEFAULT_CONCURRENCY: usize = 32;

/// The multipart part size when `STAGE_CHUNK_BYTES` is unset, the 128 MB
/// `multipart_chunksize` the AWS CLI was given
pub const CHUNK_BYTES: u64 = 128 * 1024 * 1024;

/// The memory part buffers may hold when `STAGE_UPLOAD_MEMORY` is unset: 32 parts of 128 MiB
pub const DEFAULT_UPLOAD_MEMORY: u64 = 4 * 1024 * 1024 * 1024;

/// Objects up to this size go up as one request, the AWS CLI's 8 MB multipart threshold
pub const SINGLE_PUT_MAX: u64 = 8 * 1024 * 1024;

/// The first wait between tries when the hidden `STAGE_RETRY_DELAY_MS` is unset
pub const DEFAULT_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Retries of one request (or one part, since its last acknowledgment) before it fails
pub const MAX_RETRIES: u32 = 8;

/// Where upload journals live under `$XDG_STATE_HOME` or `~/.local/state` when
/// `STAGE_STATE_DIR` is unset
pub const STATE_SUBDIR: &str = "cloudlease/stage-uploads";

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

/// How `put`, `has` and `seal` send their requests
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadSettings {
    /// Requests in flight across every upload of one command: `STAGE_CONCURRENCY`, default 32
    pub connections: NonZeroUsize,
    /// The multipart part size aimed for: `STAGE_CHUNK_BYTES`, 5 MiB to 5 GiB, default
    /// 128 MiB (a huge file takes larger parts to stay within 10,000)
    pub part_size: PartSize,
    /// The memory part buffers may hold: `STAGE_UPLOAD_MEMORY`, default 4 GiB, at least one
    /// part
    pub memory: NonZeroU64,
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
    /// `STAGE_CONCURRENCY`, `STAGE_CHUNK_BYTES` and `STAGE_UPLOAD_MEMORY`
    pub upload: UploadSettings,
    /// The pinned regional endpoint, or the test override
    pub endpoint: S3Endpoint,
    /// The metadata service `watch` polls: `STAGE_IMDS_URL`, a hidden test hook
    pub imds: String,
    /// The first wait between tries of one request, the hidden test-only
    /// `STAGE_RETRY_DELAY_MS` (default 250); later waits double up to ten seconds
    pub retry_delay: Duration,
    /// Where `put` keeps its multipart upload journals: `STAGE_STATE_DIR`, else
    /// `$XDG_STATE_HOME/cloudlease/stage-uploads`, else
    /// `$HOME/.local/state/cloudlease/stage-uploads`; `None` when none of them is set to an
    /// absolute path (a relative `STAGE_STATE_DIR` counts from the current directory)
    pub state_dir: Option<PathBuf>,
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
        let connections = env.parse_or(
            "STAGE_CONCURRENCY",
            || NonZeroUsize::new(DEFAULT_CONCURRENCY).unwrap_or(NonZeroUsize::MIN),
            |raw| {
                positive(raw)
                    .and_then(|count| NonZeroUsize::try_from(count).ok())
                    .ok_or(StageError::Concurrency)
            },
        )?;
        let part_size = env.parse_or(
            "STAGE_CHUNK_BYTES",
            || PartSize::new(CHUNK_BYTES).unwrap_or_default(),
            |raw| {
                positive(raw)
                    .and_then(|bytes| PartSize::new(bytes.get()).ok())
                    .ok_or(StageError::ChunkBytes)
            },
        )?;
        let memory = env.parse_or(
            "STAGE_UPLOAD_MEMORY",
            || NonZeroU64::new(DEFAULT_UPLOAD_MEMORY).unwrap_or(NonZeroU64::MIN),
            |raw| positive(raw).ok_or(StageError::UploadMemory),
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
        let retry_delay = env.parse_or(
            "STAGE_RETRY_DELAY_MS",
            || DEFAULT_RETRY_DELAY,
            |raw| {
                raw.bytes()
                    .all(|b| b.is_ascii_digit())
                    .then(|| raw.parse().ok())
                    .flatten()
                    .map(Duration::from_millis)
                    .ok_or(StageError::RetryDelay)
            },
        )?;
        let absolute = |name: &str| {
            env.get(name)
                .map(|value| PathBuf::from(value.into_string()))
                .filter(|path| path.is_absolute())
        };
        let state_dir = env
            .get("STAGE_STATE_DIR")
            .map(|dir| PathBuf::from(dir.into_string()))
            .or_else(|| absolute("XDG_STATE_HOME").map(|state| state.join(STATE_SUBDIR)))
            .or_else(|| absolute("HOME").map(|home| home.join(".local/state").join(STATE_SUBDIR)));
        Ok(Self {
            bucket,
            region,
            root: StageRoot::new(&prefix, &run),
            part_bytes,
            upload: UploadSettings {
                connections,
                part_size,
                memory,
            },
            endpoint,
            imds,
            retry_delay,
            state_dir,
        })
    }
}

/// The run's credentials, read only from `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and the
/// optional `AWS_SESSION_TOKEN` that `mint` writes, never from a profile or the shared
/// credentials file, so a machine never signs with anything but its run's credentials
pub fn credentials(env: &Env) -> Result<AwsCredentials, MissingEnv> {
    let access_key_id = env.required("AWS_ACCESS_KEY_ID")?.into_string();
    let secret_access_key = Secret::new(env.required("AWS_SECRET_ACCESS_KEY")?.into_string());
    let session_token = env
        .get("AWS_SESSION_TOKEN")
        .map(|token| Secret::new(token.into_string()));
    Ok(AwsCredentials {
        access_key_id,
        secret_access_key,
        session_token,
    })
}

// an http or https URL, without the trailing slash requests append their own path after
pub(crate) fn http_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| raw.trim_end_matches('/').to_owned())
}

/// `put`'s flags; each one left unset falls back to its environment variable, then its default
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PutFlags {
    /// Upload even objects already staged unchanged
    pub force: bool,
    /// `--concurrency`, over `STAGE_CONCURRENCY`
    pub concurrency: Option<NonZeroUsize>,
    /// `--part-size` in bytes, over `STAGE_CHUNK_BYTES`
    pub part_size: Option<u64>,
    /// `--upload-memory` in bytes, over `STAGE_UPLOAD_MEMORY`
    pub upload_memory: Option<u64>,
    /// `--max-open-uploads`, multipart uploads open at once (16)
    pub max_open_uploads: Option<NonZeroUsize>,
    /// `--small-streams`, single-request uploads at once beside them (64)
    pub small_streams: Option<NonZeroUsize>,
    /// `--hash-ahead` in bytes hashed ahead of the upload queue (4 GiB)
    pub hash_ahead: Option<u64>,
    /// `--state-dir`, over `STAGE_STATE_DIR`
    pub state_dir: Option<PathBuf>,
}

/// `put`'s settings once its flags are laid over the environment
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutOptions {
    /// Upload even objects already staged unchanged
    pub force: bool,
    /// Connections, part size and memory
    pub upload: UploadSettings,
    /// Multipart uploads open at once
    pub max_open_uploads: NonZeroUsize,
    /// Single-request uploads at once
    pub small_streams: NonZeroUsize,
    /// Bytes hashed ahead of the upload queue
    pub hash_ahead: u64,
}

impl PutFlags {
    /// Lays the flags over `stage`'s environment settings, checking each the way its variable
    /// is checked
    pub fn resolve(&self, stage: &StageEnv) -> Result<(PutOptions, StateDir), StageError> {
        let part_size = match self.part_size {
            Some(bytes) => PartSize::new(bytes).map_err(|_| StageError::PartSizeFlag)?,
            None => stage.upload.part_size,
        };
        let memory = match self.upload_memory {
            Some(bytes) => NonZeroU64::new(bytes).ok_or(StageError::UploadMemoryFlag)?,
            None => stage.upload.memory,
        };
        let state_dir = self
            .state_dir
            .clone()
            .or_else(|| stage.state_dir.clone())
            .ok_or(StageError::NoStateDir)?;
        let state_dir = StateDir::new(&state_dir)
            .map_err(|error| StageError::StateDir(format!("{error:#}")))?;
        let options = PutOptions {
            force: self.force,
            upload: UploadSettings {
                connections: self.concurrency.unwrap_or(stage.upload.connections),
                part_size,
                memory,
            },
            max_open_uploads: self.max_open_uploads.unwrap_or(
                NonZeroUsize::new(DEFAULT_MAX_OPEN_UPLOADS).unwrap_or(NonZeroUsize::MIN),
            ),
            small_streams: self
                .small_streams
                .unwrap_or(NonZeroUsize::new(DEFAULT_SMALL_STREAMS).unwrap_or(NonZeroUsize::MIN)),
            hash_ahead: self.hash_ahead.unwrap_or(DEFAULT_HASH_AHEAD_BYTES),
        };
        Ok((options, state_dir))
    }
}

/// One `stage` command other than `mint`
#[derive(Debug, Clone)]
pub enum StageCommand {
    /// Upload a file or a directory's files, by default under their own names
    Put {
        /// The file to upload (a symlink uploads its target's bytes under the link's name), or
        /// a directory whose every file is uploaded
        path: PathBuf,
        /// The name to stage it as; empty means the file's name, or for a directory no prefix
        name: Option<String>,
        /// Flags over the environment's settings
        flags: PutFlags,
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

// `has` and `seal` never upload a file, the only uploads that keep a journal, but the uploader
// takes a directory all the same
fn unused_state_dir() -> Result<StateDir, StageError> {
    StateDir::new(std::env::temp_dir()).map_err(|error| StageError::StateDir(format!("{error:#}")))
}

/// Parses the environment, then runs `command`
pub fn run(command: StageCommand, env: &Env) -> Result<StageOutcome, StageError> {
    let stage = StageEnv::parse(env)?;
    let connect = |upload: &UploadSettings, state_dir: StateDir| {
        let credentials = credentials(env)?;
        Ok::<_, StageError>(bucket::Bucket::connect(
            &stage,
            credentials,
            upload,
            state_dir,
        )?)
    };
    match command {
        StageCommand::Put { path, name, flags } => {
            let name = name.filter(|name| !name.is_empty());
            let (options, state_dir) = flags.resolve(&stage)?;
            let bucket = connect(&options.upload, state_dir)?;
            crate::runtime::block_on(put::put(&stage, &bucket, &path, name, &options))
                .map_err(StageError::Runtime)??;
            Ok(StageOutcome::Done)
        }
        StageCommand::Has { name } => {
            let name = ObjectName::parse(&name)?;
            let bucket = connect(&stage.upload, unused_state_dir()?)?;
            let staged = crate::runtime::block_on(has::has(&stage, &bucket, &name))
                .map_err(StageError::Runtime)??;
            Ok(if staged {
                StageOutcome::Done
            } else {
                StageOutcome::NotStaged
            })
        }
        StageCommand::Seal => {
            let bucket = connect(&stage.upload, unused_state_dir()?)?;
            let hash = crate::runtime::block_on(seal::seal(&stage, &bucket))
                .map_err(StageError::Runtime)??;
            crate::output::line(&hash.to_string())?;
            Ok(StageOutcome::Done)
        }
        StageCommand::Watch { flag } => {
            let flag = flag
                .filter(|flag| !flag.as_os_str().is_empty())
                .unwrap_or_else(|| PathBuf::from(DEFAULT_FLAG));
            crate::runtime::block_on(watch::watch(&stage.imds, &flag))
                .map_err(StageError::Runtime)??;
            Ok(StageOutcome::Done)
        }
    }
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
    /// `STAGE_CHUNK_BYTES` is not a part size S3 takes
    #[error("STAGE_CHUNK_BYTES must be {MIN_PART_SIZE} to {MAX_PART_SIZE}")]
    ChunkBytes,
    /// `--part-size` is not a part size S3 takes
    #[error("--part-size must be {MIN_PART_SIZE} to {MAX_PART_SIZE} bytes")]
    PartSizeFlag,
    /// `STAGE_UPLOAD_MEMORY` is not a positive number
    #[error("STAGE_UPLOAD_MEMORY must be a positive number")]
    UploadMemory,
    /// `--upload-memory` is zero
    #[error("--upload-memory must be a positive number of bytes")]
    UploadMemoryFlag,
    /// `STAGE_RETRY_DELAY_MS` is not a number
    #[error("STAGE_RETRY_DELAY_MS must be a whole number of milliseconds")]
    RetryDelay,
    /// No state directory could be found for `put`'s upload journals
    #[error(
        "no directory for upload journals: set STAGE_STATE_DIR or --state-dir (neither \
         XDG_STATE_HOME nor HOME is an absolute path)"
    )]
    NoStateDir,
    /// The state directory cannot be used
    #[error("bad state directory: {0}")]
    StateDir(String),
    /// A URL variable is not an http or https URL
    #[error("{0} must be an http or https URL: {1}")]
    Url(&'static str, String),
    /// The name to stage or check breaks a name rule
    #[error(transparent)]
    Name(#[from] ObjectNameError),
    /// `put` was given something other than a regular file or a directory
    #[error("not a file or a directory: {0}")]
    NotAFile(String),
    /// `put` was given a directory without a file in it
    #[error("no file to stage under {0}")]
    EmptyDirectory(String),
    /// The file would need more parts than a 4-digit suffix can name
    #[error("{0} needs more than 9999 parts")]
    TooManyParts(String),
    /// The file or directory could not be read
    #[error("cannot read {0}: {1}")]
    Read(String, String),
    /// An S3 request failed with something other than "not found"
    #[error(transparent)]
    S3(#[from] S3Error),
    /// An object's metadata could not be built
    #[error("bad object metadata: {0}")]
    Metadata(String),
    /// An upload's reply was lost and what S3 holds now could not be shown to be it
    #[error("cannot tell whether {0} was staged ({1}); stage it again")]
    Unsettled(String, String),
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
    use std::num::NonZeroUsize;

    use super::{PartBytes, PutFlags, S3Endpoint, StageEnv};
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
        assert_eq!(stage.upload.connections.get(), 32);
        assert_eq!(stage.upload.part_size.get(), 128 * 1024 * 1024);
        assert_eq!(stage.upload.memory.get(), 4 * 1024 * 1024 * 1024);
        assert_eq!(stage.imds, "http://169.254.169.254/latest");
        assert_eq!(stage.state_dir, None);
    }

    #[test]
    fn journals_go_to_the_first_absolute_state_directory() {
        let base = [("STAGE_BUCKET", "bucket"), ("STAGE_RUN", "run-1")];
        let state_dir = |extra: &[(&str, &str)]| {
            let mut pairs = base.to_vec();
            pairs.extend_from_slice(extra);
            parse(&pairs).unwrap().state_dir
        };
        assert_eq!(state_dir(&[("HOME", "home")]), None);
        assert_eq!(
            state_dir(&[("HOME", "/home/u"), ("XDG_STATE_HOME", "state")]),
            Some("/home/u/.local/state/cloudlease/stage-uploads".into())
        );
        assert_eq!(
            state_dir(&[("HOME", "/home/u"), ("XDG_STATE_HOME", "/xdg")]),
            Some("/xdg/cloudlease/stage-uploads".into())
        );
        assert_eq!(
            state_dir(&[("XDG_STATE_HOME", "/xdg"), ("STAGE_STATE_DIR", "journals")]),
            Some("journals".into())
        );

        let stage = parse(&base).unwrap();
        let error = PutFlags::default().resolve(&stage).unwrap_err().to_string();
        assert!(
            error.starts_with("no directory for upload journals"),
            "{error}"
        );
        let flags = PutFlags {
            state_dir: Some("/flag".into()),
            part_size: Some(5 * 1024 * 1024),
            concurrency: NonZeroUsize::new(3),
            ..PutFlags::default()
        };
        let (options, dir) = flags.resolve(&stage).unwrap();
        assert_eq!(dir.path(), std::path::Path::new("/flag"));
        assert_eq!(options.upload.part_size.get(), 5 * 1024 * 1024);
        assert_eq!(options.upload.connections.get(), 3);
        assert_eq!(options.max_open_uploads.get(), 16);
        assert_eq!(options.small_streams.get(), 64);
        let small = PutFlags {
            state_dir: Some("/flag".into()),
            part_size: Some(1024),
            ..PutFlags::default()
        };
        assert_eq!(
            small.resolve(&stage).unwrap_err().to_string(),
            "--part-size must be 5242880 to 5368709120 bytes"
        );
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
            with(("STAGE_CHUNK_BYTES", "1048576")),
            "STAGE_CHUNK_BYTES must be 5242880 to 5368709120"
        );
        assert_eq!(
            with(("STAGE_UPLOAD_MEMORY", "0")),
            "STAGE_UPLOAD_MEMORY must be a positive number"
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
