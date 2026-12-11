//! A narrow Compute Engine v1 REST client pinned to one project and one service account
//!
//! It follows the shared [`rest`](crate::rest) rules, with two differences:
//!
//! - `instances.insert` carries a `requestId`, which Compute Engine uses to return the
//!   first request's operation for a repeat within an hour, so an insert is retried like a
//!   read rather than never replayed.
//! - Every request carries a bearer token from the [JWT grant](super::auth). When the API
//!   answers 401, the token is dropped and the request is sent once more with a new one.
//!
//! Every URL is built under `compute/v1/projects/{project}/` from validated path segments,
//! so no call can reach another project.

use std::{collections::BTreeMap, time::Duration};

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use url::{Url, form_urlencoded};

use super::{
    auth::{
        DEFAULT_TOKEN_ENDPOINT, GcpProjectId, GcpServiceAccountEmail, GcpServiceAccountKey,
        parse_token_endpoint,
    },
    spec::{GcpInstanceName, GcpOperationName, GcpRequestId, GcpZone},
};
use crate::{
    error::{ProviderError, ProviderErrorCode, ProviderResult},
    http::{HttpMethod, HttpRequest, HttpResponse, HttpTransport, Runtime},
    phoenixnap::auth::{TokenCache, TokenResponse},
    rest::{
        RetryPolicy, classify_status, normalize_base_url, parse_retry_after, request_timeout,
        transport_error, url_within,
    },
};

const DEFAULT_BASE_URL: &str = "https://compute.googleapis.com/";
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
// a token is replaced this long before it expires, so one fetched just before a slow
// request does not expire in flight
const DEFAULT_TOKEN_MARGIN: Duration = Duration::from_secs(5 * 60);
const MAX_PAGE_COUNT: u32 = 100;
const PAGE_SIZE: &str = "500";

/// Error codes Compute Engine reports when a zone has no capacity for the request
const STOCKOUT_CODES: [&str; 4] = [
    "ZONE_RESOURCE_POOL_EXHAUSTED",
    "ZONE_RESOURCE_POOL_EXHAUSTED_WITH_DETAILS",
    "RESOURCE_POOL_EXHAUSTED",
    "STOCKOUT",
];

/// Error codes for an account quota, which another zone does not lift
const QUOTA_CODES: [&str; 1] = ["QUOTA_EXCEEDED"];

/// Error codes for the API's own rate limit, which a later retry passes
const RATE_LIMIT_CODES: [&str; 2] = ["RATE_LIMIT_EXCEEDED", "USER_RATE_LIMIT_EXCEEDED"];

/// Client settings, pinned to one project and, optionally, one service account
///
/// Construction refuses a key from another project or, when one is expected, another
/// account, so an ambient or mistaken key can never act on the wrong project.
#[derive(Clone, Debug)]
pub struct GcpClientOptions {
    key: GcpServiceAccountKey,
    project: GcpProjectId,
    base_url: Url,
    token_endpoint: Url,
    request_timeout: Duration,
    token_margin: Duration,
    retry: RetryPolicy,
}

impl GcpClientOptions {
    /// Creates settings for the public Compute Engine API in `project`
    ///
    /// Refuses a key whose `project_id` is not `project`, or whose `client_email` is not
    /// `expected_service_account` when one is given.
    pub fn new(
        key: GcpServiceAccountKey,
        project: GcpProjectId,
        expected_service_account: Option<&GcpServiceAccountEmail>,
    ) -> ProviderResult<Self> {
        if key.project_id() != &project {
            return Err(ProviderError::validation(format!(
                "the GCP service account key belongs to project {}, not the pinned project {}",
                key.project_id().as_str(),
                project.as_str()
            )));
        }
        if let Some(expected) = expected_service_account
            && key.client_email() != expected
        {
            return Err(ProviderError::validation(format!(
                "the GCP service account key is for {}, not the pinned account {}",
                key.client_email().as_str(),
                expected.as_str()
            )));
        }
        let invalid = |_| ProviderError::validation("a default GCP URL is invalid");

        Ok(Self {
            key,
            project,
            base_url: Url::parse(DEFAULT_BASE_URL).map_err(invalid)?,
            token_endpoint: parse_token_endpoint(DEFAULT_TOKEN_ENDPOINT)?,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            token_margin: DEFAULT_TOKEN_MARGIN,
            retry: RetryPolicy::default(),
        })
    }

