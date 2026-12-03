//! The staging bucket through the AWS SDK: the few S3 calls `stage` makes, with "not found"
//! told apart from every other failure

use std::collections::HashMap;
use std::error::Error as StdError;
use std::path::{Path, PathBuf};

use aws_config::BehaviorVersion;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::Region;
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::primitives::{ByteStream, Length};
use aws_sdk_s3::types::{ChecksumAlgorithm, CompletedMultipartUpload, CompletedPart};
use thiserror::Error;
use tokio::task::{JoinError, JoinSet};

use super::{MULTIPART_THRESHOLD, S3Endpoint, StageEnv, UploadSettings};

/// An S3 request that failed with anything but "not found": denied, throttled, a server error,
/// or no answer. It is never read as "absent", so a credential or network problem cannot look
/// like an unstaged name
#[derive(Debug, Error)]
pub enum S3Error {
    /// S3 refused or never answered a request
    #[error("cannot {action} s3://{bucket}/{key}: {detail}")]
    Request {
        /// What the request was for
        action: &'static str,
        /// The bucket
        bucket: String,
        /// The key or prefix
        key: String,
        /// The SDK's error with its sources
        detail: String,
    },
    /// A task running requests panicked or was cancelled
    #[error("an S3 request task failed: {0}")]
    Task(#[from] JoinError),
}

/// An object's user metadata, `x-amz-meta-*` with lowercase keys
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Metadata(HashMap<String, String>);

impl Metadata {
    /// A field's value, or `""` when it is absent
    pub(super) fn field(&self, name: &str) -> &str {
        self.0.get(name).map_or("", String::as_str)
    }
}

#[derive(Clone)]
pub(super) struct Bucket {
    client: Client,
    name: String,
}

impl Bucket {
    /// A client on the pinned regional endpoint, with credentials from the default chain
    /// (the env file's `AWS_*` variables on a machine)
    pub(super) async fn connect(stage: &StageEnv) -> Self {
        let shared = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new(stage.region.as_str().to_owned()))
            .load()
            .await;
        let builder = aws_sdk_s3::config::Builder::from(&shared);
        let builder = match &stage.endpoint {
            S3Endpoint::Regional(url) => builder.endpoint_url(url),
            S3Endpoint::Override(url) => builder.endpoint_url(url).force_path_style(true),
        };
        Self {
            client: Client::from_conf(builder.build()),
            name: stage.bucket.as_str().to_owned(),
        }
    }

    fn error(&self, action: &'static str, key: &str, error: impl StdError) -> S3Error {
        S3Error::Request {
            action,
            bucket: self.name.clone(),
            key: key.to_owned(),
            detail: DisplayErrorContext(error).to_string(),
        }
    }

    /// The object's metadata, or `None` only when S3 answers that it does not exist
    ///
    /// S3 answers a missing key with 403 rather than 404 unless the caller may list the whole
    /// bucket, and `mint`'s credentials may list only their run's prefix. So a 403 counts as
    /// absent only when a listing of the key itself shows no such key; a key that is listed,
    /// or a listing that fails too, leaves the 403 an error
    pub(super) async fn head(&self, key: &str) -> Result<Option<Metadata>, S3Error> {
        let error = match self
            .client
            .head_object()
            .bucket(&self.name)
            .key(key)
            .send()
            .await
        {
            Ok(output) => {
                return Ok(Some(Metadata(
                    output.metadata().cloned().unwrap_or_default(),
                )));
            }
            Err(error) if error.as_service_error().is_some_and(|e| e.is_not_found()) => {
                return Ok(None);
            }
            Err(error) => error,
        };
        let forbidden = error
            .raw_response()
            .is_some_and(|response| response.status().as_u16() == 403);
        if forbidden
            && self
                .listed_first(key)
                .await
                .is_ok_and(|first| first.as_deref() != Some(key))
        {
            return Ok(None);
        }
        Err(self.error("read", key, error))
    }

