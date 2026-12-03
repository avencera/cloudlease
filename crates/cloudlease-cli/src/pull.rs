//! `cloudlease pull`: pulls a sealed run from the staging distribution into a local
//! directory, checking every file's BLAKE3 hash and joining split files
//!
//! - `pull <run> <out-dir>` downloads, checks and joins the run; safe to rerun after a failure
//! - `pull sign <run>` prints the signed query string that opens every object of the run
//!
//! The bucket's contents are not trusted: every name is checked before it becomes a path,
//! nothing outside `<out-dir>` is touched, no symlink inside it is followed, a manifest is
//! capped in size, and a file lands only once its hash matches. The manifests and partial
//! downloads live in `<out-dir>/.pull`, and one pull at a time holds its lock.
//! CloudFront checks the signature, so these pulls count against its always-free 1 TB a month
//! rather than paid S3 egress

pub mod fetch;
pub mod manifest;
pub mod ranges;
pub mod sign;
pub mod tree;

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Write};
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::Client;
use reqwest::redirect::Policy;
use thiserror::Error;
use tokio::task::{JoinSet, block_in_place};

use self::fetch::{Announce, FetchError, Fetcher, Retry};
use self::manifest::{Joined, Manifest, ManifestError};
use self::sign::{Domain, DomainError, KeyError, KeyPairId, KeyPairIdError, UrlSigner};
use self::tree::{OutDir, TreeError, TreePath, no_follow};
use crate::env::{Env, MissingEnv, positive};
use crate::hash::PULL_BUFFER;
use crate::output::{self, StdoutError};
use crate::types::{
    ASSEMBLE_NAME, Blake3Hex, RunName, RunNameError, SUMS_NAME, StagePrefix, StagePrefixError,
};

/// How long a signature lasts when `STAGE_URL_HOURS` is unset
pub const DEFAULT_URL_HOURS: u64 = 6;

/// The longest `STAGE_URL_HOURS` may ask for
pub const MAX_URL_HOURS: u64 = 168;

/// Objects downloaded at once when `STAGE_JOBS` is unset
pub const DEFAULT_JOBS: usize = 8;

/// Byte ranges of one object downloaded at once when `STAGE_RANGE_JOBS` is unset
pub const DEFAULT_RANGE_JOBS: usize = 4;

/// The bytes in each range when `STAGE_RANGE_BYTES` is unset
pub const DEFAULT_RANGE_BYTES: u64 = 64 * 1024 * 1024;

/// The fewest bytes `STAGE_RANGE_BYTES` may ask for, so no object becomes a flood of requests
pub const MIN_RANGE_BYTES: u64 = 1024;

/// The most bytes `BLAKE3SUMS` or `ASSEMBLE` may hold, so an unpinned manifest cannot exhaust
/// the pull host's memory; a run of [`manifest::MAX_ENTRIES`] long names stays under it
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;

/// The lock file in `.pull` a pull holds while it runs
pub const LOCK_NAME: &str = ".lock";

/// The wait between tries when the hidden `STAGE_RETRY_DELAY_MS` is unset
pub const DEFAULT_RETRY_DELAY: Duration = Duration::from_secs(2);

/// The environment `pull` and `sign` read, all parsed before either runs
#[derive(Debug, Clone)]
pub struct PullEnv {
    /// Signs with `STAGE_PRIVATE_KEY` for `STAGE_KEY_PAIR_ID` on `STAGE_DOMAIN`
    pub signer: UrlSigner,
    /// `STAGE_PREFIX`, default `staging/`
    pub prefix: StagePrefix,
    /// `STAGE_URL_HOURS`, default 6, 1 to 168
    pub url_hours: u64,
    /// `STAGE_JOBS`, default 8
    pub jobs: NonZeroUsize,
    /// `STAGE_ORIGIN`, default `https://<STAGE_DOMAIN>`; the signature still names the domain
    pub origin: String,
    /// `STAGE_SUMS_BLAKE3`, the hash `stage seal` printed, so `BLAKE3SUMS` itself is checked
    pub sums_blake3: Option<Blake3Hex>,
    /// `STAGE_RANGE_JOBS`, default 4; 1 downloads each object as one stream
    pub range_jobs: NonZeroUsize,
    /// `STAGE_RANGE_BYTES`, default 64 MiB, at least 1024
    pub range_bytes: NonZeroU64,
    /// The wait between tries, the hidden test-only `STAGE_RETRY_DELAY_MS` (default 2000)
    pub retry_delay: Duration,
}

