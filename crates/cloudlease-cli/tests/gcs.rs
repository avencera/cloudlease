//! Cloud Storage library contracts for staging and pulling with blob-beam's defaults disabled

use std::fs;
use std::net::SocketAddr;
use std::time::Duration;

use blob_beam::bulk::{BulkOptions, run_bulk};
use blob_beam::checksum::Crc32c;
use blob_beam::gcs::{GcsBucketTarget, GcsSelection};
use blob_beam::gcs_auth::{
    BearerAuth, CredentialKind, CredentialsFile, GcsAuth, GcsCredentialOrigin, GcsTokenProvider,
    TokenEndpoint,
};
use blob_beam::manifest::Manifest;
use blob_beam::source::{BearerToken, GcsObject};
use blob_beam::sync::{SyncFilter, list_objects, plan_sync};
use blob_beam::transport::ObjectReply;
use blob_beam::upload::{
    self, BulkUploadOptions, ContentDigest, GcsWritePolicy, ObjectMetadata, ObjectTarget, StateDir,
    UploadChecksum, UploadConfig, UploadJob, UploadOutcome, UploadPlan, UploadSource, UploadTarget,
    Uploader, WritePrecondition, walk_tree,
};
use blob_beam::{
    Blake3Hex, DownloadJob, ExpectedDigest, FetchConfig, Fetcher, ObjectSource, SourceResolver,
    Transport, TransportConfig, Verification, engine,
};
use eyre::Result;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, Version};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpListener;

// keep assertions on the test task so a failed request cannot disappear into a detached server
async fn local_http(
    reply: impl Fn(Request<Bytes>) -> Response<Full<Bytes>>,
    test: impl AsyncFnOnce(SocketAddr) -> Result<()>,
) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let serve = async {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let service = service_fn(|request: Request<Incoming>| async {
                assert_eq!(request.version(), Version::HTTP_11);
                let (parts, body) = request.into_parts();
                let request = Request::from_parts(parts, body.collect().await?.to_bytes());
                Ok::<_, hyper::Error>(reply(request))
            });
            http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service)
                .await
                .unwrap();
        }
    };
    tokio::select! {
        () = serve => unreachable!(),
        result = tokio::time::timeout(Duration::from_secs(10), test(address)) => result?,
    }
}

#[tokio::test]
async fn credentials_use_only_the_supplied_environment_and_local_token_endpoints() -> Result<()> {
    let reply = |request: Request<Bytes>| {
        let token = match request.uri().path() {
            "/computeMetadata/v1/instance/service-accounts/default/token" => {
                assert_eq!(request.headers()["metadata-flavor"], "Google");
                "machine"
            }
            "/oauth" => {
                assert_eq!(request.method(), "POST");
                assert!(
                    url::form_urlencoded::parse(request.body())
                        .any(|(name, value)| name == "assertion" && value.split('.').count() == 3)
                );
                "service"
            }
            path @ ("/storage/v1/b/bucket/o/denied" | "/storage/v1/b/bucket/o/missing") => {
                assert_eq!(request.method(), "GET");
                assert_eq!(request.headers()["authorization"], "Bearer machine");
                return Response::builder()
                    .status(if path.ends_with("denied") { 403 } else { 404 })
                    .body(Full::default())
                    .unwrap();
            }
            _ => panic!("unexpected token request"),
        };
        let body = json!({"access_token": token, "expires_in": 3600, "token_type": "Bearer"});
        Response::builder()
            .header("Metadata-Flavor", "Google")
            .body(Full::new(body.to_string().into()))
            .unwrap()
    };
    local_http(reply, async |address| {
        let adc =
            GcsAuth::discover(&|key| (key == "GCE_METADATA_HOST").then(|| address.to_string()))?;
        assert!(matches!(
            adc.origin,
            GcsCredentialOrigin::MetadataServerOrUnsigned(_)
        ));
        let GcsAuth::Bearer(source) = adc.auth else {
            panic!("expected metadata credentials")
        };
        let provider = source.provider().await?.unwrap();
        assert_eq!(provider.token().await?.expose(), "machine");

        let dir = tempfile::tempdir()?;
        let transport = Transport::with_gcs_write_emulator(TransportConfig::default(), address, &provider)?;
        let uploader = Uploader::with_transport(
            transport, UploadConfig::new(StateDir::new(dir.path())?), upload::silent()
        );
        let bucket = GcsBucketTarget::new("bucket".parse()?, GcsAuth::Bearer(BearerAuth::Provider(provider)));
        let denied = ObjectTarget::Gcs(bucket.object("denied".parse()?));
        let missing = ObjectTarget::Gcs(bucket.object("missing".parse()?));
        assert!(matches!(uploader.head(&denied).await?, ObjectReply::Forbidden(status) if status.status() == 403));
        assert!(matches!(uploader.head(&missing).await?, ObjectReply::Missing(status) if status.status() == 404));

        let path = dir.path().join("account.json");
        let email = "fixture@example.invalid";
        fs::write(
            &path,
            json!({
                "type": "service_account", "client_email": email,
                "private_key": include_str!("fixtures/signer.pem")
            })
            .to_string(),
        )?;
        let account = GcsAuth::discover(&|key| {
            (key == "GOOGLE_APPLICATION_CREDENTIALS").then(|| path.display().to_string())
        })?;
        assert_eq!(
            account.origin,
            GcsCredentialOrigin::ApplicationCredentialsEnv {
                path: path.clone(),
                kind: CredentialKind::ServiceAccount {
                    client_email: email.into()
                }
            }
        );
        let credentials = CredentialsFile::from_path(&path)?.with_token_endpoint(
            TokenEndpoint::insecure_http(&format!("http://{address}/oauth"))?,
        );
        let service = GcsTokenProvider::from_credentials(credentials)?;
        assert_eq!(service.token().await?.expose(), "service");
        Ok(())
    })
    .await
}