    // the first key at or after `prefix` that starts with it; a key sorts before every
    // longer key it prefixes, so this is `prefix` itself when that key exists
    async fn listed_first(&self, prefix: &str) -> Result<Option<String>, S3Error> {
        let page = self
            .client
            .list_objects_v2()
            .bucket(&self.name)
            .prefix(prefix)
            .max_keys(1)
            .send()
            .await
            .map_err(|error| self.error("list", prefix, error))?;
        Ok(page
            .contents()
            .first()
            .and_then(|object| object.key())
            .map(str::to_owned))
    }

    /// Every key under `prefix`, in S3's (byte) order
    pub(super) async fn list(&self, prefix: &str) -> Result<Vec<String>, S3Error> {
        let mut keys = Vec::new();
        let mut token = None;
        loop {
            let page = self
                .client
                .list_objects_v2()
                .bucket(&self.name)
                .prefix(prefix)
                .set_continuation_token(token)
                .send()
                .await
                .map_err(|error| self.error("list", prefix, error))?;
            keys.extend(
                page.contents()
                    .iter()
                    .filter_map(|object| object.key().map(str::to_owned)),
            );
            match page.next_continuation_token() {
                Some(next) if page.is_truncated() == Some(true) => token = Some(next.to_owned()),
                _ => return Ok(keys),
            }
        }
    }

    pub(super) async fn delete(&self, key: &str) -> Result<(), S3Error> {
        self.client
            .delete_object()
            .bucket(&self.name)
            .key(key)
            .send()
            .await
            .map_err(|error| self.error("delete", key, error))?;
        Ok(())
    }

    /// Uploads bytes held in memory, as the seal's small manifests are
    pub(super) async fn put_bytes(
        &self,
        key: &str,
        bytes: Vec<u8>,
        metadata: HashMap<String, String>,
    ) -> Result<(), S3Error> {
        self.client
            .put_object()
            .bucket(&self.name)
            .key(key)
            .set_metadata(Some(metadata))
            .body(ByteStream::from(bytes))
            .send()
            .await
            .map_err(|error| self.error("write", key, error))?;
        Ok(())
    }

    /// Uploads bytes `[offset, offset + length)` of `path`, streamed from the file so memory
    /// stays flat however large the range: one request under 8 MiB, else a multipart upload
    /// with `concurrency` chunks in flight
    pub(super) async fn put_range(
        &self,
        path: &Path,
        offset: u64,
        length: u64,
        key: &str,
        metadata: HashMap<String, String>,
        upload: UploadSettings,
    ) -> Result<(), S3Error> {
        if length >= MULTIPART_THRESHOLD {
            return self
                .put_multipart(path, offset, length, key, metadata, upload)
                .await;
        }
        let body = if length == 0 {
            ByteStream::from_static(b"")
        } else {
            file_range(path, offset, length)
                .await
                .map_err(|error| self.error("read the file for", key, error))?
        };
        self.client
            .put_object()
            .bucket(&self.name)
            .key(key)
            .set_metadata(Some(metadata))
            .content_length(signed(length))
            .body(body)
            .send()
            .await
            .map_err(|error| self.error("write", key, error))?;
        Ok(())
    }

    async fn put_multipart(
        &self,
        path: &Path,
        offset: u64,
        length: u64,
        key: &str,
        metadata: HashMap<String, String>,
        upload: UploadSettings,
    ) -> Result<(), S3Error> {
        let created = self
            .client
            .create_multipart_upload()
            .bucket(&self.name)
            .key(key)
            .set_metadata(Some(metadata))
            .checksum_algorithm(ChecksumAlgorithm::Crc32)
            .send()
            .await
            .map_err(|error| self.error("start an upload of", key, error))?;
        let Some(upload_id) = created.upload_id().map(str::to_owned) else {
            return Err(S3Error::Request {
                action: "start an upload of",
                bucket: self.name.clone(),
                key: key.to_owned(),
                detail: "S3 returned no upload ID".to_owned(),
            });
        };
        let uploaded = self
            .upload_chunks(path, offset, length, key, &upload_id, upload)
            .await;
        let completed = match uploaded {
            Ok(parts) => self
                .client
                .complete_multipart_upload()
                .bucket(&self.name)
                .key(key)
                .upload_id(&upload_id)
                .multipart_upload(
                    CompletedMultipartUpload::builder()
                        .set_parts(Some(parts))
                        .build(),
                )
                .send()
                .await
                .map(|_| ())
                .map_err(|error| self.error("finish the upload of", key, error)),
            Err(error) => Err(error),
        };
        if completed.is_err() {
            // the lifecycle rule clears an upload this leaves behind
            let _ = self
                .client
                .abort_multipart_upload()
                .bucket(&self.name)
                .key(key)
                .upload_id(&upload_id)
                .send()
                .await;
        }
        completed
    }

