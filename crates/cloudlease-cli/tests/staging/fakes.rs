//! In-process stand-ins for the AWS and CloudFront endpoints `stage` and `pull` talk to, all
//! over one in-memory bucket:
//!
//! - S3, path-style: HeadObject, GetObject, PutObject, ListObjectsV2, DeleteObject and the
//!   multipart calls (ListParts and ListMultipartUploads included), checking and keeping each
//!   object's full-object CRC-64/NVME as S3 does, and refusing any request without the minted
//!   session token as S3 would
//! - STS: GetFederationToken, recording what it was asked
//! - a CloudFront origin that checks the signed query string against the public key and
//!   serves byte ranges, with switches to ignore `Range` and to fail, cut or stall responses
//! - IMDS: tokens and a scripted `spot/instance-action`, where a scripted 302 redirects to a
//!   page that answers 200

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use blob_beam::checksum::Crc64Nvme;
use blob_beam::cloudfront::CloudFrontSigner;
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::header::HeaderValue;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;

pub const BUCKET: &str = "bucket";
pub const TOKEN: &str = "fake-token";
pub const DOMAIN: &str = "d111111abcdef8.cloudfront.net";
pub const KEY_PAIR_ID: &str = "K2JCJMDEHXQW5F";
pub const EXPIRATION: &str = "2026-12-01T06:00:00Z";

/// One stored object
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub body: Vec<u8>,
    pub meta: BTreeMap<String, String>,
    /// The full-object CRC-64/NVME, when the object was written with one; an object an AWS
    /// SDK upload left has none
    pub crc: Option<Crc64Nvme>,
}

/// The CloudFront public key, as PKCS#1 DER
type PublicKey = UnparsedPublicKey<Vec<u8>>;

/// How the origin treats `Range`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OriginMode {
    Ranges,
    /// Always the whole object with 200 and no `Accept-Ranges`, as `python3 -m http.server`
    IgnoreRange,
}

/// What a matching origin request gets instead of its object
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultKind {
    Status(u16),
    /// The headers and this many body bytes, then a broken connection
    Cut(usize),
}

#[derive(Debug, Clone)]
pub struct Fault {
    pub key: String,
    /// Only requests whose range starts here; `None` matches any
    pub offset: Option<u64>,
    pub kind: FaultKind,
    /// How many requests it hits; `None` for all of them
    pub times: Option<usize>,
}

/// One request the origin saw
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginRequest {
    /// A HEAD (a size probe) rather than a GET
    pub head: bool,
    pub key: String,
    pub range: Option<String>,
    pub status: u16,
}

#[derive(Debug, Default)]
struct Upload {
    key: String,
    meta: BTreeMap<String, String>,
    parts: BTreeMap<u32, Vec<u8>>,
    /// Whether CreateMultipartUpload asked for a full-object CRC-64/NVME
    crc: bool,
}