    /// Replaces the Compute Engine base URL, such as a fake API in tests
    pub fn with_base_url(mut self, base_url: Url) -> ProviderResult<Self> {
        self.base_url = normalize_base_url(base_url)?;
        Ok(self)
    }

    /// Replaces the OAuth2 token endpoint, such as a fake one in tests
    ///
    /// The assertion's audience is this endpoint, so Google refuses an assertion sent to
    /// any other.
    pub fn with_token_endpoint(mut self, endpoint: &str) -> ProviderResult<Self> {
        self.token_endpoint = parse_token_endpoint(endpoint)?;
        Ok(self)
    }

    /// Replaces the per-attempt timeout
    pub fn with_request_timeout(mut self, timeout: Duration) -> ProviderResult<Self> {
        self.request_timeout = request_timeout(timeout)?;
        Ok(self)
    }

    /// Replaces the retry policy for every request
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> ProviderResult<Self> {
        self.retry = retry.validate()?;
        Ok(self)
    }

    /// Returns the pinned project
    #[must_use]
    pub const fn project(&self) -> &GcpProjectId {
        &self.project
    }

    /// Returns the pinned service account
    #[must_use]
    pub const fn service_account_email(&self) -> &GcpServiceAccountEmail {
        self.key.client_email()
    }
}

/// A Compute Engine zone operation as the API returns it
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WireOperation {
    /// The operation name, such as `operation-1765000000000-5f9a`
    pub name: String,
    /// `PENDING`, `RUNNING` or `DONE`
    pub status: String,
    /// The errors of a failed operation
    #[serde(default)]
    pub error: Option<WireOperationErrors>,
    /// The HTTP status a failed operation maps to
    #[serde(default)]
    pub http_error_status_code: Option<u16>,
}

impl WireOperation {
    /// Reports whether the operation has finished, successfully or not
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.status == "DONE"
    }

    /// Returns the operation's failure, classified like an HTTP error
    #[must_use]
    pub fn failure(&self, operation: &str) -> Option<ProviderError> {
        let errors = self.error.as_ref()?;
        let codes: Vec<&str> = errors
            .errors
            .iter()
            .map(|error| error.code.as_str())
            .collect();
        let detail = errors
            .errors
            .iter()
            .map(|error| match error.message.as_deref() {
                Some(message) => format!("{}: {}", safe_code(&error.code), safe_message(message)),
                None => safe_code(&error.code),
            })
            .collect::<Vec<_>>()
            .join("; ");

        Some(classify(
            self.http_error_status_code,
            &codes,
            format!("{operation} failed: {detail}"),
        ))
    }
}

/// The errors of a failed operation
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct WireOperationErrors {
    /// Each error
    #[serde(default)]
    pub errors: Vec<WireOperationError>,
}

/// One error of a failed operation
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct WireOperationError {
    /// The error code, such as `ZONE_RESOURCE_POOL_EXHAUSTED` or `QUOTA_EXCEEDED`
    pub code: String,
    /// The explanation
    #[serde(default)]
    pub message: Option<String>,
}

/// An instance's scheduling as the API returns it
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WireScheduling {
    /// `SPOT`, `STANDARD` or `FLEX_START`
    #[serde(default)]
    pub provisioning_model: Option<String>,
}