impl PullEnv {
    /// Reads the three required variables, then checks every value, so a missing variable is
    /// reported before a malformed one
    pub fn parse(env: &Env) -> Result<Self, PullError> {
        let domain = env.required("STAGE_DOMAIN")?;
        let key_pair_id = env.required("STAGE_KEY_PAIR_ID")?;
        let key_path = PathBuf::from(env.required("STAGE_PRIVATE_KEY")?.into_string());
        let url_hours = env.parse_or(
            "STAGE_URL_HOURS",
            || DEFAULT_URL_HOURS,
            |raw| {
                positive(raw)
                    .map(NonZeroU64::get)
                    .filter(|hours| *hours <= MAX_URL_HOURS)
                    .ok_or(PullError::UrlHours)
            },
        )?;
        let jobs = env.parse_or("STAGE_JOBS", default_count(DEFAULT_JOBS), |raw| {
            count(raw).ok_or(PullError::Jobs)
        })?;
        let pem = read_key(&key_path)?;
        let sums_blake3 = env
            .get("STAGE_SUMS_BLAKE3")
            .map(|raw| Blake3Hex::parse(raw.as_str()).map_err(|_| PullError::SumsBlake3))
            .transpose()?;
        let domain = Domain::parse(domain.as_str())?;
        let key_pair_id = KeyPairId::parse(key_pair_id.as_str())?;
        let prefix = env.parse_or("STAGE_PREFIX", StagePrefix::default, StagePrefix::parse)?;
        let origin = match env.get("STAGE_ORIGIN") {
            Some(origin) => crate::stage::http_url(origin.as_str())
                .ok_or_else(|| PullError::Origin(origin.into_string()))?,
            None => format!("https://{}", domain.as_str()),
        };
        let range_jobs = env.parse_or(
            "STAGE_RANGE_JOBS",
            default_count(DEFAULT_RANGE_JOBS),
            |raw| count(raw).ok_or(PullError::RangeJobs),
        )?;
        let range_bytes = env.parse_or(
            "STAGE_RANGE_BYTES",
            || NonZeroU64::new(DEFAULT_RANGE_BYTES).unwrap_or(NonZeroU64::MIN),
            |raw| {
                positive(raw)
                    .filter(|bytes| bytes.get() >= MIN_RANGE_BYTES)
                    .ok_or(PullError::RangeBytes)
            },
        )?;
        let retry_delay = env.parse_or(
            "STAGE_RETRY_DELAY_MS",
            || DEFAULT_RETRY_DELAY,
            |raw| {
                raw.bytes()
                    .all(|b| b.is_ascii_digit())
                    .then(|| raw.parse().ok())
                    .flatten()
                    .map(Duration::from_millis)
                    .ok_or(PullError::RetryDelay)
            },
        )?;
        let signer = UrlSigner::from_pem(&pem, &key_path, key_pair_id, domain)?;
        Ok(Self {
            signer,
            prefix,
            url_hours,
            jobs,
            origin,
            sums_blake3,
            range_jobs,
            range_bytes,
            retry_delay,
        })
    }

    /// The query string that opens every object of `run` for `STAGE_URL_HOURS` from now
    pub fn sign(&self, run: &RunName) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        self.signer
            .query(&self.prefix, run, now + self.url_hours * 3600)
    }
}

fn default_count(count: usize) -> impl FnOnce() -> NonZeroUsize {
    move || NonZeroUsize::new(count).unwrap_or(NonZeroUsize::MIN)
}

fn count(raw: &str) -> Option<NonZeroUsize> {
    positive(raw).and_then(|count| NonZeroUsize::try_from(count).ok())
}

fn read_key(path: &Path) -> Result<String, PullError> {
    let shown = || PullError::ReadKey(path.display().to_string());
    let mut text = String::new();
    File::open(path)
        .and_then(|mut file| file.read_to_string(&mut text))
        .map_err(|_| shown())?;
    Ok(text)
}

/// One `pull` command
#[derive(Debug, Clone)]
pub enum PullCommand {
    /// Pull a run into a directory
    Pull {
        /// The run
        run: String,
        /// The output directory
        out: OsString,
    },
    /// Print the signed query string for a run
    Sign {
        /// The run
        run: String,
    },
}

