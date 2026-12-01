//! Downloads one object into place once its BLAKE3 hash matches
//!
//! The partial lives in `.pull` under the object's `BLAKE3SUMS` line number, so names that
//! nest or share a prefix never collide mid-download. Bodies stream to disk through a fixed
//! buffer, so memory stays flat however large the object
//!
//! - One stream (`STAGE_RANGE_JOBS=1`, an object no larger than one range, or an origin that
//!   ignores `Range`): resumes the partial with `Range: bytes=<length>-` and hashes as it
//!   writes
//! - Ranges: up to `STAGE_RANGE_JOBS` byte ranges of `STAGE_RANGE_BYTES` at once, each written
//!   at its offset, with finished ranges recorded in a sidecar so a rerun fetches only the
//!   rest; the file is hashed once every range is down
//!
//! A ranged partial has holes, so only its sidecar can read it: with `STAGE_RANGE_JOBS=1` it is
//! dropped and the object fetched as one stream. An origin that stops serving ranges, answers
//! 416 or changes the object's size mid-download gets one fresh start from an empty partial.
//! Every file in `.pull` is opened without following a symlink

use std::error::Error as StdError;
use std::fs::{self, File};
use std::io;
use std::num::{NonZeroU64, NonZeroUsize};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use reqwest::header::{CONTENT_RANGE, RANGE};
use reqwest::{Client, Response, StatusCode};
use thiserror::Error;
use tokio::task::{JoinSet, block_in_place};

use super::manifest::Entry;
use super::ranges::{Layout, Loaded, Progress, RangeKey};
use super::tree::{OutDir, TreeError, TreePath, no_follow};
use crate::hash::{self, PULL_BUFFER};
use crate::output::{self, StdoutError};
use crate::types::RunName;

/// How often a request is tried and how long to wait between tries: curl's `--retry 8
/// --retry-all-errors --retry-delay 2`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retry {
    /// Tries in all, the first included
    pub attempts: u32,
    /// The wait after a failed try
    pub delay: Duration,
}

impl Retry {
    /// Nine tries in all
    pub const ATTEMPTS: u32 = 9;
}

/// A fetch that failed; the others keep going
#[derive(Debug, Error)]
pub enum FetchError {
    /// The destination's path leads through a symlink or a non-directory
    #[error(transparent)]
    Tree(#[from] TreeError),
    /// Every try at the download failed
    #[error("cannot download {name}: {detail}")]
    Download {
        /// The object
        name: String,
        /// The last try's failure
        detail: String,
    },
    /// The object changed size on the origin during a ranged download
    #[error("{0} changed on the origin during the download; rerun to fetch it again")]
    Changed(String),
    /// The bytes downloaded do not have the hash `BLAKE3SUMS` gives
    #[error("{0} does not match its blake3 hash; rerun to fetch it again")]
    Mismatch(String),
    /// A manifest is larger than any sealed run's
    #[error("{name} is larger than the {limit} bytes a manifest may hold")]
    TooLarge {
        /// The manifest
        name: String,
        /// The most bytes it may hold
        limit: u64,
    },
    /// A local file could not be read, written or moved
    #[error("{0}: {1}")]
    Io(String, io::Error),
    /// stdout could not be written
    #[error(transparent)]
    Stdout(#[from] StdoutError),
}

/// Why one download try failed
#[derive(Debug, Error)]
enum DownloadError {
    #[error("{0}")]
    Http(String),
    #[error("the origin answered {0}")]
    Status(StatusCode),
    #[error("the origin sent another range than asked: {0}")]
    BadRange(String),
    #[error("the origin ended a range early")]
    Short,
    #[error("the origin no longer serves the size the download began with")]
    Changed,
    #[error("the origin stopped serving byte ranges")]
    NoRanges,
    #[error("the origin has no such range, so the object is not the size the download began with")]
    Unsatisfiable,
    #[error("more than {0} bytes")]
    TooLarge(u64),
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("a range task failed: {0}")]
    Task(String),
}

impl DownloadError {
    // the partial no longer fits what the origin serves, so retrying a range cannot help and
    // only a fresh start from an empty partial can
    fn starts_over(&self) -> bool {
        matches!(self, Self::Changed | Self::NoRanges | Self::Unsatisfiable)
    }