#[derive(Default)]
pub struct State {
    bucket: Mutex<BTreeMap<String, Object>>,
    uploads: Mutex<HashMap<String, Upload>>,
    next_upload: AtomicUsize,
    /// `<METHOD-ish op> <key>` per S3 call, in arrival order
    pub s3_log: Mutex<Vec<String>>,
    pub fail_deletes: AtomicBool,
    /// Keys whose HeadObject answers this status
    pub head_status: Mutex<HashMap<String, u16>>,
    /// HeadObject of a missing key answers 403, as S3 does for a caller that may not list the
    /// whole bucket
    pub head_missing_forbidden: AtomicBool,
    /// ListObjectsV2 answers 403
    pub deny_lists: AtomicBool,
    /// UploadPart never answers once this many parts have been let through, so a test can
    /// kill an upload partway; 0 lets every part through
    pub stall_parts_after: AtomicUsize,
    parts_admitted: AtomicUsize,
    /// Parts stored, across every upload
    pub parts_stored: AtomicUsize,
    part_delay: Mutex<Duration>,
    parts_in_flight: AtomicUsize,
    pub max_parts_in_flight: AtomicUsize,
    /// The form of every STS call
    pub sts_calls: Mutex<Vec<HashMap<String, String>>>,
    pub origin_mode: Mutex<Option<OriginMode>>,
    pub faults: Mutex<Vec<Fault>>,
    pub origin_log: Mutex<Vec<OriginRequest>>,
    /// The statuses `spot/instance-action` answers in turn, then 404
    pub imds_script: Mutex<VecDeque<u16>>,
    pub imds_tokens_issued: AtomicUsize,
    /// The token header of every `spot/instance-action` request
    pub imds_tokens_seen: Mutex<Vec<String>>,
    /// Requests that followed a `spot/instance-action` redirect
    pub imds_redirects_followed: AtomicUsize,
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The fakes, served from their own runtime until dropped
pub struct Fakes {
    runtime: Option<Runtime>,
    pub state: Arc<State>,
    pub s3: String,
    pub sts: String,
    pub origin: String,
    pub imds: String,
}

#[derive(Clone, Copy)]
enum Role {
    S3,
    Sts,
    Origin,
    Imds,
}

impl Fakes {
    pub fn start() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let state = Arc::new(State::default());
        let signer = CloudFrontSigner::from_pem(
            include_str!("../fixtures/signer.pem"),
            KEY_PAIR_ID.parse().unwrap(),
        )
        .unwrap();
        let public = Arc::new(UnparsedPublicKey::new(
            &RSA_PKCS1_2048_8192_SHA256,
            signer.public_key_der().to_vec(),
        ));
        let mut urls = Vec::new();
        for role in [Role::S3, Role::Sts, Role::Origin, Role::Imds] {
            let listener = runtime
                .block_on(TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))))
                .unwrap();
            urls.push(format!("http://{}", listener.local_addr().unwrap()));
            let state = state.clone();
            let public = public.clone();
            runtime.spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    let state = state.clone();
                    let public = public.clone();
                    tokio::spawn(async move {
                        let service = service_fn(move |request| {
                            let state = state.clone();
                            let public = public.clone();
                            async move {
                                Ok::<_, Infallible>(match role {
                                    Role::S3 => s3(&state, request).await,
                                    Role::Sts => sts(&state, request).await,
                                    Role::Origin => origin(&state, &public, request).await,
                                    Role::Imds => imds(&state, request),
                                })
                            }
                        });
                        let _ = http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await;
                    });
                }
            });
        }
        let [s3, sts, origin, imds] = <[String; 4]>::try_from(urls).unwrap();
        Self {
            runtime: Some(runtime),
            state,
            s3,
            sts,
            origin,
            imds: format!("{imds}/latest"),
        }
    }

    pub fn object(&self, key: &str) -> Option<Object> {
        lock(&self.state.bucket).get(key).cloned()
    }

    /// An object's user metadata without the write ID blob-beam tags every write with
    pub fn meta(&self, key: &str) -> Option<BTreeMap<String, String>> {
        let mut meta = self.object(key)?.meta;
        meta.remove("blob-beam-write");
        Some(meta)
    }

    pub fn body(&self, key: &str) -> Option<Vec<u8>> {
        self.object(key).map(|object| object.body)
    }

    pub fn exists(&self, key: &str) -> bool {
        lock(&self.state.bucket).contains_key(key)
    }

    pub fn keys(&self, prefix: &str) -> Vec<String> {
        lock(&self.state.bucket)
            .keys()
            .filter(|key| key.starts_with(prefix))
            .cloned()
            .collect()
    }

    /// Stores an object without a CRC-64/NVME, as an AWS SDK upload with CRC32 parts left it
    pub fn put(&self, key: &str, body: &[u8], meta: &[(&str, &str)]) {
        let meta = meta
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        lock(&self.state.bucket).insert(
            key.to_owned(),
            Object {
                body: body.to_vec(),
                meta,
                crc: None,
            },
        );
    }

    /// Sets one metadata field of a stored object, keeping its body and CRC
    pub fn set_meta(&self, key: &str, name: &str, value: &str) {
        lock(&self.state.bucket)
            .get_mut(key)
            .expect("object to change")
            .meta
            .insert(name.to_owned(), value.to_owned());
    }

    /// Multipart uploads begun and neither completed nor aborted
    pub fn open_uploads(&self) -> usize {
        lock(&self.state.uploads).len()
    }

    /// Copies every object under `from` to the same name under `to`
    pub fn copy_prefix(&self, from: &str, to: &str) {
        let mut bucket = lock(&self.state.bucket);
        let copies: Vec<(String, Object)> = bucket
            .iter()
            .filter_map(|(key, object)| {
                key.strip_prefix(from)
                    .map(|rest| (format!("{to}{rest}"), object.clone()))
            })
            .collect();
        bucket.extend(copies);
    }

    pub fn set_part_delay(&self, delay: Duration) {
        *lock(&self.state.part_delay) = delay;
    }

    pub fn set_origin_mode(&self, mode: OriginMode) {
        *lock(&self.state.origin_mode) = Some(mode);
    }

    pub fn fault(&self, fault: Fault) {
        lock(&self.state.faults).push(fault);
    }

    pub fn s3_log(&self) -> Vec<String> {
        lock(&self.state.s3_log).clone()
    }

    /// The origin's GETs, without the HEADs that probe a size
    pub fn origin_gets(&self) -> Vec<OriginRequest> {
        let mut gets = self.origin_log();
        gets.retain(|request| !request.head);
        gets
    }

    pub fn origin_log(&self) -> Vec<OriginRequest> {
        lock(&self.state.origin_log).clone()
    }

    pub fn clear_logs(&self) {
        lock(&self.state.s3_log).clear();
        lock(&self.state.origin_log).clear();
    }
}

