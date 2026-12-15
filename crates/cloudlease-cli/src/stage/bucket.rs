//! The staging bucket through blob-beam: the S3 calls `stage` makes, with "not found" told
//! apart from every other failure

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use blob_beam::retry::RetryPolicy;
use blob_beam::sigv4::{AwsCredentials, S3Signer};
use blob_beam::source::{Addressing, S3Auth, S3Endpoint as BeamEndpoint, S3Key};
use blob_beam::transport::ObjectReply;
use blob_beam::upload::{
    BulkUploadOptions, BulkUploadReport, ChecksumMode, ObjectInfo, ObjectMetadata, ObjectTarget,
    Overwrite, S3BucketTarget, S3ObjectTarget, SinglePutMax, StateDir, StreamDigest,
    StreamPartSize, UploadBudget, UploadConfig, UploadEvent, UploadEventSink, UploadOutcome,
    UploadPlan, UploadTarget, Uploader, WriterJob,
};
use blob_beam::{Transport, TransportConfig};
use thiserror::Error;
use tokio::io::AsyncWriteExt;

use super::{MAX_RETRIES, S3Endpoint, SINGLE_PUT_MAX, StageEnv, UploadSettings};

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
        /// The error with its causes
        detail: String,
    },
    /// A task running requests panicked or was cancelled
    #[error("an S3 request task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

/// An object's user metadata, `x-amz-meta-*` with lowercase keys
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Metadata(BTreeMap<String, String>);

impl Metadata {
    /// A field's value, or `""` when it is absent
    pub(super) fn field(&self, name: &str) -> &str {
        self.0.get(name).map_or("", String::as_str)
    }
}

/// The bucket and the one uploader every request of a command shares
#[derive(Clone)]
pub(super) struct Bucket {
    uploader: Uploader,
    target: S3BucketTarget,
    name: String,
}