/// A Compute Engine instance as the API returns it
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WireInstance {
    /// The instance name
    pub name: String,
    /// The zone URL, such as `.../zones/us-central1-a`
    pub zone: String,
    /// The status, such as `PROVISIONING`, `RUNNING` or `TERMINATED`
    pub status: String,
    /// The machine type URL, such as `.../machineTypes/g2-standard-4`
    #[serde(default)]
    pub machine_type: String,
    /// The labels
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// The scheduling options
    #[serde(default)]
    pub scheduling: WireScheduling,
}

impl WireInstance {
    /// Returns the last path segment of the zone URL
    #[must_use]
    pub fn zone_name(&self) -> &str {
        last_segment(&self.zone)
    }

    /// Returns the last path segment of the machine type URL
    #[must_use]
    pub fn machine_type_name(&self) -> &str {
        last_segment(&self.machine_type)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AggregatedPage {
    #[serde(default)]
    items: BTreeMap<String, ScopedInstances>,
    #[serde(default)]
    next_page_token: Option<String>,
    #[serde(default)]
    unreachables: Vec<String>,
    #[serde(default)]
    warning: Option<ScopeWarning>,
}

#[derive(Deserialize)]
struct ScopedInstances {
    #[serde(default)]
    instances: Vec<WireInstance>,
    #[serde(default)]
    warning: Option<ScopeWarning>,
}

#[derive(Deserialize)]
struct ScopeWarning {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: Option<String>,
}

/// A Compute Engine client for one pinned project
pub struct GcpClient<T, R> {
    options: GcpClientOptions,
    transport: T,
    runtime: R,
    token: TokenCache,
}

impl<T: HttpTransport, R: Runtime> GcpClient<T, R> {
    /// Creates a client over a transport and runtime
    pub fn new(options: GcpClientOptions, transport: T, runtime: R) -> Self {
        Self {
            options,
            transport,
            runtime,
            token: TokenCache::default(),
        }
    }

    /// Returns the runtime the client reads time and sleeps with
    pub const fn runtime(&self) -> &R {
        &self.runtime
    }

    /// Returns the pinned project
    #[must_use]
    pub const fn project(&self) -> &GcpProjectId {
        self.options.project()
    }

    /// Returns the pinned service account
    #[must_use]
    pub const fn service_account_email(&self) -> &GcpServiceAccountEmail {
        self.options.service_account_email()
    }

    /// Inserts an instance in `zone` and returns its operation
    ///
    /// A retry repeats `request_id`, so Compute Engine returns the first attempt's operation
    /// rather than creating a second instance. No attempt starts at or after `deadline`.
    pub async fn insert_instance(
        &self,
        zone: &GcpZone,
        request_id: &GcpRequestId,
        body: &Value,
        deadline: Option<u64>,
    ) -> ProviderResult<WireOperation> {
        let mut url = self.url_for(&format!("zones/{}/instances", zone.as_str()))?;
        url.query_pairs_mut()
            .append_pair("requestId", request_id.as_str());
        let body = serde_json::to_vec(body)
            .map_err(|_| ProviderError::validation("the instance body could not be encoded"))?;

        self.json(
            url,
            "insert instance",
            HttpMethod::Post,
            Some(body),
            deadline,
        )
        .await
    }

    /// Reads one zone operation
    pub async fn get_operation(
        &self,
        zone: &GcpZone,
        name: &GcpOperationName,
        deadline: Option<u64>,
    ) -> ProviderResult<WireOperation> {
        let url = self.url_for(&format!(
            "zones/{}/operations/{}",
            zone.as_str(),
            name.as_str()
        ))?;

        self.json(url, "read operation", HttpMethod::Get, None, deadline)
            .await
    }

    /// Reads one instance, or `None` when it does not exist
    pub async fn get_instance(
        &self,
        zone: &GcpZone,
        name: &GcpInstanceName,
        deadline: Option<u64>,
    ) -> ProviderResult<Option<WireInstance>> {
        let url = self.instance_url(zone, name)?;
        match self
            .json(url, "read instance", HttpMethod::Get, None, deadline)
            .await
        {
            Ok(instance) => Ok(Some(instance)),
            Err(error) if error.code == ProviderErrorCode::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Requests deletion of an instance, treating an absent one as success
    pub async fn delete_instance(
        &self,
        zone: &GcpZone,
        name: &GcpInstanceName,
    ) -> ProviderResult<()> {
        let url = self.instance_url(zone, name)?;
        match self
            .request(url, "delete instance", HttpMethod::Delete, None, None)
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if error.code == ProviderErrorCode::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Lists every instance in the project across all zones and pages
    ///
    /// A page that names an unreachable zone fails the whole list, so a caller never takes
    /// a partial view for a complete one.
    pub async fn list_all_instances(&self) -> ProviderResult<Vec<WireInstance>> {
        let operation = "list instances";
        let first = self.url_for("aggregated/instances")?;
        let mut instances = Vec::new();
        let mut page_token: Option<String> = None;

        for _ in 0..MAX_PAGE_COUNT {
            let mut url = first.clone();
            {
                let mut query = url.query_pairs_mut();
                query
                    .append_pair("maxResults", PAGE_SIZE)
                    .append_pair("returnPartialSuccess", "true");
                if let Some(token) = &page_token {
                    query.append_pair("pageToken", token);
                }
            }
            let page: AggregatedPage = self
                .json(url, operation, HttpMethod::Get, None, None)
                .await?;
            if !page.unreachables.is_empty() {
                return Err(ProviderError::new(
                    ProviderErrorCode::ServerError,
                    true,
                    format!(
                        "{operation} could not reach {}, so the list is incomplete",
                        page.unreachables
                            .iter()
                            .map(|scope| safe_message(scope))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                ));
            }
            if let Some(warning) = page
                .warning
                .as_ref()
                .filter(|warning| is_partial_warning(&warning.code))
            {
                let detail = warning.message.as_deref().map_or_else(
                    || safe_code(&warning.code),
                    |message| format!("{}: {}", safe_code(&warning.code), safe_message(message)),
                );
                return Err(ProviderError::new(
                    ProviderErrorCode::ServerError,
                    true,
                    format!("{operation} returned a partial list ({detail})"),
                ));
            }
            for (scope, scoped) in page.items {
                if scoped
                    .warning
                    .as_ref()
                    .is_some_and(|warning| is_partial_warning(&warning.code))
                {
                    return Err(ProviderError::new(
                        ProviderErrorCode::ServerError,
                        true,
                        format!(
                            "{operation} could not reach {}, so the list is incomplete",
                            safe_message(&scope)
                        ),
                    ));
                }
                instances.extend(scoped.instances);
            }

            match page.next_page_token.filter(|token| !token.is_empty()) {
                Some(token) => page_token = Some(token),
                None => return Ok(instances),
            }
        }

        Err(ProviderError::invalid_response(format!(
            "{operation} returned too many pages"
        )))
    }

    fn instance_url(&self, zone: &GcpZone, name: &GcpInstanceName) -> ProviderResult<Url> {
        self.url_for(&format!(
            "zones/{}/instances/{}",
            zone.as_str(),
            name.as_str()
        ))
    }

    async fn json<Item: DeserializeOwned>(
        &self,
        url: Url,
        operation: &str,
        method: HttpMethod,
        body: Option<Vec<u8>>,
        deadline: Option<u64>,
    ) -> ProviderResult<Item> {
        let response = self.request(url, operation, method, body, deadline).await?;

        serde_json::from_slice(&response.body).map_err(|error| {
            ProviderError::invalid_response(format!(
                "{operation} returned an invalid body: {error}"
            ))
        })
    }

    async fn request(
        &self,
        url: Url,
        operation: &str,
        method: HttpMethod,
        body: Option<Vec<u8>>,
        deadline: Option<u64>,
    ) -> ProviderResult<HttpResponse> {
        let attempts = self.options.retry.max_attempts;
        let mut last_error: Option<ProviderError> = None;
        let mut resent_after_401 = false;
        let mut attempt = 0;
        while attempt < attempts {
            attempt += 1;
            if let Some(error) = &last_error {
                let delay = self
                    .options
                    .retry
                    .delay(attempt - 1, error, self.runtime.random_u64());
                if self.remaining(deadline).is_some_and(|left| delay >= left) {
                    return Err(error.clone());
                }
                self.runtime.sleep(delay).await;
            }

            let token = self.bearer(deadline).await?;
            let timeout = self.attempt_timeout(deadline, operation)?;
            let request = HttpRequest {
                method,
                url: url.clone(),
                headers: self.headers(&token, body.is_some()),
                body: body.clone(),
                timeout,
            };
            let result = match self.transport.send(request).await {
                Ok(response) => self.check(response, operation),
                Err(error) => Err(transport_error(&error, operation)),
            };

            match result {
                Ok(response) => return Ok(response),
                Err(error) if error.status == Some(401) && !resent_after_401 => {
                    // the token expired or was revoked early; a resend with a new token
                    // does not use up a retry
                    self.token.clear();
                    resent_after_401 = true;
                    attempt -= 1;
                    last_error = None;
                }
                Err(error) if error.retryable && attempt < attempts => last_error = Some(error),
                Err(error) => return Err(error),
            }
        }

        Err(last_error.unwrap_or_else(|| {
            ProviderError::new(
                ProviderErrorCode::Network,
                true,
                format!("{operation} exceeded its retry limit"),
            )
        }))
    }

    async fn bearer(&self, deadline: Option<u64>) -> ProviderResult<String> {
        if let Some(token) = self.token.current(self.runtime.now_millis()) {
            return Ok(token);
        }

        let issued = self.runtime.now_millis();
        let response = self.fetch_token(issued, deadline).await?;
        let value = response.access_token.clone();
        self.token
            .store(response, issued, self.options.token_margin);

        Ok(value)
    }

    async fn fetch_token(
        &self,
        issued_millis: u64,
        deadline: Option<u64>,
    ) -> ProviderResult<TokenResponse> {
        let operation = "fetch GCP token";
        let assertion = self
            .options
            .key
            .assertion(&self.options.token_endpoint, issued_millis / 1_000)?;
        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer")
            .append_pair("assertion", &assertion)
            .finish()
            .into_bytes();

        let mut last_error: Option<ProviderError> = None;
        for attempt in 1..=self.options.retry.max_attempts {
            if let Some(error) = &last_error {
                let delay = self
                    .options
                    .retry
                    .delay(attempt - 1, error, self.runtime.random_u64());
                if self.remaining(deadline).is_some_and(|left| delay >= left) {
                    return Err(error.clone());
                }
                self.runtime.sleep(delay).await;
            }

            let request = HttpRequest {
                method: HttpMethod::Post,
                url: self.options.token_endpoint.clone(),
                headers: vec![
                    ("accept".to_owned(), "application/json".to_owned()),
                    (
                        "content-type".to_owned(),
                        "application/x-www-form-urlencoded".to_owned(),
                    ),
                ],
                body: Some(body.clone()),
                timeout: self.attempt_timeout(deadline, operation)?,
            };
            let result = match self.transport.send(request).await {
                Ok(response) => self.check_token(response, operation),
                Err(error) => Err(transport_error(&error, operation)),
            };

            match result {
                Ok(response) => {
                    return serde_json::from_slice::<TokenResponse>(&response.body)
                        .ok()
                        .filter(|token| !token.access_token.is_empty())
                        .ok_or_else(|| {
                            ProviderError::invalid_response(
                                "the GCP token endpoint returned no token",
                            )
                        });
                }
                Err(error) if error.retryable => last_error = Some(error),
                Err(error) => return Err(error),
            }
        }

        Err(last_error.unwrap_or_else(|| {
            ProviderError::new(
                ProviderErrorCode::Network,
                true,
                format!("{operation} exceeded its retry limit"),
            )
        }))
    }

    fn headers(&self, token: &str, has_body: bool) -> Vec<(String, String)> {
        let mut headers = vec![
            ("accept".to_owned(), "application/json".to_owned()),
            ("authorization".to_owned(), format!("Bearer {token}")),
        ];
        if has_body {
            headers.push(("content-type".to_owned(), "application/json".to_owned()));
        }

        headers
    }

    fn remaining(&self, deadline: Option<u64>) -> Option<Duration> {
        deadline.map(|deadline| {
            Duration::from_millis(deadline.saturating_sub(self.runtime.now_millis()))
        })
    }

    /// Returns this attempt's timeout, cut short by the deadline
    fn attempt_timeout(&self, deadline: Option<u64>, operation: &str) -> ProviderResult<Duration> {
        match self.remaining(deadline) {
            Some(left) if left.is_zero() => Err(ProviderError::new(
                ProviderErrorCode::Timeout,
                false,
                format!("{operation} ran out of its create budget"),
            )),
            Some(left) => Ok(left.min(self.options.request_timeout)),
            None => Ok(self.options.request_timeout),
        }
    }

    fn check(&self, response: HttpResponse, operation: &str) -> ProviderResult<HttpResponse> {
        if response.is_success() {
            return Ok(response);
        }

        // Google APIs answer `{"error": {"code", "message", "status", "errors": [{"reason"}],
        // "details": [{"reason"}]}}`
        let error = serde_json::from_slice::<Value>(&response.body)
            .ok()
            .and_then(|body| body.get("error").cloned())
            .unwrap_or(Value::Null);
        let mut codes: Vec<String> = Vec::new();
        for list in ["errors", "details"] {
            if let Some(items) = error.get(list).and_then(Value::as_array) {
                codes.extend(
                    items
                        .iter()
                        .filter_map(|item| item.get("reason").and_then(Value::as_str))
                        .map(str::to_owned),
                );
            }
        }
        let message = error.get("message").and_then(Value::as_str).map_or_else(
            || format!("{operation} failed with HTTP {}", response.status),
            |message| format!("{operation} failed: {}", safe_message(message)),
        );
        let codes: Vec<&str> = codes.iter().map(String::as_str).collect();
        let retry_after = parse_retry_after(
            response.header("retry-after"),
            self.runtime.now_millis(),
            self.options.retry.max_retry_after,
        );
        let request_id = response.header("x-goog-request-id").map(str::to_owned);

        Err(
            classify(Some(response.status), &codes, message).with_response(
                response.status,
                retry_after,
                request_id,
            ),
        )
    }

    /// Classifies a token endpoint failure: a refused grant is a credential problem
    fn check_token(&self, response: HttpResponse, operation: &str) -> ProviderResult<HttpResponse> {
        if response.is_success() {
            return Ok(response);
        }

        let body = serde_json::from_slice::<Value>(&response.body).unwrap_or(Value::Null);
        let code = body.get("error").and_then(Value::as_str).unwrap_or("");
        let message = format!(
            "{operation} failed with HTTP {}{}",
            response.status,
            if code.is_empty() {
                String::new()
            } else {
                format!(" ({})", safe_code(code))
            }
        );
        let classified = match response.status {
            400 | 401 | 403 => {
                ProviderError::new(ProviderErrorCode::PermissionDenied, false, message)
            }
            status => classify_status(status, message),
        };
        let retry_after = parse_retry_after(
            response.header("retry-after"),
            self.runtime.now_millis(),
            self.options.retry.max_retry_after,
        );

        Err(classified.with_response(response.status, retry_after, None))
    }

    fn url_for(&self, path: &str) -> ProviderResult<Url> {
        // every segment after the project is a validated name with no slash or dot
        url_within(
            &self.options.base_url,
            &format!(
                "compute/v1/projects/{}/{path}",
                self.options.project.as_str()
            ),
        )
    }
}

/// Classifies a Compute Engine failure from its codes, then its HTTP status
///
/// A quota wins over a stockout, since another zone does not lift a quota.
pub(crate) fn classify(status: Option<u16>, codes: &[&str], message: String) -> ProviderError {
    let has = |set: &[&str]| {
        codes.iter().any(|code| {
            let code = normalize_code(code);
            set.iter()
                .any(|candidate| normalize_code(candidate) == code)
        })
    };
    if has(&QUOTA_CODES) {
        return ProviderError::new(ProviderErrorCode::QuotaExceeded, false, message);
    }
    if has(&STOCKOUT_CODES) {
        return ProviderError::new(ProviderErrorCode::NoCapacity, false, message);
    }
    if has(&RATE_LIMIT_CODES) {
        return ProviderError::new(ProviderErrorCode::RateLimited, true, message);
    }
    if codes
        .iter()
        .any(|code| normalize_code(code) == "ALREADYEXISTS")
    {
        return ProviderError::new(ProviderErrorCode::Conflict, false, message);
    }

    match status {
        Some(status) => classify_status(status, message),
        None => ProviderError::new(ProviderErrorCode::Validation, false, message),
    }
}

// Compute Engine spells one code as `ZONE_RESOURCE_POOL_EXHAUSTED` in operations and
// `zoneResourcePoolExhausted` in HTTP errors, so both compare without case or underscores
fn normalize_code(code: &str) -> String {
    code.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_uppercase())
        .collect()
}

fn is_partial_warning(code: &str) -> bool {
    matches!(code, "PARTIAL_SUCCESS" | "UNREACHABLE")
}

fn last_segment(url: &str) -> &str {
    url.rsplit('/').next().unwrap_or_default()
}

// codes and messages are echoed into errors that reach alerts, so keep them printable and
// short
pub(crate) fn safe_code(code: &str) -> String {
    code.chars()
        .filter(|character| character.is_ascii_alphanumeric() || ".-_".contains(*character))
        .take(96)
        .collect()
}

pub(crate) fn safe_message(message: &str) -> String {
    message
        .chars()
        .filter(|character| !character.is_control())
        .take(300)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{classify, normalize_code};
    use crate::error::ProviderErrorCode;

    #[test]
    fn codes_classify_across_spellings() {
        let cases = [
            (
                Some(503),
                vec!["ZONE_RESOURCE_POOL_EXHAUSTED"],
                ProviderErrorCode::NoCapacity,
            ),
            (
                None,
                vec!["ZONE_RESOURCE_POOL_EXHAUSTED_WITH_DETAILS"],
                ProviderErrorCode::NoCapacity,
            ),
            (
                Some(403),
                vec!["zoneResourcePoolExhausted"],
                ProviderErrorCode::NoCapacity,
            ),
            (Some(400), vec!["STOCKOUT"], ProviderErrorCode::NoCapacity),
            (
                Some(403),
                vec!["quotaExceeded", "ZONE_RESOURCE_POOL_EXHAUSTED"],
                ProviderErrorCode::QuotaExceeded,
            ),
            (
                Some(403),
                vec!["rateLimitExceeded"],
                ProviderErrorCode::RateLimited,
            ),
            (
                Some(409),
                vec!["alreadyExists"],
                ProviderErrorCode::Conflict,
            ),
            (
                Some(403),
                vec!["forbidden"],
                ProviderErrorCode::PermissionDenied,
            ),
            (Some(400), vec!["invalid"], ProviderErrorCode::Validation),
            (Some(503), vec![], ProviderErrorCode::ServerError),
        ];

        for (status, codes, expected) in cases {
            let error = classify(status, &codes, "failed".to_owned());
            assert_eq!(error.code, expected, "{codes:?}");
        }
        assert_eq!(
            normalize_code("zone_resourcePool-Exhausted"),
            "ZONERESOURCEPOOLEXHAUSTED"
        );
    }
}