impl Drop for Fakes {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// A response body that can end early or never
pub enum FakeBody {
    Full(Option<Bytes>),
    /// Some bytes, then a pause so hyper flushes them, then a failure that drops the connection
    Cut(Option<Bytes>, Pin<Box<tokio::time::Sleep>>),
}

impl Body for FakeBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        match self.get_mut() {
            Self::Full(bytes) => Poll::Ready(bytes.take().map(|bytes| Ok(Frame::data(bytes)))),
            Self::Cut(bytes, pause) => match bytes.take() {
                Some(bytes) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
                None => pause
                    .as_mut()
                    .poll(context)
                    .map(|()| Some(Err(io::Error::other("cut")))),
            },
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Full(Some(bytes)) => SizeHint::with_exact(bytes.len() as u64),
            Self::Full(None) => SizeHint::with_exact(0),
            Self::Cut(..) => SizeHint::default(),
        }
    }
}

fn respond(status: u16, body: impl Into<Bytes>) -> Response<FakeBody> {
    let mut response = Response::new(FakeBody::Full(Some(body.into())));
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    response
}

fn header(response: &mut Response<FakeBody>, name: &'static str, value: &str) {
    response
        .headers_mut()
        .insert(name, HeaderValue::from_str(value).unwrap());
}

fn s3_error(status: u16, code: &str) -> Response<FakeBody> {
    respond(
        status,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>{code}</Message></Error>"
        ),
    )
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(byte) = raw
                .get(index + 1..index + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out).unwrap()
}

