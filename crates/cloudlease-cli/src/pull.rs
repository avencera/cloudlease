//! `cloudlease pull`: pulls a sealed run from the staging distribution into a local
//! directory, checking every file's BLAKE3 hash and joining split files
//!
//! - `pull <run> <out-dir>` downloads, checks and joins the run; safe to rerun after a failure
//! - `pull sign <run>` prints the signed query string that opens every object of the run
//!
//! The bucket's contents are not trusted: both manifests are parsed strictly and every name is
//! checked before anything is written, nothing outside `<out-dir>` is touched, no symlink
//! inside it is followed, a manifest is capped in size, and a file lands only once its hash
//! matches. blob-beam does the downloads: ranged, resumable from `<name>.blob-beam.part` and
//! `<name>.blob-beam.state.json` beside each file, and joined split files written straight
//! into place. One pull at a time holds `<out-dir>/.cloudlease-pull.lock`. CloudFront checks
//! the signature, so these pulls count against its always-free 1 TB a month rather than paid
//! S3 egress

pub mod manifest;
pub mod sign;

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, Read, Write};
use std::num::{NonZeroU64, NonZeroUsize};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use blob_beam::bulk::{
    BulkFile, BulkJoin, BulkOptions, BulkPlan, BulkReport, DEFAULT_SMALL_STREAMS,
    check_no_symlinks, run_bulk,
};
use blob_beam::cloudfront::SignedQuery;
use blob_beam::engine::{DownloadOutcome, EventSink, FetchEvent};
use blob_beam::retry::RetryPolicy;
use blob_beam::transport::ObjectReply;
use blob_beam::{
    ExpectedDigest, FetchConfig, Fetcher, RedactedUrl, RemoteObject, SafeRelPath, Transport,
    TransportConfig, Verification, WriteMode,
};
use thiserror::Error;

use self::manifest::{Joined, Manifest, ManifestError};
use self::sign::{Domain, DomainError, KeyError, KeyPairId, KeyPairIdError, SignError, UrlSigner};
use crate::env::{Env, MissingEnv, positive};
use crate::output::{self, StdoutError};
use crate::types::{
    ASSEMBLE_NAME, Blake3Hex, ManifestName, PULL_LOCK_NAME, RunName, RunNameError, SUMS_NAME,
    StagePrefix, StagePrefixError,
};

/// How long a signature lasts when `STAGE_URL_HOURS` is unset
pub const DEFAULT_URL_HOURS: u64 = 6;

/// The longest `STAGE_URL_HOURS` may ask for
pub const MAX_URL_HOURS: u64 = 168;

/// Large objects downloaded at once when `STAGE_JOBS` is unset
pub const DEFAULT_JOBS: usize = 8;

/// Byte ranges of one object downloaded at once when `STAGE_RANGE_JOBS` is unset
pub const DEFAULT_RANGE_JOBS: usize = 4;

/// The largest range one request covers when `STAGE_RANGE_BYTES` is unset
pub const DEFAULT_RANGE_BYTES: u64 = 64 * 1024 * 1024;

/// The fewest bytes `STAGE_RANGE_BYTES` may ask for
pub const MIN_RANGE_BYTES: u64 = 1024;

/// The most bytes `BLAKE3SUMS` or `ASSEMBLE` may hold, so an unpinned manifest cannot exhaust
/// the pull host's memory; a run of [`manifest::MAX_ENTRIES`] long names stays under it
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;

/// The first wait between tries when the hidden `STAGE_RETRY_DELAY_MS` is unset
pub const DEFAULT_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Retries of one request (or one range, since its last progress) before it fails
pub const MAX_RETRIES: u32 = 8;

/// What opens the run's objects: a key that signs here, or a query signed elsewhere
#[derive(Debug)]
pub enum Authority {
    /// `STAGE_PRIVATE_KEY` for `STAGE_KEY_PAIR_ID`, signing for `STAGE_URL_HOURS`
    Signer(Box<UrlSigner>),
    /// A ready-made signed query (`--signed-query-file` or `STAGE_SIGNED_QUERY`), so the pull
    /// host needs no private key
    Signed(SignedQuery),
}