    // the error and its sources, without the URL, which carries the signature
    fn http(error: reqwest::Error) -> Self {
        let error = error.without_url();
        let mut detail = error.to_string();
        let mut source = error.source();
        while let Some(cause) = source {
            detail.push_str(&format!(": {cause}"));
            source = cause.source();
        }
        Self::Http(detail)
    }
}

/// What downloads every object of one run
#[derive(Debug)]
pub struct Fetcher {
    client: Client,
    run: RunName,
    /// `<origin>/<prefix><run>/`
    base_url: String,
    query: String,
    out: OutDir,
    range_jobs: NonZeroUsize,
    range_bytes: NonZeroU64,
    retry: Retry,
}

/// How a fetch reports itself on stdout
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Announce {
    /// `pulled: <name>` once it lands
    Pulled,
    /// Nothing, as for the run's own `ASSEMBLE`
    Quiet,
}

impl Fetcher {
    /// A fetcher for `run`'s objects under `base_url`, each URL signed with `query`
    #[expect(
        clippy::too_many_arguments,
        reason = "each is one setting the pull parsed"
    )]
    pub fn new(
        client: Client,
        run: RunName,
        base_url: String,
        query: String,
        out: OutDir,
        range_jobs: NonZeroUsize,
        range_bytes: NonZeroU64,
        retry: Retry,
    ) -> Self {
        Self {
            client,
            run,
            base_url,
            query,
            out,
            range_jobs,
            range_bytes,
            retry,
        }
    }

    fn url(&self, name: &str) -> String {
        format!("{}{name}?{}", self.base_url, self.query)
    }

    /// Downloads `name` afresh into `path`, retrying from the start, and returns its hash;
    /// more than `limit` bytes fails at once
    pub async fn download_whole(
        &self,
        name: &str,
        path: &Path,
        limit: u64,
    ) -> Result<blake3::Hash, FetchError> {
        let fail = |error: DownloadError| match error {
            DownloadError::TooLarge(limit) => FetchError::TooLarge {
                name: name.to_owned(),
                limit,
            },
            error => FetchError::Download {
                name: name.to_owned(),
                detail: error.to_string(),
            },
        };
        let url = self.url(name);
        let mut stream = Stream::open(path).map_err(|error| fail(error.into()))?;
        stream.limit = limit;
        let mut attempt = 1;
        loop {
            let tried = async {
                stream.truncate()?;
                let response = self
                    .client
                    .get(&url)
                    .send()
                    .await
                    .map_err(DownloadError::http)?;
                if !response.status().is_success() {
                    return Err(DownloadError::Status(response.status()));
                }
                stream.append(response).await
            };
            match tried.await {
                Ok(()) => return stream.finish().map_err(|error| fail(error.into())),
                Err(error @ DownloadError::TooLarge(_)) => return Err(fail(error)),
                Err(error) if attempt >= self.retry.attempts => return Err(fail(error)),
                Err(_) => {
                    attempt += 1;
                    tokio::time::sleep(self.retry.delay).await;
                }
            }
        }
    }

    /// Fetches `entry` to `dest` unless a file with its hash is already there
    ///
    /// A file there that does not match stays until its replacement checks out
    pub async fn fetch(
        &self,
        entry: &Entry,
        dest: &TreePath,
        announce: Announce,
    ) -> Result<(), FetchError> {
        let name = entry.name.as_str();
        let expected = *entry.hash.hash();
        let dest_path = self.out.make_parent(dest)?;
        if fs::symlink_metadata(&dest_path).is_ok_and(|meta| meta.is_file()) {
            if block_in_place(|| hash_no_follow(&dest_path)).is_ok_and(|hash| hash == expected) {
                return Ok(());
            }
            eprintln!(
                "cloudlease pull: {} does not match its blake3 hash; fetching it again",
                dest_path.display()
            );
        }
        let partial = self.out.state(&format!("{}.partial", entry.line))?;
        let sidecar = self.out.state(&format!("{}.ranges", entry.line))?;
        let key = RangeKey {
            run: self.run.clone(),
            name: entry.name.clone(),
            hash: entry.hash,
        };
        let hash = match self
            .download(&self.url(name), &partial, &sidecar, &key)
            .await
        {
            Ok(hash) => hash,
            Err(DownloadError::Changed) => {
                discard(&partial, &sidecar);
                return Err(FetchError::Changed(name.to_owned()));
            }
            Err(error) => {
                if error.starts_over() {
                    discard(&partial, &sidecar);
                }
                return Err(FetchError::Download {
                    name: name.to_owned(),
                    detail: error.to_string(),
                });
            }
        };
        if hash != expected {
            discard(&partial, &sidecar);
            return Err(FetchError::Mismatch(name.to_owned()));
        }
        // a complete partial without its sidecar resumes as done, should the move fail
        remove_if_present(&sidecar).map_err(|error| {
            FetchError::Io(format!("cannot remove {}", sidecar.display()), error)
        })?;
        fs::rename(&partial, &dest_path).map_err(|error| {
            FetchError::Io(
                format!("cannot move {name} into place at {}", dest_path.display()),
                error,
            )
        })?;
        if announce == Announce::Pulled {
            output::line(&format!("pulled: {name}"))?;
        }
        Ok(())
    }

    async fn download(
        &self,
        url: &str,
        partial: &Path,
        sidecar: &Path,
        key: &RangeKey,
    ) -> Result<blake3::Hash, DownloadError> {
        let result = self.resume(url, partial, sidecar, key).await;
        // one fresh start, so an origin that keeps changing cannot loop the pull forever
        match result {
            Err(error) if error.starts_over() => {
                eprintln!("cloudlease pull: {}: {error}; starting it again", key.name);
                discard_or_fail(partial, sidecar)?;
                self.resume(url, partial, sidecar, key).await
            }
            result => result,
        }
    }

    // resumes the partial: through its sidecar when it has one and ranges are on, else as a
    // contiguous prefix
    async fn resume(
        &self,
        url: &str,
        partial: &Path,
        sidecar: &Path,
        key: &RangeKey,
    ) -> Result<blake3::Hash, DownloadError> {
        match Progress::load(sidecar, partial, key) {
            Loaded::Valid(progress) if self.range_jobs.get() > 1 => {
                return self.ranged(url, partial, sidecar, progress, None).await;
            }
            // one stream would read a ranged partial's holes as data, and a sidecar that does
            // not fit leaves the partial untrusted
            Loaded::Valid(_) | Loaded::Invalid => discard_or_fail(partial, sidecar)?,
            Loaded::Absent => {}
        }
        let mut stream = Stream::open(partial)?;
        let mut attempt = 1;
        loop {
            let before = stream.len;
            match self.single(url, &mut stream).await {
                Ok(Step::Done) => return Ok(block_in_place(|| stream.finish())?),
                Ok(Step::Ranged(layout, response)) => {
                    drop(stream);
                    let progress = Progress::start(key.clone(), layout, partial, sidecar)?;
                    return self
                        .ranged(url, partial, sidecar, progress, Some(response))
                        .await;
                }
                // a range that ended short of the object but moved it on is no failure
                Ok(Step::More) if stream.len > before => continue,
                Ok(Step::More) => {
                    if attempt >= self.retry.attempts {
                        return Err(DownloadError::Short);
                    }
                }
                Err(error) if attempt >= self.retry.attempts => return Err(error),
                Err(_) => {}
            }
            attempt += 1;
            tokio::time::sleep(self.retry.delay).await;
        }
    }

    // one try at one stream, or the first range of a ranged download
    async fn single(&self, url: &str, stream: &mut Stream) -> Result<Step, DownloadError> {
        let len = stream.len;
        let probe = self.range_jobs.get() > 1;
        let mut request = self.client.get(url);
        if probe {
            let last = len.saturating_add(self.range_bytes.get() - 1);
            request = request.header(RANGE, format!("bytes={len}-{last}"));
        } else if len > 0 {
            request = request.header(RANGE, format!("bytes={len}-"));
        }
        let response = request.send().await.map_err(DownloadError::http)?;
        match response.status() {
            StatusCode::PARTIAL_CONTENT => {
                let range = ContentRange::of(&response)?;
                if range.start != len {
                    return Err(DownloadError::BadRange(range.raw));
                }
                if probe
                    && let Some(total) = range.total
                    && range.end + 1 < total
                {
                    let layout = Layout::new(total, len, self.range_bytes);
                    return Ok(Step::Ranged(layout, response));
                }
                stream.append(response).await?;
                Ok(match range.total {
                    Some(total) if stream.len >= total => Step::Done,
                    Some(_) => Step::More,
                    // without a size, a range that ran to its end is all there is
                    None if !probe => Step::Done,
                    None => Step::More,
                })
            }
            // the origin ignored Range and sent the whole object
            status if status.is_success() => {
                stream.truncate()?;
                stream.append(response).await?;
                Ok(Step::Done)
            }
            // nothing past the partial: it already holds the whole object, as curl took it
            StatusCode::RANGE_NOT_SATISFIABLE
                if len > 0 || unsatisfied_total(&response) == Some(0) =>
            {
                Ok(Step::Done)
            }
            status => Err(DownloadError::Status(status)),
        }
    }

    async fn ranged(
        &self,
        url: &str,
        partial: &Path,
        sidecar: &Path,
        progress: Progress,
        first: Option<Response>,
    ) -> Result<blake3::Hash, DownloadError> {
        let layout = progress.layout();
        // made as slots free up, so even the largest layout never queues every range at once
        let mut pending = progress.pending();
        let file = no_follow().write(true).open(partial)?;
        let shared = Arc::new(Ranged {
            client: self.client.clone(),
            url: url.to_owned(),
            file,
            sidecar: sidecar.to_owned(),
            progress: Mutex::new(progress),
            layout,
            retry: self.retry,
        });
        let mut tasks = JoinSet::new();
        let mut first = first;
        let mut failure: Option<DownloadError> = None;
        loop {
            // once a range has failed for good, the rest wait for a rerun
            while failure.is_none() && tasks.len() < self.range_jobs.get() {
                let Some(index) = pending.next() else {
                    break;
                };
                // a fresh layout's first range is the response that revealed the size
                let response = if index == 0 { first.take() } else { None };
                let shared = shared.clone();
                tasks.spawn(async move { shared.range(index, response).await });
            }
            let Some(joined) = tasks.join_next().await else {
                break;
            };
            let error = match joined {
                Ok(Ok(())) => continue,
                Ok(Err(error)) => error,
                Err(error) => DownloadError::Task(error.to_string()),
            };
            // the first failure is kept, unless a later one means the partial must start over
            let replaces = failure
                .as_ref()
                .is_none_or(|kept| error.starts_over() && !kept.starts_over());
            if replaces {
                failure = Some(error);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(block_in_place(|| hash_no_follow(partial))?)
    }
}

/// What one try of a single stream came to
enum Step {
    /// The partial holds the whole object
    Done,
    /// The object is larger than one range: the rest goes ranged, this response first
    Ranged(Layout, Response),
    /// A range arrived but the object goes on
    More,
}

/// A partial written front to back, hashed as it grows
struct Stream {
    file: File,
    len: u64,
    /// The hash of the first `len` bytes, once they have been read or written
    hasher: Option<blake3::Hasher>,
    /// The most bytes the partial may grow to
    limit: u64,
}

impl Stream {
    fn open(path: &Path) -> io::Result<Self> {
        let file = no_follow()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            file,
            len,
            hasher: (len == 0).then(blake3::Hasher::new),
            limit: u64::MAX,
        })
    }

    fn truncate(&mut self) -> io::Result<()> {
        self.file.set_len(0)?;
        self.len = 0;
        self.hasher = Some(blake3::Hasher::new());
        Ok(())
    }

    // hashes the prefix already on disk, once, before anything is appended to it
    fn hash_prefix(&mut self) -> io::Result<&mut blake3::Hasher> {
        if self.hasher.is_none() {
            let mut hasher = blake3::Hasher::new();
            let mut buffer = vec![0; PULL_BUFFER];
            let mut offset = 0;
            while offset < self.len {
                let want = usize::try_from(self.len - offset)
                    .map_or(PULL_BUFFER, |left| left.min(PULL_BUFFER));
                self.file.read_exact_at(&mut buffer[..want], offset)?;
                hasher.update(&buffer[..want]);
                offset += want as u64;
            }
            self.hasher = Some(hasher);
        }
        Ok(self.hasher.get_or_insert_with(blake3::Hasher::new))
    }

    async fn append(&mut self, mut response: Response) -> Result<(), DownloadError> {
        block_in_place(|| self.hash_prefix())?;
        let mut buffer = Vec::with_capacity(PULL_BUFFER);
        loop {
            match response.chunk().await {
                Ok(Some(bytes)) => {
                    buffer.extend_from_slice(&bytes);
                    if buffer.len() >= PULL_BUFFER {
                        block_in_place(|| self.write(&buffer))?;
                        buffer.clear();
                    }
                }
                Ok(None) => {
                    block_in_place(|| self.write(&buffer))?;
                    return Ok(());
                }
                // what did arrive is kept, so the next try resumes after it
                Err(error) => {
                    block_in_place(|| self.write(&buffer))?;
                    return Err(DownloadError::http(error));
                }
            }
        }
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), DownloadError> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self.len.saturating_add(bytes.len() as u64) > self.limit {
            return Err(DownloadError::TooLarge(self.limit));
        }
        self.file.write_all_at(bytes, self.len)?;
        self.hash_prefix()?.update(bytes);
        self.len += bytes.len() as u64;
        Ok(())
    }

    fn finish(mut self) -> io::Result<blake3::Hash> {
        Ok(self.hash_prefix()?.finalize())
    }
}