fn query(request: &Request<Incoming>) -> HashMap<String, String> {
    url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// an aws-chunked body: `<hex size>[;ext]\r\n<bytes>\r\n` per chunk, a 0 chunk, then trailers
fn decode_chunked(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = body;
    loop {
        let end = rest.windows(2).position(|pair| pair == b"\r\n").unwrap();
        let line = std::str::from_utf8(&rest[..end]).unwrap();
        let size = usize::from_str_radix(line.split(';').next().unwrap().trim(), 16).unwrap();
        rest = &rest[end + 2..];
        if size == 0 {
            return out;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

async fn read_body(request: Request<Incoming>) -> Vec<u8> {
    let chunked = request
        .headers()
        .get("content-encoding")
        .is_some_and(|value| value.to_str().unwrap_or_default().contains("aws-chunked"))
        || request
            .headers()
            .get("x-amz-content-sha256")
            .is_some_and(|value| value.to_str().unwrap_or_default().starts_with("STREAMING"));
    let bytes = request.into_body().collect().await.unwrap().to_bytes();
    if chunked {
        decode_chunked(&bytes)
    } else {
        bytes.to_vec()
    }
}

fn user_meta(request: &Request<Incoming>) -> BTreeMap<String, String> {
    request
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            let name = name.as_str().strip_prefix("x-amz-meta-")?;
            Some((name.to_owned(), value.to_str().unwrap().to_owned()))
        })
        .collect()
}

async fn s3(state: &State, request: Request<Incoming>) -> Response<FakeBody> {
    let method = request.method().clone();
    let path = percent_decode(request.uri().path());
    let params = query(&request);
    let Some((bucket, key)) = path.trim_start_matches('/').split_once('/').or_else(|| {
        let bucket = path.trim_start_matches('/');
        (!bucket.is_empty()).then_some((bucket, ""))
    }) else {
        return s3_error(400, "InvalidRequest");
    };
    let key = key.to_owned();
    let token = request
        .headers()
        .get("x-amz-security-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if token != TOKEN {
        lock(&state.s3_log).push(format!("DENIED {key}"));
        return if method == Method::HEAD {
            respond(403, "")
        } else {
            s3_error(403, "AccessDenied")
        };
    }
    if bucket != BUCKET {
        return s3_error(404, "NoSuchBucket");
    }
    let op = |name: &str| lock(&state.s3_log).push(format!("{name} {key}"));
    match method {
        Method::HEAD => {
            op("HEAD");
            if let Some(status) = lock(&state.head_status).get(&key) {
                return respond(*status, "");
            }
            let Some(object) = lock(&state.bucket).get(&key).cloned() else {
                let forbidden = state.head_missing_forbidden.load(Ordering::SeqCst);
                return respond(if forbidden { 403 } else { 404 }, "");
            };
            let mut response = respond(200, "");
            *response.body_mut() = FakeBody::Full(None);
            header(
                &mut response,
                "content-length",
                &object.body.len().to_string(),
            );
            header(&mut response, "etag", &etag(&object.body));
            let checksum_mode = request
                .headers()
                .get("x-amz-checksum-mode")
                .is_some_and(|value| value == "ENABLED");
            if let (true, Some(crc)) = (checksum_mode, object.crc) {
                header(&mut response, "x-amz-checksum-crc64nvme", &crc.to_base64());
                header(&mut response, "x-amz-checksum-type", "FULL_OBJECT");
            }
            for (name, value) in &object.meta {
                response.headers_mut().insert(
                    hyper::header::HeaderName::from_bytes(format!("x-amz-meta-{name}").as_bytes())
                        .unwrap(),
                    HeaderValue::from_str(value).unwrap(),
                );
            }
            response
        }
        Method::GET if key.is_empty() && params.contains_key("uploads") => {
            lock(&state.s3_log).push("LISTUPLOADS".to_owned());
            list_uploads(state, &params)
        }
        Method::GET if params.contains_key("uploadId") => {
            op("LISTPARTS");
            list_parts(state, &params["uploadId"])
        }
        Method::GET if key.is_empty() => {
            let prefix = params.get("prefix").cloned().unwrap_or_default();
            lock(&state.s3_log).push(format!("LIST {prefix}"));
            if state.deny_lists.load(Ordering::SeqCst) {
                return s3_error(403, "AccessDenied");
            }
            list(state, &params)
        }
        Method::GET => {
            op("GET");
            match lock(&state.bucket).get(&key) {
                Some(object) => respond(200, object.body.clone()),
                None => s3_error(404, "NoSuchKey"),
            }
        }
        Method::PUT if params.contains_key("uploadId") => {
            let number: u32 = params["partNumber"].parse().unwrap();
            op(&format!("PART{number}"));
            let limit = state.stall_parts_after.load(Ordering::SeqCst);
            if limit > 0 && state.parts_admitted.fetch_add(1, Ordering::SeqCst) >= limit {
                std::future::pending::<()>().await;
            }
            let in_flight = state.parts_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            state
                .max_parts_in_flight
                .fetch_max(in_flight, Ordering::SeqCst);
            let delay = *lock(&state.part_delay);
            let id = params["uploadId"].clone();
            let sent = crc_header(&request);
            let body = read_body(request).await;
            tokio::time::sleep(delay).await;
            state.parts_in_flight.fetch_sub(1, Ordering::SeqCst);
            let crc = Crc64Nvme::of(&body);
            if sent.is_some_and(|sent| sent != crc) {
                return s3_error(400, "BadDigest");
            }
            match lock(&state.uploads).get_mut(&id) {
                Some(upload) => {
                    let mut response = respond(200, "");
                    header(&mut response, "etag", &etag(&body));
                    header(&mut response, "x-amz-checksum-crc64nvme", &crc.to_base64());
                    upload.parts.insert(number, body);
                    state.parts_stored.fetch_add(1, Ordering::SeqCst);
                    response
                }
                None => s3_error(404, "NoSuchUpload"),
            }
        }
        Method::PUT => {
            op("PUT");
            let meta = user_meta(&request);
            let sent = crc_header(&request);
            let body = read_body(request).await;
            let crc = Crc64Nvme::of(&body);
            if sent.is_some_and(|sent| sent != crc) {
                return s3_error(400, "BadDigest");
            }
            let mut response = respond(200, "");
            header(&mut response, "etag", &etag(&body));
            if sent.is_some() {
                header(&mut response, "x-amz-checksum-crc64nvme", &crc.to_base64());
                header(&mut response, "x-amz-checksum-type", "FULL_OBJECT");
            }
            lock(&state.bucket).insert(
                key,
                Object {
                    body,
                    meta,
                    crc: sent,
                },
            );
            response
        }
        Method::POST if params.contains_key("uploads") => {
            op("CREATE");
            let id = format!(
                "upload-{}",
                state.next_upload.fetch_add(1, Ordering::SeqCst)
            );
            let meta = user_meta(&request);
            let crc = request
                .headers()
                .get("x-amz-checksum-algorithm")
                .is_some_and(|value| value == "CRC64NVME");
            lock(&state.uploads).insert(
                id.clone(),
                Upload {
                    key: key.clone(),
                    meta,
                    parts: BTreeMap::new(),
                    crc,
                },
            );
            respond(
                200,
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><InitiateMultipartUploadResult><Bucket>{BUCKET}</Bucket><Key>{}</Key><UploadId>{id}</UploadId></InitiateMultipartUploadResult>",
                    xml_escape(&key)
                ),
            )
        }
        Method::POST if params.contains_key("uploadId") => {
            op("COMPLETE");
            let id = params["uploadId"].clone();
            let sent = crc_header(&request);
            let listed = String::from_utf8(read_body(request).await).unwrap();
            let numbers: Vec<u32> = listed
                .split("<PartNumber>")
                .skip(1)
                .map(|rest| rest.split('<').next().unwrap().parse().unwrap())
                .collect();
            let Some(upload) = lock(&state.uploads).remove(&id) else {
                return s3_error(404, "NoSuchUpload");
            };
            assert_eq!(upload.key, key);
            assert_eq!(
                numbers,
                upload.parts.keys().copied().collect::<Vec<_>>(),
                "complete must list every part in order"
            );
            let body: Vec<u8> = upload.parts.into_values().flatten().collect();
            let crc = Crc64Nvme::of(&body);
            // an upload begun with a full-object CRC must close with it, so a client that
            // drops it on completion fails here rather than passing on the CRC kept below
            match sent {
                Some(sent) if sent != crc => return s3_error(400, "BadDigest"),
                None if upload.crc => return s3_error(400, "InvalidRequest"),
                _ => {}
            }
            let checksum = if upload.crc {
                format!(
                    "<ChecksumCRC64NVME>{}</ChecksumCRC64NVME><ChecksumType>FULL_OBJECT</ChecksumType>",
                    crc.to_base64()
                )
            } else {
                String::new()
            };
            let tag = etag(&body);
            lock(&state.bucket).insert(
                key.clone(),
                Object {
                    body,
                    meta: upload.meta,
                    crc: upload.crc.then_some(crc),
                },
            );
            respond(
                200,
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CompleteMultipartUploadResult><Bucket>{BUCKET}</Bucket><Key>{}</Key><ETag>{}</ETag>{checksum}</CompleteMultipartUploadResult>",
                    xml_escape(&key),
                    xml_escape(&tag)
                ),
            )
        }
        Method::DELETE if params.contains_key("uploadId") => {
            op("ABORT");
            lock(&state.uploads).remove(&params["uploadId"]);
            respond(204, "")
        }
        Method::DELETE => {
            op("DELETE");
            // a machine stopped before it could clear an old shape
            if state.fail_deletes.load(Ordering::SeqCst) {
                return s3_error(403, "AccessDenied");
            }
            lock(&state.bucket).remove(&key);
            respond(204, "")
        }
        _ => s3_error(405, "MethodNotAllowed"),
    }
}