/// Where a pull gets its authority from
#[derive(Debug, Clone, Copy)]
pub enum Need<'a> {
    /// `pull sign`: always the private key
    Signer,
    /// `pull`: the signed query in this file, else `STAGE_SIGNED_QUERY`, else the private key
    Query(Option<&'a Path>),
}

/// The environment `pull` and `sign` read, all parsed before either runs
#[derive(Debug)]
pub struct PullEnv {
    /// What opens the run's objects
    pub authority: Authority,
    /// `STAGE_PREFIX`, default `staging/`
    pub prefix: StagePrefix,
    /// `STAGE_URL_HOURS`, default 6, 1 to 168
    pub url_hours: u64,
    /// `STAGE_JOBS`, default 8: large objects downloaded at once
    pub jobs: NonZeroUsize,
    /// `STAGE_ORIGIN`, default `https://<STAGE_DOMAIN>`; the signature still names the domain
    pub origin: String,
    /// `STAGE_SUMS_BLAKE3`, the hash `stage seal` printed, so `BLAKE3SUMS` itself is checked
    pub sums_blake3: Option<Blake3Hex>,
    /// `STAGE_RANGE_JOBS`, default 4; 1 fetches one range of an object at a time
    pub range_jobs: NonZeroUsize,
    /// `STAGE_RANGE_BYTES`, default 64 MiB, at least 1024: the largest range one request
    /// covers, rounded down to a power of two (blob-beam scales it down to 2 MiB for an object
    /// with fewer ranges than range jobs, and streams one of 4 MiB or less whole)
    pub range_bytes: NonZeroU64,
    /// The first wait between tries, the hidden test-only `STAGE_RETRY_DELAY_MS` (default
    /// 2000); later waits double up to ten seconds
    pub retry_delay: Duration,
    /// `STAGE_CONNECTIONS`: requests in flight at once; `None` means jobs × range jobs
    pub connections: Option<NonZeroUsize>,
}

impl PullEnv {
    /// Reads the required variables, then checks every value, so a missing variable is
    /// reported before a malformed one
    pub fn parse(env: &Env, need: Need<'_>) -> Result<Self, PullError> {
        let domain = env.required("STAGE_DOMAIN")?;
        let signed = match need {
            Need::Signer => None,
            Need::Query(Some(file)) => Some(read_query_file(file)?),
            Need::Query(None) => env
                .get("STAGE_SIGNED_QUERY")
                .map(|query| {
                    query
                        .as_str()
                        .parse::<SignedQuery>()
                        .map_err(|error| PullError::SignedQuery(format!("{error:#}")))
                })
                .transpose()?,
        };
        let key = match signed {
            Some(_) => None,
            None => {
                let key_pair_id = env.required("STAGE_KEY_PAIR_ID")?;
                let key_path = PathBuf::from(env.required("STAGE_PRIVATE_KEY")?.into_string());
                Some((key_pair_id, key_path))
            }
        };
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
        let pem = key
            .as_ref()
            .map(|(_, key_path)| read_key(key_path))
            .transpose()?;
        let sums_blake3 = env
            .get("STAGE_SUMS_BLAKE3")
            .map(|raw| Blake3Hex::parse(raw.as_str()).map_err(|_| PullError::SumsBlake3))
            .transpose()?;
        let domain = Domain::parse(domain.as_str())?;
        let key_pair_id = key
            .as_ref()
            .map(|(id, _)| KeyPairId::parse(id.as_str()))
            .transpose()?;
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
        let connections = env
            .get("STAGE_CONNECTIONS")
            .map(|raw| count(raw.as_str()).ok_or(PullError::Connections))
            .transpose()?;
        let authority = match (signed, pem, key, key_pair_id) {
            (Some(query), ..) => Authority::Signed(query),
            (None, Some(pem), Some((_, key_path)), Some(key_pair_id)) => Authority::Signer(
                Box::new(UrlSigner::from_pem(&pem, &key_path, key_pair_id, domain)?),
            ),
            // a missing key is reported above, before any value is checked
            (None, ..) => return Err(MissingEnv("STAGE_PRIVATE_KEY").into()),
        };
        Ok(Self {
            authority,
            prefix,
            url_hours,
            jobs,
            origin,
            sums_blake3,
            range_jobs,
            range_bytes,
            retry_delay,
            connections,
        })
    }