    async fn upload_chunks(
        &self,
        path: &Path,
        offset: u64,
        length: u64,
        key: &str,
        upload_id: &str,
        upload: UploadSettings,
    ) -> Result<Vec<CompletedPart>, S3Error> {
        let chunk = upload.chunk_bytes.get();
        let count = length.div_ceil(chunk);
        let mut tasks = JoinSet::new();
        let mut parts = Vec::new();
        let mut next = 0;
        loop {
            while tasks.len() < upload.concurrency.get() && next < count {
                let start = next * chunk;
                let chunk = Chunk {
                    client: self.client.clone(),
                    bucket: self.name.clone(),
                    key: key.to_owned(),
                    upload_id: upload_id.to_owned(),
                    path: path.to_owned(),
                    offset: offset + start,
                    length: chunk.min(length - start),
                    // part numbers start at 1
                    number: i32::try_from(next + 1).unwrap_or(i32::MAX),
                };
                tasks.spawn(chunk.upload());
                next += 1;
            }
            // dropping the set on an error aborts every chunk still in flight
            match tasks.join_next().await {
                None => break,
                Some(Ok(Ok(part))) => parts.push(part),
                Some(Ok(Err(error))) => return Err(self.error("write", key, error)),
                Some(Err(error)) => return Err(error.into()),
            }
        }
        parts.sort_by_key(|part| part.part_number());
        Ok(parts)
    }
}

/// One multipart chunk, owning all it needs to upload on its own task
struct Chunk {
    client: Client,
    bucket: String,
    key: String,
    upload_id: String,
    path: PathBuf,
    offset: u64,
    length: u64,
    number: i32,
}

/// Why a chunk failed, read from the file or from S3
#[derive(Debug, Error)]
#[error("part {number}: {detail}")]
struct ChunkError {
    number: i32,
    detail: String,
}

impl Chunk {
    async fn upload(self) -> Result<CompletedPart, ChunkError> {
        let fail = |detail: String| ChunkError {
            number: self.number,
            detail,
        };
        let body = file_range(&self.path, self.offset, self.length)
            .await
            .map_err(|error| fail(DisplayErrorContext(error).to_string()))?;
        let output = self
            .client
            .upload_part()
            .bucket(&self.bucket)
            .key(&self.key)
            .upload_id(&self.upload_id)
            .part_number(self.number)
            .content_length(signed(self.length))
            .checksum_algorithm(ChecksumAlgorithm::Crc32)
            .body(body)
            .send()
            .await
            .map_err(|error| fail(DisplayErrorContext(error).to_string()))?;
        Ok(CompletedPart::builder()
            .part_number(self.number)
            .set_e_tag(output.e_tag().map(str::to_owned))
            .set_checksum_crc32(output.checksum_crc32().map(str::to_owned))
            .build())
    }
}

// a body that reads the range from the file as it is sent and again on a retry
async fn file_range(
    path: &Path,
    offset: u64,
    length: u64,
) -> Result<ByteStream, aws_sdk_s3::primitives::ByteStreamError> {
    ByteStream::read_from()
        .path(path)
        .offset(offset)
        .length(Length::Exact(length))
        .build()
        .await
}

// S3 sizes are i64; no file has 2^63 bytes
fn signed(length: u64) -> i64 {
    i64::try_from(length).unwrap_or(i64::MAX)
}