// an ETag that changes with the bytes, as S3's do
fn etag(body: &[u8]) -> String {
    format!("\"{}\"", &blake3::hash(body).to_hex()[..32])
}

fn crc_header(request: &Request<Incoming>) -> Option<Crc64Nvme> {
    let value = request.headers().get("x-amz-checksum-crc64nvme")?;
    Some(Crc64Nvme::from_base64(value.to_str().unwrap()).unwrap())
}

fn list_parts(state: &State, id: &str) -> Response<FakeBody> {
    let uploads = lock(&state.uploads);
    let Some(upload) = uploads.get(id) else {
        return s3_error(404, "NoSuchUpload");
    };
    let parts: String = upload
        .parts
        .iter()
        .map(|(number, body)| {
            format!(
                "<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag><Size>{}</Size><ChecksumCRC64NVME>{}</ChecksumCRC64NVME></Part>",
                xml_escape(&etag(body)),
                body.len(),
                Crc64Nvme::of(body).to_base64()
            )
        })
        .collect();
    respond(
        200,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListPartsResult><Bucket>{BUCKET}</Bucket><Key>{}</Key><UploadId>{id}</UploadId><IsTruncated>false</IsTruncated>{parts}</ListPartsResult>",
            xml_escape(&upload.key)
        ),
    )
}