/// Parses the environment, then runs `command`
pub fn run(command: PullCommand, env: &Env) -> Result<(), PullError> {
    let pull = PullEnv::parse(env)?;
    match command {
        PullCommand::Sign { run } => {
            let run = RunName::parse(&run).map_err(PullError::Run)?;
            output::line(&pull.sign(&run))?;
            Ok(())
        }
        PullCommand::Pull { run, out } => {
            let run = RunName::parse(&run).map_err(PullError::Run)?;
            let out = OutDir::parse(&out).ok_or(PullError::RootOut)?;
            crate::runtime::block_on(pull_run(pull, run, out)).map_err(PullError::Runtime)?
        }
    }
}

async fn pull_run(pull: PullEnv, run: RunName, out: OutDir) -> Result<(), PullError> {
    let shown_out = out.root().display().to_string();
    fs::create_dir_all(out.root())
        .map_err(|error| PullError::Io(format!("cannot create {shown_out}"), error))?;
    // held until the pull ends, so two pulls never write the same partials at once
    let _lock = lock(&out)?;
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(30))
        // a stalled response fails its try instead of hanging the pull
        .read_timeout(Duration::from_secs(60))
        .redirect(Policy::none())
        .build()
        .map_err(PullError::HttpClient)?;
    let fetcher = Arc::new(Fetcher::new(
        client,
        run.clone(),
        format!("{}/{}{run}/", pull.origin, pull.prefix),
        pull.sign(&run),
        out.clone(),
        pull.range_jobs,
        pull.range_bytes,
        Retry {
            attempts: Retry::ATTEMPTS,
            delay: pull.retry_delay,
        },
    ));

    // a run is sealed once BLAKE3SUMS exists, and only names in it are ever fetched
    let sums_partial = out.state(&format!("{SUMS_NAME}.partial"))?;
    let sums_hash = match fetcher
        .download_whole(SUMS_NAME, &sums_partial, MAX_MANIFEST_BYTES)
        .await
    {
        Ok(hash) => hash,
        Err(error @ FetchError::TooLarge { .. }) => return Err(error.into()),
        Err(error) => {
            eprintln!("cloudlease pull: {error}");
            return Err(PullError::NotSealed(run));
        }
    };
    if pull.sums_blake3.is_some_and(|pin| *pin.hash() != sums_hash) {
        return Err(PullError::SumsMismatch);
    }
    let sums_path = out.state(SUMS_NAME)?;
    fs::rename(&sums_partial, &sums_path)
        .map_err(|error| PullError::Io(format!("cannot keep {SUMS_NAME}"), error))?;
    let manifest = Manifest::parse(&read_manifest(&sums_path, SUMS_NAME)?)?;

    // ASSEMBLE counts only when this run's BLAKE3SUMS lists it, and is checked against it
    let joined = match manifest.assemble() {
        Some(entry) => {
            let dest = TreePath::state(ASSEMBLE_NAME);
            fetcher.fetch(entry, &dest, Announce::Quiet).await?;
            manifest.joined(&read_manifest(&out.path(&dest), ASSEMBLE_NAME)?)?
        }
        None => Vec::new(),
    };
    manifest.check_tree(&joined)?;

    // a joined file that still checks out needs none of its parts
    let mut complete = HashSet::new();
    for whole in &joined {
        let path = out.make_parent(&TreePath::name(&whole.base))?;
        let is_file = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file());
        let hash = || crate::hash::reader(no_follow().read(true).open(&path)?);
        if is_file && block_in_place(hash).is_ok_and(|h| h == *whole.hash.hash()) {
            complete.insert(whole.base.as_str().to_owned());
        }
    }

    let wanted: Vec<_> = manifest
        .entries()
        .iter()
        .filter(|entry| !entry.name.is_assemble())
        .filter(|entry| {
            !entry
                .name
                .part_base()
                .is_some_and(|base| complete.contains(base))
        })
        .cloned()
        .collect();
    fetch_all(&fetcher, wanted, pull.jobs).await?;

    for whole in joined
        .iter()
        .filter(|whole| !complete.contains(whole.base.as_str()))
    {
        block_in_place(|| join(&out, &manifest, whole))?;
        output::line(&format!("joined: {}", whole.base))?;
    }
    output::line(&format!("run {run} pulled to {shown_out}"))?;
    Ok(())
}