const DATA: &[u8] = b"123456789";
const CRC: &str = "4waSgw==";

fn object_reply(bytes: &'static [u8]) -> Response<Full<Bytes>> {
    Response::builder()
        .header("x-goog-generation", "17")
        .header("x-goog-stored-content-length", DATA.len())
        .header("x-goog-hash", format!("crc32c={CRC}"))
        .body(Full::new(Bytes::from_static(bytes)))
        .unwrap()
}

#[tokio::test]
async fn conditional_writes_report_generation_crc_and_blake3_or_conflict() -> Result<()> {
    let reply = |request: Request<Bytes>| {
        assert_eq!(request.headers()["authorization"], "Bearer fixture");
        if request.uri().path() == "/storage/v1/b/bucket/o/new" {
            assert_eq!(request.method(), "GET");
            let stored = json!({
                "bucket":"bucket", "name":"new", "generation":"17", "size":"9","crc32c":CRC,
                "metadata":{"blake3":blake3::hash(DATA).to_hex().as_str()}
            });
            return Response::new(Full::new(stored.to_string().into()));
        }
        assert_eq!(request.method(), "PUT");
        assert_eq!(request.headers()["x-goog-hash"], format!("crc32c={CRC}"));
        assert_eq!(
            request.headers()["x-goog-meta-blake3"],
            blake3::hash(DATA).to_hex().as_str()
        );
        assert_eq!(request.body().as_ref(), DATA);
        let condition = request.headers().get("x-goog-if-generation-match");
        match request.uri().path() {
            "/bucket/new" | "/bucket/sub/file" => assert_eq!(condition.unwrap(), "0"),
            "/bucket/replace" => assert_eq!(condition.unwrap(), "16"),
            "/bucket/force" => assert!(condition.is_none()),
            "/bucket/stale" => {
                assert_eq!(condition.unwrap(), "15");
                return Response::builder()
                    .status(412)
                    .body(Full::default())
                    .unwrap();
            }
            _ => panic!("unexpected object"),
        }
        object_reply(b"")
    };
    local_http(reply, async |address| {
        let dir = tempfile::tempdir()?;
        let provider = GcsTokenProvider::static_token(BearerToken::parse("fixture")?);
        let transport =
            Transport::with_gcs_write_emulator(TransportConfig::default(), address, &provider)?;
        let uploader = Uploader::with_transport(
            transport,
            UploadConfig::new(StateDir::new(dir.path())?),
            upload::silent(),
        );
        let bucket = GcsBucketTarget::new("bucket".parse()?, GcsAuth::Bearer(BearerAuth::Provider(provider)));
        let root = dir.path().join("tree");
        fs::create_dir_all(root.join("sub"))?;
        let path = root.join("new");
        fs::write(&path, DATA)?;
        fs::write(root.join("sub/file"), DATA)?;
        let job = |source, key: &str, policy| -> Result<UploadJob> {
            Ok(UploadJob {
                source,
                target: UploadTarget::Gcs(bucket.object(key.parse()?), policy),
                metadata: ObjectMetadata::new(),
                digest: ContentDigest::metadata("blake3")?,
            })
        };
        let mut plan = UploadPlan::default();
        for file in walk_tree(&root)? {
            plan.jobs.push(job(
                UploadSource::deferred(&file.path)?,
                &file.rel_path,
                GcsWritePolicy::Write(WritePrecondition::IfAbsent),
            )?);
        }
        let tree = uploader
            .upload_plan(&plan, BulkUploadOptions::default())
            .await?;
        assert_eq!(tree.objects.len(), 2);
        let prepare = |key: &str, policy| {
            uploader.prepare(job(UploadSource::deferred(&path)?, key, policy)?)
        };
        let replace = prepare("replace", GcsWritePolicy::Write(WritePrecondition::IfGenerationMatch("16".parse()?)))?;
        let report = uploader.upload(&replace).await?;
        let force = prepare("force", GcsWritePolicy::Write(WritePrecondition::Unconditional))?;
        let forced = uploader.upload(&force).await?;
        for result in tree.objects.iter().chain([&report, &forced]) {
            assert_eq!(result.checksum, UploadChecksum::Crc32c);
            assert_eq!(result.blake3, Some(Blake3Hex::digest(DATA)));
            let UploadOutcome::GcsUploaded { receipt, .. } = &result.outcome else {
                panic!("{result:?}")
            };
            assert_eq!(receipt.generation().get(), 17);
            assert_eq!(receipt.size(), 9);
            assert_eq!(receipt.crc32c(), Crc32c::of(DATA));
        }
        let repeat = prepare("new", GcsWritePolicy::SkipIfChecksumMatches)?;
        let skipped = uploader.upload(&repeat).await?;
        assert!(matches!(skipped.outcome, UploadOutcome::GcsSkipped { receipt } if receipt.generation().get() == 17));
        assert_eq!(skipped.sent_bytes, 0);
        assert_eq!(skipped.blake3, Some(Blake3Hex::digest(DATA)));

        let stale = prepare("stale", GcsWritePolicy::Write(WritePrecondition::IfGenerationMatch("15".parse()?)))?;
        let conflict = uploader.upload(&stale).await?;
        assert_eq!(conflict.outcome, UploadOutcome::Conflict);
        assert!(!conflict.outcome.holds_source());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn pinned_download_sync_and_manifest_check_the_stored_bytes() -> Result<()> {
    let reply = |request: Request<Bytes>| {
        assert_eq!(request.method(), "GET");
        assert!(!request.headers().contains_key("authorization"));
        match request.uri().to_string().as_str() {
            "/storage/v1/b/bucket/o?prefix=run%2F" => {
                let list = json!({"kind":"storage#objects","items":[{
                    "bucket":"bucket", "name":"run/file", "generation":"17", "size":"9","crc32c":CRC
                }]});
                Response::new(Full::new(list.to_string().into()))
            }
            "/bucket/run/file" => {
                assert_eq!(request.headers()["x-goog-if-generation-match"], "17");
                object_reply(DATA)
            }
            "/bucket/run/file?generation=17" | "/bucket/manifest" => object_reply(DATA),
            "/bucket/bad" => object_reply(b"123456780"),
            _ => panic!("unexpected request {}", request.uri()),
        }
    };
    local_http(reply, async |address| {
        let dir = tempfile::tempdir()?;
        let transport = Transport::with_gcs_emulator(TransportConfig::default(), address)?;
        let fetcher = Fetcher::with_transport(transport, FetchConfig::default(), engine::silent());
        let resolver = SourceResolver::default();
        let ObjectSource::Gcs(object) = "gs://bucket/run/file".parse()? else {
            panic!("expected GCS")
        };
        assert_eq!(
            object,
            GcsObject {
                bucket: "bucket".parse()?,
                object: "run/file".parse()?
            }
        );
        let digest = Blake3Hex::digest(DATA);
        let job = DownloadJob {
            object: resolver.resolve_gcs(&object, GcsSelection::Pinned("17".parse()?))?,
            dest: dir.path().join("pinned"),
            size: Some(9),
            force: false,
            verification: Verification::Digest(ExpectedDigest::Blake3(digest)),
        };
        assert_eq!(fetcher.download(&job).await?.fetched_bytes, 9);
        assert_eq!(fs::read(&job.dest)?, DATA);

        let prefix = "gs://bucket/run/".parse()?;
        let filter = SyncFilter::default();
        let listed = list_objects(&fetcher, &resolver, &prefix, &filter).await?;
        let plan = plan_sync(&resolver, &prefix, listed, &filter)?;
        let sync = run_bulk(&fetcher, plan, dir.path(), BulkOptions::default()).await?;
        assert_eq!(sync.fetched_bytes(), 9);
        assert_eq!(fs::read(dir.path().join("file"))?, DATA);

        let manifest = Manifest::parse(&json!({"version":1,"files":[{
            "source":"gs://bucket/manifest","rel_path":"output","size":9,"blake3":digest.to_string()
        }]}).to_string())?;
        let plan = manifest.plan(&resolver, true)?;
        let report = run_bulk(&fetcher, plan, dir.path(), BulkOptions::default()).await?;
        assert_eq!(report.fetched_bytes(), 9);
        assert_eq!(fs::read(dir.path().join("output"))?, DATA);

        let bad = DownloadJob {
            object: resolver.resolve(&"gs://bucket/bad".parse()?)?,
            verification: Verification::None,
            dest: dir.path().join("bad"),
            ..job
        };
        let error = fetcher.download(&bad).await.unwrap_err();
        assert!(format!("{error:#}").contains("CRC32C"), "{error:#}");
        assert!(!bad.dest.exists());
        Ok(())
    })
    .await
}