    /// The query string that opens every object of `run`: the given one, or one signed now
    /// for `STAGE_URL_HOURS`
    pub fn query(&self, run: &RunName) -> Result<SignedQuery, PullError> {
        match &self.authority {
            Authority::Signed(query) => Ok(query.clone()),
            Authority::Signer(signer) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |since| since.as_secs());
                Ok(signer.query(&self.prefix, run, now + self.url_hours * 3600)?)
            }
        }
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

// a signed query is a few KB; anything far past that is not one
fn read_query_file(path: &Path) -> Result<SignedQuery, PullError> {
    let shown = path.display().to_string();
    let mut text = String::new();
    File::open(path)
        .and_then(|file| file.take(64 * 1024).read_to_string(&mut text))
        .map_err(|error| PullError::Io(format!("cannot read {shown}"), error))?;
    text.parse()
        .map_err(|error| PullError::SignedQuery(format!("{shown}: {error:#}")))
}

/// `pull`'s flags
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullFlags {
    /// Skip hashing each file and joined file, so a file already in place is kept when its
    /// size matches the object's, and a joined file whenever it exists; `BLAKE3SUMS` is still
    /// checked against `STAGE_SUMS_BLAKE3`, and `ASSEMBLE` against `BLAKE3SUMS`
    pub no_verify: bool,
    /// Keep the `.part-NNNN` files of each file this pull joins; a joined file already in
    /// place that checks out is not joined again, so its parts come back only with `force`
    pub keep_parts: bool,
    /// Download every file again, even those already in place
    pub force: bool,
    /// Small files (4 MiB or less) downloaded at once beside the large ones (64)
    pub small_streams: Option<NonZeroUsize>,
    /// Requests in flight at once, over `STAGE_CONNECTIONS`
    pub connections: Option<NonZeroUsize>,
    /// A file holding the signed query to use instead of signing, over `STAGE_SIGNED_QUERY`
    pub signed_query_file: Option<PathBuf>,
    /// How downloads write: around the page cache (`direct`, the default) or through it
    pub write_mode: Option<WriteMode>,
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
        /// The flags
        flags: PullFlags,
    },
    /// Print the signed query string for a run
    Sign {
        /// The run
        run: String,
    },
}

/// The directory a run is pulled into, with one trailing slash removed; never `/`
#[derive(Debug, Clone)]
pub struct OutDir(PathBuf);

impl OutDir {
    /// Parses the argument, refusing an empty one and the root however many slashes spell it
    pub fn parse(arg: &std::ffi::OsStr) -> Option<Self> {
        let bytes = arg.as_bytes();
        let stripped = bytes.strip_suffix(b"/").unwrap_or(bytes);
        // `//` and `///` are the root too; an empty argument is all slashes vacuously
        let root = stripped.iter().all(|byte| *byte == b'/');
        (!root).then(|| Self(PathBuf::from(OsString::from_vec(stripped.to_vec()))))
    }

    /// The directory itself
    pub fn root(&self) -> &Path {
        &self.0
    }
}

/// Parses the environment, then runs `command`
pub fn run(command: PullCommand, env: &Env) -> Result<(), PullError> {
    match command {
        PullCommand::Sign { run } => {
            let pull = PullEnv::parse(env, Need::Signer)?;
            let run = RunName::parse(&run).map_err(PullError::Run)?;
            output::line(pull.query(&run)?.expose())?;
            Ok(())
        }
        PullCommand::Pull { run, out, flags } => {
            let pull = PullEnv::parse(env, Need::Query(flags.signed_query_file.as_deref()))?;
            let run = RunName::parse(&run).map_err(PullError::Run)?;
            let out = OutDir::parse(&out).ok_or(PullError::RootOut)?;
            crate::runtime::block_on(pull_run(pull, run, out, flags)).map_err(PullError::Runtime)?
        }
    }
}

// the objects of one run under one signed query
struct Origin {
    base: String,
    query: SignedQuery,
}