// takes `.pull/.lock`, refusing to wait for another pull of the same directory
fn lock(out: &OutDir) -> Result<File, PullError> {
    let path = out.state(LOCK_NAME)?;
    let shown = || path.display().to_string();
    let file = no_follow()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| PullError::Io(format!("cannot open {}", shown()), error))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(PullError::Busy(out.root().display().to_string())),
        Err(TryLockError::Error(error)) => {
            Err(PullError::Io(format!("cannot lock {}", shown()), error))
        }
    }
}

// fetches every entry with up to `jobs` at once, each finished fetch collected as the next
// starts; every fetch runs even when some fail, but none starts once stdout's reader has gone,
// since the pull then ends in failure and a rerun picks up what finished
async fn fetch_all(
    fetcher: &Arc<Fetcher>,
    entries: Vec<manifest::Entry>,
    jobs: NonZeroUsize,
) -> Result<(), PullError> {
    let mut entries = entries.into_iter();
    let mut tasks = JoinSet::new();
    let mut failed = false;
    let mut stdout = None;
    loop {
        while stdout.is_none() && tasks.len() < jobs.get() {
            let Some(entry) = entries.next() else {
                break;
            };
            let fetcher = fetcher.clone();
            tasks.spawn(async move {
                let dest = TreePath::name(&entry.name);
                fetcher.fetch(&entry, &dest, Announce::Pulled).await
            });
        }
        let Some(joined) = tasks.join_next().await else {
            break;
        };
        match joined {
            Ok(Ok(())) => {}
            Ok(Err(FetchError::Stdout(error))) => {
                failed = true;
                stdout = Some(error);
            }
            Ok(Err(error)) => {
                failed = true;
                eprintln!("cloudlease pull: {error}");
            }
            Err(error) => {
                failed = true;
                eprintln!("cloudlease pull: a download task failed: {error}");
            }
        }
    }
    match (stdout, failed) {
        (Some(error), _) => Err(error.into()),
        (None, true) => Err(PullError::SomeFailed),
        (None, false) => Ok(()),
    }
}