impl Bucket {
    /// A client on the pinned regional endpoint (or the test override, path-style), signing
    /// with exactly the given credentials, CRC-64/NVME on every upload, journals in
    /// `state_dir`
    pub(super) fn connect(
        stage: &StageEnv,
        credentials: AwsCredentials,
        upload: &UploadSettings,
        state_dir: StateDir,
    ) -> Result<Self, S3Error> {
        let name = stage.bucket.as_str().to_owned();
        let fail = |action: &'static str, error: eyre::Report| S3Error::Request {
            action,
            bucket: name.clone(),
            key: String::new(),
            detail: format!("{error:#}"),
        };
        let (url, addressing) = match &stage.endpoint {
            S3Endpoint::Regional(url) => (url, Addressing::Auto),
            S3Endpoint::Override(url) => (url, Addressing::PathStyle),
        };
        let endpoint = BeamEndpoint::new(Some(url), stage.region.as_str(), addressing)
            .map_err(|error| fail("reach", error))?;
        let signer = S3Signer::new(credentials, stage.region.as_str());
        let target = S3BucketTarget {
            endpoint,
            bucket: name.parse().map_err(|error| fail("name", error))?,
            auth: S3Auth::SigV4(Arc::new(signer)),
        };
        let transport = Transport::new(TransportConfig {
            connections: upload.connections,
            ..TransportConfig::default()
        })
        .map_err(|error| fail("reach", error))?;
        let mut config = UploadConfig::new(state_dir);
        config.budget = UploadBudget::new(upload.memory.get(), upload.part_size)
            .map_err(|error| fail("plan uploads to", error))?;
        config.single_put_max =
            SinglePutMax::new(SINGLE_PUT_MAX).map_err(|error| fail("plan uploads to", error))?;
        // set explicitly: a custom endpoint would otherwise send no checksum at all
        config.checksum = Some(ChecksumMode::Crc64Nvme);
        config.retry = RetryPolicy {
            max_retries: MAX_RETRIES,
            base_delay: stage.retry_delay,
            max_delay: stage.retry_delay.max(Duration::from_secs(10)),
        };
        let uploader = Uploader::with_transport(transport, config, events());
        Ok(Self {
            uploader,
            target,
            name,
        })
    }

    fn error(&self, action: &'static str, key: &str, error: &eyre::Report) -> S3Error {
        S3Error::Request {
            action,
            bucket: self.name.clone(),
            key: key.to_owned(),
            detail: format!("{error:#}"),
        }
    }

    /// The object at `key`
    fn object(&self, key: &str) -> Result<S3ObjectTarget, S3Error> {
        let parsed: S3Key = key
            .parse()
            .map_err(|error| self.error("name", key, &error))?;
        Ok(self.target.object(parsed))
    }

    /// Binds the staging bucket's S3 policy to a write
    pub(super) fn upload_target(
        &self,
        key: &str,
        overwrite: Overwrite,
    ) -> Result<UploadTarget, S3Error> {
        Ok(UploadTarget::s3(self.object(key)?, overwrite))
    }

    /// The object's metadata, or `None` only when S3 answers that it does not exist
    ///
    /// S3 answers a missing key with 403 rather than 404 unless the caller may list the whole
    /// bucket, and `mint`'s credentials may list only their run's prefix. So a 403 counts as
    /// absent only when a listing of the key itself shows no such key; a key that is listed,
    /// or a listing that fails too, leaves the 403 an error
    pub(super) async fn head(&self, key: &str) -> Result<Option<Metadata>, S3Error> {
        let target = ObjectTarget::S3(self.object(key)?);
        let reply = self
            .uploader
            .head(&target)
            .await
            .map_err(|error| self.error("read", key, &error))?;
        let forbidden = match reply {
            ObjectReply::Found(ObjectInfo::S3(info)) => return Ok(Some(Metadata(info.metadata))),
            ObjectReply::Found(ObjectInfo::Gcs(_)) => {
                return Err(self.error(
                    "read",
                    key,
                    &eyre::eyre!("expected S3 metadata, received GCS metadata"),
                ));
            }
            ObjectReply::Missing(_) => return Ok(None),
            ObjectReply::Forbidden(status) => status,
        };
        if self
            .listed_first(key)
            .await
            .is_ok_and(|first| first.as_deref() != Some(key))
        {
            return Ok(None);
        }
        Err(self.error("read", key, &eyre::Report::new(forbidden)))
    }

    // the first key at or after `prefix` that starts with it; a key sorts before every
    // longer key it prefixes, so this is `prefix` itself when that key exists
    async fn listed_first(&self, prefix: &str) -> Result<Option<String>, S3Error> {
        let first = self
            .uploader
            .list_objects(&self.target, prefix, Some(NonZeroUsize::MIN))
            .await
            .map_err(|error| self.error("list", prefix, &error))?;
        Ok(first.into_iter().next().map(|object| object.key))
    }

    /// Every key under `prefix`, in S3's (byte) order
    pub(super) async fn list(&self, prefix: &str) -> Result<Vec<String>, S3Error> {
        let listed = self
            .uploader
            .list_objects(&self.target, prefix, None)
            .await
            .map_err(|error| self.error("list", prefix, &error))?;
        Ok(listed.into_iter().map(|object| object.key).collect())
    }

    pub(super) async fn delete(&self, key: &str) -> Result<(), S3Error> {
        let target = self.object(key)?;
        self.uploader
            .delete_object(&target)
            .await
            .map_err(|error| self.error("delete", key, &error))
    }

    /// Uploads bytes held in memory, as the seal's small manifests are, replacing whatever is
    /// there
    pub(super) async fn put_bytes(
        &self,
        key: &str,
        bytes: &[u8],
        metadata: ObjectMetadata,
    ) -> Result<(), S3Error> {
        let fail = |error: eyre::Report| self.error("write", key, &error);
        let mut writer = self
            .uploader
            .writer(WriterJob {
                target: self.upload_target(key, Overwrite::Always)?,
                metadata,
                digest: StreamDigest::None,
                part_size: StreamPartSize::SizeHint(bytes.len() as u64),
            })
            .map_err(fail)?;
        writer
            .write_all(bytes)
            .await
            .map_err(|error| fail(error.into()))?;
        let report = writer.finish().await.map_err(fail)?;
        if matches!(report.outcome, UploadOutcome::Uploaded { .. }) {
            Ok(())
        } else {
            Err(fail(eyre::eyre!(
                "the upload did not settle: {:?}",
                report.outcome
            )))
        }
    }

    /// Checks `plan` can run before anything is sent: part sizes against the memory budget,
    /// metadata room, and every source still readable
    pub(super) fn check_plan(&self, plan: &UploadPlan) -> Result<(), S3Error> {
        self.uploader
            .prepare_plan(plan)
            .map(|_| ())
            .map_err(|error| self.error("plan the upload to", "", &error))
    }

    /// Uploads every object of `plan` on one scheduler
    pub(super) async fn upload(
        &self,
        plan: &UploadPlan,
        options: BulkUploadOptions,
    ) -> Result<BulkUploadReport, S3Error> {
        self.uploader
            .upload_plan(plan, options)
            .await
            .map_err(|error| self.error("upload to", "", &error))
    }
}

// retries, resumes and restarts go to stderr; the per-object comparisons and progress
// snapshots do not
fn events() -> UploadEventSink {
    Arc::new(|event: &UploadEvent| {
        if !matches!(
            event,
            UploadEvent::Comparing { .. } | UploadEvent::Progress { .. }
        ) {
            eprintln!("cloudlease stage: {event}");
        }
    })
}