fn list_uploads(state: &State, params: &HashMap<String, String>) -> Response<FakeBody> {
    let prefix = params.get("prefix").cloned().unwrap_or_default();
    let uploads = lock(&state.uploads);
    let mut listed: Vec<(&String, &Upload)> = uploads
        .iter()
        .filter(|(_, upload)| upload.key.starts_with(&prefix))
        .collect();
    listed.sort_by(|a, b| (&a.1.key, a.0).cmp(&(&b.1.key, b.0)));
    let body: String = listed
        .iter()
        .map(|(id, upload)| {
            format!(
                "<Upload><Key>{}</Key><UploadId>{id}</UploadId><Initiated>2026-12-01T00:00:00.000Z</Initiated></Upload>",
                xml_escape(&upload.key)
            )
        })
        .collect();
    respond(
        200,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListMultipartUploadsResult><Bucket>{BUCKET}</Bucket><IsTruncated>false</IsTruncated>{body}</ListMultipartUploadsResult>"
        ),
    )
}

// three keys a page, or fewer when max-keys asks, so every listing pages
fn list(state: &State, params: &HashMap<String, String>) -> Response<FakeBody> {
    let page_size = params
        .get("max-keys")
        .map_or(3, |max| max.parse::<usize>().unwrap().min(3));
    let prefix = params.get("prefix").cloned().unwrap_or_default();
    let after = params.get("continuation-token").cloned();
    let bucket = lock(&state.bucket);
    let keys: Vec<&String> = bucket
        .keys()
        .filter(|key| key.starts_with(&prefix))
        .filter(|key| {
            after
                .as_ref()
                .is_none_or(|after| key.as_str() > after.as_str())
        })
        .collect();
    let page = &keys[..keys.len().min(page_size)];
    let truncated = keys.len() > page_size;
    let contents: String = page
        .iter()
        .map(|key| {
            format!(
                "<Contents><Key>{}</Key><Size>{}</Size><StorageClass>STANDARD</StorageClass></Contents>",
                xml_escape(key),
                bucket[*key].body.len()
            )
        })
        .collect();
    let next = if truncated {
        format!(
            "<NextContinuationToken>{}</NextContinuationToken>",
            xml_escape(page[page_size - 1])
        )
    } else {
        String::new()
    };
    respond(
        200,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>{BUCKET}</Name><Prefix>{}</Prefix><KeyCount>{}</KeyCount><MaxKeys>{page_size}</MaxKeys><IsTruncated>{truncated}</IsTruncated>{next}{contents}</ListBucketResult>",
            xml_escape(&prefix),
            page.len()
        ),
    )
}