impl Origin {
    fn object(&self, name: &str) -> Result<RemoteObject, PullError> {
        let url = format!("{}{name}?{}", self.base, self.query.expose());
        RedactedUrl::parse(&url)
            .map(RemoteObject::plain)
            .map_err(|error| PullError::Fetch(format!("{error:#}")))
    }
}

async fn pull_run(
    pull: PullEnv,
    run: RunName,
    out: OutDir,
    flags: PullFlags,
) -> Result<(), PullError> {
    let root = out.root();
    let shown_out = root.display().to_string();
    fs::create_dir_all(root)
        .map_err(|error| PullError::Io(format!("cannot create {shown_out}"), error))?;
    // held until the pull ends, so two pulls never write the same files at once
    let _lock = lock(root)?;
    let connections = flags
        .connections
        .or(pull.connections)
        .unwrap_or_else(|| pull.jobs.saturating_mul(pull.range_jobs));
    let transport = Transport::new(TransportConfig {
        connections,
        ..TransportConfig::default()
    })
    .map_err(|error| PullError::Transport(format!("{error:#}")))?;
    let config = FetchConfig {
        concurrency: pull.range_jobs,
        chunk_size: pull.range_bytes,
        retry: RetryPolicy {
            max_retries: MAX_RETRIES,
            base_delay: pull.retry_delay,
            max_delay: pull.retry_delay.max(Duration::from_secs(10)),
        },
        write_mode: flags.write_mode.unwrap_or_default(),
        ..FetchConfig::default()
    };
    let fetcher = Fetcher::with_transport(transport, config, events());
    let origin = Origin {
        base: format!("{}/{}{run}/", pull.origin, pull.prefix),
        query: pull.query(&run)?,
    };

    // a run is sealed once BLAKE3SUMS exists, and only names in it are ever fetched
    let limit = usize::try_from(MAX_MANIFEST_BYTES).unwrap_or(usize::MAX);
    let sums = match fetcher.fetch_bytes(&origin.object(SUMS_NAME)?, limit).await {
        Ok(ObjectReply::Found(bytes)) => bytes,
        Ok(ObjectReply::Missing(status) | ObjectReply::Forbidden(status)) => {
            eprintln!("cloudlease pull: {status}");
            return Err(PullError::NotSealed(run));
        }
        Err(error) => {
            return Err(PullError::Fetch(format!(
                "cannot fetch {SUMS_NAME}: {error:#}"
            )));
        }
    };
    if pull
        .sums_blake3
        .is_some_and(|pin| *pin.hash() != blake3::hash(&sums))
    {
        return Err(PullError::SumsMismatch);
    }
    let manifest = Manifest::parse(&sums)?;
    // nothing is written, the manifests included, until every listed name is known to land
    // and to lead through no symlink (the joined files are checked again once ASSEMBLE names
    // them), so a refused run never leaves its manifests beside an earlier run's files
    manifest.check_tree(&[])?;
    check_paths(
        root,
        manifest
            .entries()
            .iter()
            .map(|entry| entry.name.as_str())
            .chain([SUMS_NAME]),
    )?;

    let verify = |hash: &Blake3Hex| {
        if flags.no_verify {
            Verification::None
        } else {
            Verification::Digest(ExpectedDigest::Blake3(beam_hash(hash)))
        }
    };
    // ASSEMBLE counts only when this run's BLAKE3SUMS lists it, and is always checked against
    // it, since it decides which files are joined; like BLAKE3SUMS it is capped and checked in
    // memory, so nothing over the cap or unchecked ever lands
    let (joined, assemble) = match manifest.assemble() {
        Some(entry) => {
            let fetched = || format!("cannot fetch {ASSEMBLE_NAME}");
            let assemble = match fetcher
                .fetch_bytes(&origin.object(ASSEMBLE_NAME)?, limit)
                .await
            {
                Ok(ObjectReply::Found(bytes)) => bytes,
                Ok(ObjectReply::Missing(status) | ObjectReply::Forbidden(status)) => {
                    return Err(PullError::Fetch(format!("{}: {status}", fetched())));
                }
                Err(error) => return Err(PullError::Fetch(format!("{}: {error:#}", fetched()))),
            };
            if blake3::hash(&assemble) != *entry.hash.hash() {
                return Err(PullError::AssembleMismatch);
            }
            (manifest.joined(&assemble)?, Some(assemble))
        }
        None => (Vec::new(), None),
    };
    manifest.check_tree(&joined)?;
    check_paths(root, joined.iter().map(|whole| whole.base.as_str()))?;

    let mut joins = Vec::new();
    for whole in &joined {
        joins.push(BulkJoin {
            rel_path: safe(&whole.base)?,
            parts: parts_of(&manifest, whole)?,
            verification: verify(&whole.hash),
        });
    }
    let mut files = Vec::new();
    for entry in manifest
        .entries()
        .iter()
        .filter(|entry| !entry.name.is_assemble())
    {
        files.push(BulkFile {
            object: origin.object(entry.name.as_str())?,
            rel_path: safe(&entry.name)?,
            verification: verify(&entry.hash),
            size: None,
        });
    }
    write_atomic(root, SUMS_NAME, &sums)?;
    if let Some(assemble) = &assemble {
        write_atomic(root, ASSEMBLE_NAME, assemble)?;
    }
    let options = BulkOptions {
        file_concurrency: pull.jobs,
        small_streams: flags
            .small_streams
            .unwrap_or(NonZeroUsize::new(DEFAULT_SMALL_STREAMS).unwrap_or(NonZeroUsize::MIN)),
        keep_parts: flags.keep_parts,
        force: flags.force,
    };
    let report = run_bulk(&fetcher, BulkPlan { files, joins }, root, options)
        .await
        .map_err(|error| PullError::Downloads(format!("{error:#}")))?;
    announce(root, &report)?;
    output::line(&format!("run {run} pulled to {shown_out}"))?;
    Ok(())
}