// joins a split file's parts in `.pull`, hashing as it copies, and moves it into place only
// once the whole hash matches
fn join(out: &OutDir, manifest: &Manifest, whole: &Joined) -> Result<(), PullError> {
    let base = whole.base.as_str();
    let partial_path = out.state("join.partial")?;
    let io_error = |what: String| move |error| PullError::Io(what, error);
    let mut partial = no_follow()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&partial_path)
        .map_err(io_error(format!("cannot write {}", partial_path.display())))?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0; PULL_BUFFER];
    let part_names: Vec<String> = whole
        .parts
        .indices()
        .map(|index| format!("{base}{}", index.suffix()))
        .collect();
    for part in &part_names {
        let Some(entry) = manifest.get(part) else {
            return Err(PullError::Lacks(base.to_owned(), part.clone()));
        };
        let path = out.make_parent(&TreePath::name(&entry.name))?;
        let mut file = no_follow()
            .read(true)
            .open(&path)
            .map_err(io_error(format!("cannot read {}", path.display())))?;
        loop {
            let read = match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(PullError::Io(
                        format!("cannot read {}", path.display()),
                        error,
                    ));
                }
            };
            hasher.update(&buffer[..read]);
            partial
                .write_all(&buffer[..read])
                .map_err(io_error(format!("cannot write {}", partial_path.display())))?;
        }
    }
    drop(partial);
    if hasher.finalize() != *whole.hash.hash() {
        return Err(PullError::JoinMismatch(base.to_owned()));
    }
    let dest = out.make_parent(&TreePath::name(&whole.base))?;
    fs::rename(&partial_path, &dest).map_err(io_error(format!(
        "cannot move {base} into place at {}",
        dest.display()
    )))?;
    for part in &part_names {
        let path = out.root().join(part);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(PullError::Io(
                    format!("cannot remove {}", path.display()),
                    error,
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

// reads a manifest pull downloaded into `.pull`, refusing more than MAX_MANIFEST_BYTES
fn read_manifest(path: &Path, name: &str) -> Result<Vec<u8>, PullError> {
    let mut bytes = Vec::new();
    no_follow()
        .read(true)
        .open(path)
        .and_then(|file| file.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| PullError::Io(format!("cannot read {}", path.display()), error))?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(FetchError::TooLarge {
            name: name.to_owned(),
            limit: MAX_MANIFEST_BYTES,
        }
        .into());
    }
    Ok(bytes)
}

/// Why a `pull` command failed, displayed after the `cloudlease pull: ` prefix
#[derive(Debug, Error)]
pub enum PullError {
    /// A required variable is unset or empty
    #[error(transparent)]
    Missing(#[from] MissingEnv),
    /// `STAGE_URL_HOURS` is out of range
    #[error("STAGE_URL_HOURS must be 1 to {MAX_URL_HOURS}")]
    UrlHours,
    /// `STAGE_JOBS` is not a positive number
    #[error("STAGE_JOBS must be a positive number")]
    Jobs,
    /// `STAGE_PRIVATE_KEY` cannot be read
    #[error("cannot read {0}")]
    ReadKey(String),
    /// `STAGE_SUMS_BLAKE3` is not a hash
    #[error("STAGE_SUMS_BLAKE3 must be 64 lowercase hex digits")]
    SumsBlake3,
    /// `STAGE_DOMAIN` is not a host name
    #[error(transparent)]
    Domain(#[from] DomainError),
    /// `STAGE_KEY_PAIR_ID` is not a key ID
    #[error(transparent)]
    KeyPairId(#[from] KeyPairIdError),
    /// `STAGE_PREFIX` is not one segment ending in a slash
    #[error(transparent)]
    Prefix(#[from] StagePrefixError),
    /// `STAGE_ORIGIN` is not an http or https URL
    #[error("STAGE_ORIGIN must be an http or https URL: {0}")]
    Origin(String),
    /// `STAGE_RANGE_JOBS` is not a positive number
    #[error("STAGE_RANGE_JOBS must be a positive number")]
    RangeJobs,
    /// `STAGE_RANGE_BYTES` is not a number of at least [`MIN_RANGE_BYTES`]
    #[error("STAGE_RANGE_BYTES must be a number of bytes, at least {MIN_RANGE_BYTES}")]
    RangeBytes,
    /// `STAGE_RETRY_DELAY_MS` is not a number
    #[error("STAGE_RETRY_DELAY_MS must be a whole number of milliseconds")]
    RetryDelay,
    /// The private key is not one pull can sign with
    #[error(transparent)]
    Key(#[from] KeyError),
    /// The run breaks the run rule
    #[error("run {0}")]
    Run(RunNameError),
    /// The output directory is `/`
    #[error("the output directory must not be /")]
    RootOut,
    /// Another pull holds the output directory's lock
    #[error("another cloudlease pull is writing to {0}; wait for it to finish")]
    Busy(String),
    /// A path in the output tree leads through a symlink or a non-directory
    #[error(transparent)]
    Tree(#[from] TreeError),
    /// `BLAKE3SUMS` could not be downloaded
    #[error("no BLAKE3SUMS for run {0}: it is not sealed yet, or the run name is wrong")]
    NotSealed(RunName),
    /// `BLAKE3SUMS` is not the one the seal printed
    #[error("BLAKE3SUMS does not match STAGE_SUMS_BLAKE3")]
    SumsMismatch,
    /// A manifest is malformed or unsafe
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    /// `ASSEMBLE` could not be fetched
    #[error(transparent)]
    Fetch(#[from] FetchError),
    /// At least one object failed; each said why
    #[error("some downloads failed; rerun to resume them")]
    SomeFailed,
    /// A split file names a part `BLAKE3SUMS` does not list
    #[error("{0} lacks {1} in BLAKE3SUMS")]
    Lacks(String, String),
    /// A split file's joined bytes do not have its hash
    #[error("{0} does not match its blake3 hash once joined")]
    JoinMismatch(String),
    /// A local file could not be read, written or moved
    #[error("{0}: {1}")]
    Io(String, io::Error),
    /// The HTTP client could not start
    #[error("cannot start the HTTP client: {0}")]
    HttpClient(reqwest::Error),
    /// stdout could not be written
    #[error(transparent)]
    Stdout(#[from] StdoutError),
    /// The async runtime could not start
    #[error("cannot start the async runtime: {0}")]
    Runtime(io::Error),
}

impl PullError {
    /// Whether the failure is only the reader of stdout going away
    pub fn is_broken_pipe(&self) -> bool {
        match self {
            Self::Stdout(error) | Self::Fetch(FetchError::Stdout(error)) => error.is_broken_pipe(),
            _ => false,
        }
    }
}