/// One ranged download, shared by its range tasks
struct Ranged {
    client: Client,
    url: String,
    file: File,
    sidecar: PathBuf,
    progress: Mutex<Progress>,
    layout: Layout,
    retry: Retry,
}

impl Ranged {
    // fetches one range with retries, each resuming after what arrived, then records it
    async fn range(&self, index: u64, mut first: Option<Response>) -> Result<(), DownloadError> {
        let (start, end) = self.layout.range(index);
        let mut written = 0;
        let mut attempt = 1;
        loop {
            let before = written;
            let tried = self.range_try(start, end, &mut written, first.take()).await;
            let error = match tried {
                Ok(()) if start + written >= end => break,
                // a response that ended short of the range but moved it on is no failure
                Ok(()) if written > before => continue,
                Ok(()) => DownloadError::Short,
                Err(error) if error.starts_over() => return Err(error),
                Err(error) => error,
            };
            if attempt >= self.retry.attempts {
                return Err(error);
            }
            attempt += 1;
            tokio::time::sleep(self.retry.delay).await;
        }
        let mut progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        progress.mark(index);
        block_in_place(|| progress.save(&self.sidecar))?;
        Ok(())
    }

    async fn range_try(
        &self,
        start: u64,
        end: u64,
        written: &mut u64,
        first: Option<Response>,
    ) -> Result<(), DownloadError> {
        let from = start + *written;
        let mut response = match first {
            Some(response) => response,
            None => self
                .client
                .get(&self.url)
                .header(RANGE, format!("bytes={from}-{}", end - 1))
                .send()
                .await
                .map_err(DownloadError::http)?,
        };
        match response.status() {
            StatusCode::PARTIAL_CONTENT => {}
            StatusCode::RANGE_NOT_SATISFIABLE => return Err(DownloadError::Unsatisfiable),
            // the whole object from the start, which no range can use
            status if status.is_success() => return Err(DownloadError::NoRanges),
            status => return Err(DownloadError::Status(status)),
        }
        let range = ContentRange::of(&response)?;
        if range
            .total
            .is_some_and(|total| total != self.layout.total())
        {
            return Err(DownloadError::Changed);
        }
        if range.start != from {
            return Err(DownloadError::BadRange(range.raw));
        }
        let mut buffer = Vec::with_capacity(PULL_BUFFER);
        let flush = |buffer: &mut Vec<u8>, written: &mut u64| -> io::Result<()> {
            block_in_place(|| self.file.write_all_at(buffer, start + *written))?;
            *written += buffer.len() as u64;
            buffer.clear();
            Ok(())
        };
        loop {
            match response.chunk().await {
                Ok(Some(bytes)) => {
                    // never past the range, whatever the origin sends
                    let room = end - start - *written - buffer.len() as u64;
                    let take =
                        usize::try_from(room).map_or(bytes.len(), |room| room.min(bytes.len()));
                    buffer.extend_from_slice(&bytes[..take]);
                    if buffer.len() >= PULL_BUFFER {
                        flush(&mut buffer, written)?;
                    }
                }
                Ok(None) => {
                    flush(&mut buffer, written)?;
                    return Ok(());
                }
                Err(error) => {
                    flush(&mut buffer, written)?;
                    return Err(DownloadError::http(error));
                }
            }
        }
    }
}