// `pulled: <name>` for each file fetched now, then `joined: <name>` for each file joined now;
// a joined file written straight from its parts is only joined
fn announce(root: &Path, report: &BulkReport) -> Result<(), PullError> {
    let joined: HashSet<PathBuf> = report
        .joined
        .iter()
        .map(|(path, _)| path.join_under(root))
        .collect();
    let mut pulled: Vec<String> = report
        .files
        .iter()
        .filter(|file| file.outcome == DownloadOutcome::Downloaded && !joined.contains(&file.dest))
        .map(|file| {
            file.dest
                .strip_prefix(root)
                .unwrap_or(&file.dest)
                .display()
                .to_string()
        })
        .collect();
    pulled.sort();
    for name in pulled {
        output::line(&format!("pulled: {name}"))?;
    }
    for (path, now) in &report.joined {
        if *now {
            output::line(&format!("joined: {path}"))?;
        }
    }
    Ok(())
}

fn beam_hash(hash: &Blake3Hex) -> blob_beam::Blake3Hex {
    blob_beam::Blake3Hex::from_bytes(*hash.hash().as_bytes())
}

// every manifest name is a safe relative path already: ours is the stricter rule
fn safe(name: &ManifestName) -> Result<SafeRelPath, PullError> {
    name.as_str()
        .parse()
        .map_err(|error| PullError::Tree(format!("{error:#}")))
}

fn parts_of(manifest: &Manifest, whole: &Joined) -> Result<Vec<SafeRelPath>, PullError> {
    let base = whole.base.as_str();
    whole
        .parts
        .indices()
        .map(|index| {
            let part = format!("{base}{}", index.suffix());
            match manifest.get(&part) {
                Some(entry) => safe(&entry.name),
                None => Err(PullError::Lacks(base.to_owned(), part)),
            }
        })
        .collect()
}

// refuses a name that leads through a symlink inside the output, before anything is written
fn check_paths<'a>(root: &Path, names: impl IntoIterator<Item = &'a str>) -> Result<(), PullError> {
    for name in names {
        let path: SafeRelPath = name
            .parse()
            .map_err(|error| PullError::Tree(format!("{error:#}")))?;
        check_no_symlinks(root, &path).map_err(|error| PullError::Tree(format!("{error:#}")))?;
    }
    Ok(())
}

fn no_follow() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.custom_flags(libc::O_NOFOLLOW);
    options
}