async fn sts(state: &State, request: Request<Incoming>) -> Response<FakeBody> {
    let authorized = request.headers().contains_key("authorization");
    let body = request.into_body().collect().await.unwrap().to_bytes();
    let form: HashMap<String, String> = url::form_urlencoded::parse(&body).into_owned().collect();
    lock(&state.sts_calls).push(form.clone());
    if !authorized || form.get("Action").map(String::as_str) != Some("GetFederationToken") {
        return s3_error(403, "AccessDenied");
    }
    respond(
        200,
        format!(
            "<GetFederationTokenResponse xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\"><GetFederationTokenResult><Credentials><SessionToken>{TOKEN}</SessionToken><SecretAccessKey>fake-secret</SecretAccessKey><Expiration>{EXPIRATION}</Expiration><AccessKeyId>ASIAFAKE</AccessKeyId></Credentials><FederatedUser><FederatedUserId>123456789012:{name}</FederatedUserId><Arn>arn:aws:sts::123456789012:federated-user/{name}</Arn></FederatedUser><PackedPolicySize>6</PackedPolicySize></GetFederationTokenResult><ResponseMetadata><RequestId>fake</RequestId></ResponseMetadata></GetFederationTokenResponse>",
            name = form.get("Name").cloned().unwrap_or_default()
        ),
    )
}

fn cloudfront_decode(text: &str) -> Option<Vec<u8>> {
    let standard: String = text
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '=',
            '~' => '/',
            other => other,
        })
        .collect();
    STANDARD.decode(standard).ok()
}

// whether the query opens `key`, as CloudFront would check it
fn signed(public: &PublicKey, key: &str, params: &HashMap<String, String>) -> bool {
    if params.get("Key-Pair-Id").map(String::as_str) != Some(KEY_PAIR_ID)
        || params.get("Hash-Algorithm").map(String::as_str) != Some("SHA256")
    {
        return false;
    }
    let (Some(policy), Some(signature)) = (
        params.get("Policy").and_then(|p| cloudfront_decode(p)),
        params.get("Signature").and_then(|s| cloudfront_decode(s)),
    ) else {
        return false;
    };
    if public.verify(&policy, &signature).is_err() {
        return false;
    }
    let policy: serde_json::Value = serde_json::from_slice(&policy).unwrap();
    let statement = &policy["Statement"][0];
    let resource = statement["Resource"].as_str().unwrap();
    let expires = statement["Condition"]["DateLessThan"]["AWS:EpochTime"]
        .as_u64()
        .unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let url = format!("https://{DOMAIN}/{key}");
    resource
        .strip_suffix('*')
        .is_some_and(|prefix| url.starts_with(prefix))
        && expires > now
}

fn requested_range(range: Option<&str>, len: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = range?.strip_prefix("bytes=")?;
    let (start, end) = spec.split_once('-')?;
    let start: u64 = start.parse().ok()?;
    if start >= len {
        return Some(Err(()));
    }
    let end = match end {
        "" => len - 1,
        end => end.parse::<u64>().ok()?.min(len - 1),
    };
    Some(Ok((start, end)))
}