/// A `Content-Range: bytes <start>-<end>/<total>` header, `total` `*` when unknown
struct ContentRange {
    start: u64,
    end: u64,
    total: Option<u64>,
    raw: String,
}

impl ContentRange {
    fn of(response: &Response) -> Result<Self, DownloadError> {
        let raw = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        Self::parse(&raw).ok_or(DownloadError::BadRange(raw))
    }

    fn parse(raw: &str) -> Option<Self> {
        let (span, total) = raw.strip_prefix("bytes ")?.split_once('/')?;
        let total = match total {
            "*" => None,
            total => Some(total.parse().ok()?),
        };
        let (start, end) = span.split_once('-')?;
        let (start, end): (u64, u64) = (start.parse().ok()?, end.parse().ok()?);
        let fits = start <= end && total.is_none_or(|total| end < total);
        fits.then(|| Self {
            start,
            end,
            total,
            raw: raw.to_owned(),
        })
    }
}

// the size a 416 names, `bytes */<total>`
fn unsatisfied_total(response: &Response) -> Option<u64> {
    response
        .headers()
        .get(CONTENT_RANGE)?
        .to_str()
        .ok()?
        .strip_prefix("bytes */")?
        .parse()
        .ok()
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

// a partial that cannot become the object goes, sidecar and all, so a rerun starts clean
fn discard(partial: &Path, sidecar: &Path) {
    let _ = discard_or_fail(partial, sidecar);
}

// the sidecar goes first, so a kill between the two never leaves it vouching for a new partial
fn discard_or_fail(partial: &Path, sidecar: &Path) -> io::Result<()> {
    remove_if_present(sidecar)?;
    remove_if_present(partial)
}

// hashes a file in the tree without following a symlink planted there since it was checked
fn hash_no_follow(path: &Path) -> io::Result<blake3::Hash> {
    hash::reader(no_follow().read(true).open(path)?)
}

#[cfg(test)]
mod tests {
    use super::ContentRange;

    #[test]
    fn content_ranges_parse_strictly() {
        let range = ContentRange::parse("bytes 100-199/2500").unwrap();
        assert_eq!(
            (range.start, range.end, range.total),
            (100, 199, Some(2500))
        );
        let range = ContentRange::parse("bytes 0-9/*").unwrap();
        assert_eq!(range.total, None);
        for bad in [
            "",
            "bytes */2500",
            "bytes 10-9/20",
            "bytes 0-20/20",
            "items 0-1/2",
            "bytes 0-1",
        ] {
            assert!(ContentRange::parse(bad).is_none(), "{bad:?}");
        }
    }
}