// takes `<out>/.cloudlease-pull.lock`, refusing to wait for another pull of the same directory
fn lock(root: &Path) -> Result<File, PullError> {
    let path = root.join(PULL_LOCK_NAME);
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
        Err(TryLockError::WouldBlock) => Err(PullError::Busy(root.display().to_string())),
        Err(TryLockError::Error(error)) => {
            Err(PullError::Io(format!("cannot lock {}", shown()), error))
        }
    }
}

// writes `bytes` to a fresh temporary file in `root`, then renames it over `name`, which
// replaces a symlink there rather than writing through it; it is created 0666 less the umask,
// like every downloaded file, not tempfile's owner-only 0600
fn write_atomic(root: &Path, name: &str, bytes: &[u8]) -> Result<(), PullError> {
    let dest = root.join(name);
    let fail = |what: &str| {
        let what = format!("cannot {what} {}", dest.display());
        move |error: io::Error| PullError::Io(what, error)
    };
    let mut file = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o666))
        .tempfile_in(root)
        .map_err(fail("write"))?;
    file.write_all(bytes)
        .and_then(|()| file.as_file().sync_data())
        .map_err(fail("write"))?;
    file.persist(&dest)
        .map_err(|error| fail("move into place")(error.error))?;
    Ok(())
}

// retries, resumes and restarts go to stderr
fn events() -> EventSink {
    Arc::new(|event: &FetchEvent| eprintln!("cloudlease pull: {event}"))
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
    /// `STAGE_SIGNED_QUERY` or `--signed-query-file` holds no signed query
    #[error("bad signed query: {0}")]
    SignedQuery(String),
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
    /// `STAGE_CONNECTIONS` is not a positive number
    #[error("STAGE_CONNECTIONS must be a positive number")]
    Connections,
    /// The private key is not one pull can sign with
    #[error(transparent)]
    Key(#[from] KeyError),
    /// The policy could not be signed
    #[error(transparent)]
    Sign(#[from] SignError),
    /// The run breaks the run rule
    #[error("run {0}")]
    Run(RunNameError),
    /// The output directory is `/`
    #[error("the output directory must not be /")]
    RootOut,
    /// Another pull holds the output directory's lock
    #[error("another cloudlease pull is writing to {0}; wait for it to finish")]
    Busy(String),
    /// A name leads through a symlink in the output, or is not a path pull writes
    #[error("{0}")]
    Tree(String),
    /// `BLAKE3SUMS` does not exist
    #[error("no BLAKE3SUMS for run {0}: it is not sealed yet, or the run name is wrong")]
    NotSealed(RunName),
    /// `BLAKE3SUMS` is not the one the seal printed
    #[error("BLAKE3SUMS does not match STAGE_SUMS_BLAKE3")]
    SumsMismatch,
    /// A manifest is malformed or unsafe
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    /// `ASSEMBLE` is not the one `BLAKE3SUMS` lists
    #[error("ASSEMBLE does not match its hash in BLAKE3SUMS")]
    AssembleMismatch,
    /// A manifest could not be fetched
    #[error("{0}")]
    Fetch(String),
    /// At least one object failed; the message lists each with why
    #[error("{0}")]
    Downloads(String),
    /// A split file names a part `BLAKE3SUMS` does not list
    #[error("{0} lacks {1} in BLAKE3SUMS")]
    Lacks(String, String),
    /// A local file could not be read, written or moved
    #[error("{0}: {1}")]
    Io(String, io::Error),
    /// The HTTP client could not start
    #[error("cannot start the HTTP client: {0}")]
    Transport(String),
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
        matches!(self, Self::Stdout(error) if error.is_broken_pipe())
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::OutDir;

    #[test]
    fn one_trailing_slash_goes_and_root_is_refused() {
        assert_eq!(
            OutDir::parse(OsStr::new("out/")).unwrap().root().to_str(),
            Some("out")
        );
        assert_eq!(
            OutDir::parse(OsStr::new("out//")).unwrap().root().to_str(),
            Some("out/")
        );
        assert!(OutDir::parse(OsStr::new("/")).is_none());
        assert!(OutDir::parse(OsStr::new("//")).is_none());
        assert!(OutDir::parse(OsStr::new("///")).is_none());
        assert!(OutDir::parse(OsStr::new("")).is_none());
    }
}