async fn origin(
    state: &State,
    public: &PublicKey,
    request: Request<Incoming>,
) -> Response<FakeBody> {
    let key = percent_decode(request.uri().path().trim_start_matches('/'));
    let range = request
        .headers()
        .get("range")
        .map(|value| value.to_str().unwrap().to_owned());
    let params = query(&request);
    let is_head = request.method() == Method::HEAD;
    let log = |status: u16| {
        lock(&state.origin_log).push(OriginRequest {
            head: is_head,
            key: key.clone(),
            range: range.clone(),
            status,
        });
    };
    if !signed(public, &key, &params) {
        log(403);
        return respond(403, "AccessDenied");
    }
    let Some(object) = lock(&state.bucket).get(&key).cloned() else {
        log(404);
        return respond(404, "NoSuchKey");
    };
    let len = object.body.len() as u64;
    let mode = lock(&state.origin_mode).unwrap_or(OriginMode::Ranges);
    let span = match mode {
        OriginMode::Ranges => requested_range(range.as_deref(), len),
        OriginMode::IgnoreRange => None,
    };
    let start = match span {
        Some(Ok((start, _))) => start,
        _ => 0,
    };
    let fault = {
        let mut faults = lock(&state.faults);
        let hit = faults.iter_mut().find(|fault| {
            !is_head
                && fault.key == key
                && fault.offset.is_none_or(|offset| offset == start)
                && fault.times != Some(0)
        });
        hit.map(|fault| {
            if let Some(times) = &mut fault.times {
                *times -= 1;
            }
            fault.kind
        })
    };
    if let Some(FaultKind::Status(status)) = fault {
        log(status);
        return respond(status, "injected");
    }
    let (status, body) = match span {
        Some(Err(())) => {
            log(416);
            let mut response = respond(416, "");
            header(&mut response, "content-range", &format!("bytes */{len}"));
            return response;
        }
        Some(Ok((start, end))) => (206, object.body[start as usize..=end as usize].to_vec()),
        None => (200, object.body),
    };
    log(status);
    let declared = body.len();
    let mut response = respond(status, body.clone());
    if status == 206 {
        header(
            &mut response,
            "content-range",
            &format!("bytes {start}-{}/{len}", start + declared as u64 - 1),
        );
    }
    if mode == OriginMode::Ranges {
        header(&mut response, "accept-ranges", "bytes");
    }
    if let Some(FaultKind::Cut(sent)) = fault {
        header(&mut response, "content-length", &declared.to_string());
        *response.body_mut() = FakeBody::Cut(
            Some(Bytes::from(body[..sent.min(declared)].to_vec())),
            Box::pin(tokio::time::sleep(Duration::from_millis(50))),
        );
    }
    response
}

fn imds(state: &State, request: Request<Incoming>) -> Response<FakeBody> {
    match (request.method(), request.uri().path()) {
        (&Method::PUT, "/latest/api/token") => {
            if !request
                .headers()
                .contains_key("x-aws-ec2-metadata-token-ttl-seconds")
            {
                return respond(400, "");
            }
            let issued = state.imds_tokens_issued.fetch_add(1, Ordering::SeqCst) + 1;
            respond(200, format!("token-{issued}"))
        }
        (&Method::GET, "/latest/meta-data/spot/instance-action") => {
            let token = request
                .headers()
                .get("x-aws-ec2-metadata-token")
                .map(|value| value.to_str().unwrap().to_owned())
                .unwrap_or_default();
            lock(&state.imds_tokens_seen).push(token);
            let status = lock(&state.imds_script).pop_front().unwrap_or(404);
            if status == 302 {
                let mut response = respond(302, "");
                header(&mut response, "location", "/latest/redirected");
                return response;
            }
            respond(
                status,
                if status == 200 {
                    r#"{"action":"terminate","time":"2026-12-01T06:00:00Z"}"#
                } else {
                    ""
                },
            )
        }
        (&Method::GET, "/latest/redirected") => {
            state.imds_redirects_followed.fetch_add(1, Ordering::SeqCst);
            respond(200, "")
        }
        _ => respond(404, ""),
    }
}
