//! A narrow Vast.ai REST client over an injected transport
//!
//! It follows the shared [`rest`](crate::rest) rules with three Vast.ai specifics:
//!
//! - Every path ends in a slash, since Vast.ai answers a slashless path with a `301` and a
//!   redirected `PUT` or `DELETE` is not safe to rely on.
//! - Renting an offer is never replayed, and any answer that does not prove the rent failed
//!   is an uncertain failure: Vast.ai has no idempotency key, so the contract may exist.
//! - Responses are bounded and never copied into errors whole, because instance objects carry
//!   `instance_api_key`, `extra_env`, `onstart` and `jupyter_token`.

use std::{collections::BTreeSet, time::Duration};

use serde::{Deserialize, Deserializer};
use serde_json::Value;
use url::Url;

use crate::{
    error::{ProviderError, ProviderErrorCode, ProviderResult},
    http::{HttpMethod, HttpRequest, HttpResponse, HttpTransport, Runtime, TransportErrorKind},
    rest::{
        RetryPolicy, classify_status, millis, normalize_base_url, parse_retry_after,
        request_timeout, transport_error, url_within,
    },
};

const DEFAULT_BASE_URL: &str = "https://console.vast.ai/";
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
// renting allows one call per rate limit window, so offers are tried a few seconds apart
const DEFAULT_CANDIDATE_INTERVAL: Duration = Duration::from_secs(3);
/// The most rows one `GET /api/v1/instances/` page returns
pub const V1_PAGE_LIMIT: usize = 25;
// 100 pages of 25 rows covers 2,500 instances, well above any account this client sweeps
const MAX_PAGE_COUNT: usize = 100;
// a 10-offer search is about 29 KB and one instance a few KB; a 25-row page is the
// largest answer, and a body past this is a bug or a hostile endpoint
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_TOKEN_BYTES: usize = 64;

/// A Vast.ai API key that never appears in debug output
#[derive(Clone, Eq, PartialEq)]
pub struct VastApiKey(String);

impl VastApiKey {
    /// Wraps a non-empty key without control characters
    pub fn parse(value: impl Into<String>) -> ProviderResult<Self> {
        let value = value.into();
        if value.trim().is_empty() || value.chars().any(char::is_control) {
            return Err(ProviderError::validation(
                "the Vast.ai API key must be non-empty without control characters",
            ));
        }

        Ok(Self(value))
    }
}

impl std::fmt::Debug for VastApiKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("VastApiKey(<redacted>)")
    }
}

/// Client settings
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientOptions {
    api_key: VastApiKey,
    base_url: Url,
    request_timeout: Duration,
    retry: RetryPolicy,
    candidate_interval: Duration,
}

impl ClientOptions {
    /// Creates settings for the public Vast.ai API
    pub fn new(api_key: VastApiKey) -> ProviderResult<Self> {
        let base_url = Url::parse(DEFAULT_BASE_URL)
            .map_err(|_| ProviderError::validation("the default API URL is invalid"))?;

        Ok(Self {
            api_key,
            base_url,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            retry: RetryPolicy::default(),
            candidate_interval: DEFAULT_CANDIDATE_INTERVAL,
        })
    }

    /// Replaces the API base URL, such as a fake API in tests
    pub fn with_base_url(mut self, base_url: Url) -> ProviderResult<Self> {
        self.base_url = normalize_base_url(base_url)?;
        Ok(self)
    }

    /// Replaces the per-attempt timeout
    pub fn with_request_timeout(mut self, timeout: Duration) -> ProviderResult<Self> {
        self.request_timeout = request_timeout(timeout)?;
        Ok(self)
    }

    /// Replaces the retry policy for reads and deletes
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> ProviderResult<Self> {
        self.retry = retry.validate()?;
        Ok(self)
    }

    /// Replaces the pause between renting one offer and trying the next, 3 seconds by default
    #[must_use]
    pub const fn with_candidate_interval(mut self, interval: Duration) -> Self {
        self.candidate_interval = interval;
        self
    }
}

/// A rentable offer, which Vast.ai calls an ask
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct OfferId(pub u64);

/// What renting one offer did
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rented {
    /// The contract exists with this instance ID
    Created(u64),
    /// The offer was taken or withdrawn before the rent, so nothing was created
    OfferUnavailable,
}

/// An instance's `actual_status`
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum VastStatus {
    /// Created or pulling its image, which Vast.ai reports as no status, `created` or
    /// `loading`
    #[default]
    Provisioning,
    /// The entrypoint is running
    Running,
    /// The entrypoint finished
    Exited,
    /// Stopped and not billed for compute
    Stopped,
    /// Frozen
    Frozen,
    /// The host stopped reporting
    Unknown,
    /// The host was lost
    Offline,
    /// A status this client does not model
    Other(String),
}

impl VastStatus {
    /// Maps one raw `actual_status` value
    #[must_use]
    pub fn from_actual_status(value: Option<&str>) -> Self {
        match value {
            None | Some("created" | "loading") => Self::Provisioning,
            Some("running") => Self::Running,
            Some("exited") => Self::Exited,
            Some("stopped") => Self::Stopped,
            Some("frozen") => Self::Frozen,
            Some("unknown") => Self::Unknown,
            Some("offline") => Self::Offline,
            Some(other) => Self::Other(other.to_owned()),
        }
    }
}

impl<'de> Deserialize<'de> for VastStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Option::<String>::deserialize(deserializer)?;
        Ok(Self::from_actual_status(raw.as_deref()))
    }
}

/// An instance as the API returns it, keeping only fields that carry no secrets
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct WireInstance {
    /// The instance (contract) ID
    pub id: u64,
    /// The label set at create, which carries the managed tags
    #[serde(default)]
    pub label: Option<String>,
    /// The status
    #[serde(default, rename = "actual_status")]
    pub status: VastStatus,
}

/// A Vast.ai REST client
pub struct VastClient<T, R> {
    options: ClientOptions,
    transport: T,
    runtime: R,
}

impl<T: HttpTransport, R: Runtime> VastClient<T, R> {
    /// Creates a client over a transport and runtime
    pub const fn new(options: ClientOptions, transport: T, runtime: R) -> Self {
        Self {
            options,
            transport,
            runtime,
        }
    }

    /// Returns the runtime the client sleeps with
    pub const fn runtime(&self) -> &R {
        &self.runtime
    }

    /// Returns the pause between renting one offer and trying the next
    pub const fn candidate_interval(&self) -> Duration {
        self.options.candidate_interval
    }

    /// Searches offers with an encoded `POST /api/v0/bundles/` filter, cheapest first
    pub async fn search_offers(&self, body: Value) -> ProviderResult<Vec<OfferId>> {
        let url = self.url_for("api/v0/bundles/")?;
        // a search rents nothing, so it retries like a read
        let value = self
            .request(url, "search offers", HttpMethod::Post, Some(body))
            .await?;
        let offers = value
            .get("offers")
            .and_then(Value::as_array)
            .ok_or_else(|| ProviderError::invalid_response("search offers returned no offers"))?;

        offers
            .iter()
            .map(|offer| {
                offer
                    .get("id")
                    .and_then(Value::as_u64)
                    .map(OfferId)
                    .ok_or_else(|| {
                        ProviderError::invalid_response(
                            "search offers returned an offer without an ID",
                        )
                    })
            })
            .collect()
    }

    /// Rents one offer with an encoded `PUT /api/v0/asks/{id}/` body; never replayed
    ///
    /// An error whose answer did not prove the rent failed, such as a `5xx`, a lost response
    /// or a `200` without `new_contract`, is not retryable: the contract may exist, and only a
    /// search by label finds it.
    ///
    /// Private to the adapter: a rent body must come from an
    /// [`UntrustedBoot`](crate::trust::UntrustedBoot) through [`Vast`](crate::vast::Vast), so
    /// no caller can hand a host other secrets.
    pub(super) async fn create_instance(
        &self,
        offer: OfferId,
        body: Value,
    ) -> ProviderResult<Rented> {
        let operation = "create instance";
        let url = self.url_for(&format!("api/v0/asks/{}/", offer.0))?;
        let body = encode(&body)?;
        let request = self.http_request(HttpMethod::Put, url, Some(body));

        let response = match self.transport.send(request).await {
            Ok(response) => response,
            Err(error) => {
                let code = match error.kind {
                    TransportErrorKind::Network => ProviderErrorCode::Network,
                    TransportErrorKind::Timeout => ProviderErrorCode::Timeout,
                };
                return Err(uncertain(code, format!("{operation} failed: {error}")));
            }
        };

        match response.status {
            200..=299 => created(&response, operation),
            404 | 410 => Ok(Rented::OfferUnavailable),
            429 => Err(self.status_error(&response, operation)),
            500..=599 => Err(uncertain(
                ProviderErrorCode::ServerError,
                format!("{operation} failed with HTTP {}", response.status),
            )
            .with_response(response.status, None, None)),
            400..=499 => Err(self.status_error(&response, operation)),
            status => Err(uncertain(
                ProviderErrorCode::InvalidResponse,
                format!("{operation} returned HTTP {status}"),
            )
            .with_response(status, None, None)),
        }
    }

    /// Reads one instance, or `None` when Vast.ai reports it gone
    pub async fn show_instance(&self, id: u64) -> ProviderResult<Option<WireInstance>> {
        let operation = "read instance";
        let mut url = self.url_for(&format!("api/v0/instances/{id}/"))?;
        url.query_pairs_mut().append_pair("owner", "me");

        let value = match self.request(url, operation, HttpMethod::Get, None).await {
            Ok(value) => value,
            // Vast.ai answers a destroyed instance with `null`, but a 404 is no less absent
            Err(error) if error.code == ProviderErrorCode::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        // a refused read carries `instances: null` too, which must not read as absence
        if refused(&value) {
            return Err(ProviderError::invalid_response(failure_message(
                operation, &value,
            )));
        }
        let instance = value.get("instances").ok_or_else(|| {
            ProviderError::invalid_response(format!("{operation} has no instances"))
        })?;
        if instance.is_null() {
            return Ok(None);
        }

        decode_instance(instance, operation).map(Some)
    }

    /// Requests destruction of an instance, treating an absent instance as success
    pub async fn destroy_instance(&self, id: u64) -> ProviderResult<()> {
        let url = self.url_for(&format!("api/v0/instances/{id}/"))?;

        match self
            .request(url, "destroy instance", HttpMethod::Delete, None)
            .await
        {
            Ok(value) if refused(&value) => Err(ProviderError::new(
                ProviderErrorCode::Validation,
                false,
                failure_message("destroy instance", &value),
            )),
            Ok(_) => Ok(()),
            Err(error) if error.code == ProviderErrorCode::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Lists every instance on the account by paginating `GET /api/v1/instances/`
    ///
    /// Pages are followed via `next_token` / `after_token` up to `MAX_PAGE_COUNT`. Any page
    /// whose `instances_found` disagrees with its rows, omits or corrupts `total_instances`,
    /// repeats a cursor, returns a malformed `next_token`, or ends with fewer unique instances
    /// than `total_instances` is rejected so a truncated list never reads as complete.
    pub async fn list_instances(&self) -> ProviderResult<Vec<WireInstance>> {
        let operation = "list instances";
        let mut instances = Vec::new();
        let mut seen_ids = BTreeSet::new();
        let mut seen_tokens = BTreeSet::new();
        let mut after_token: Option<String> = None;
        let mut expected_total = 0u64;

        for _ in 0..MAX_PAGE_COUNT {
            let mut url = self.url_for("api/v1/instances/")?;
            {
                let mut query = url.query_pairs_mut();
                query.append_pair("limit", &V1_PAGE_LIMIT.to_string());
                if let Some(token) = &after_token {
                    query.append_pair("after_token", token);
                }
            }

            let value = self.request(url, operation, HttpMethod::Get, None).await?;
            if refused(&value) {
                return Err(ProviderError::invalid_response(failure_message(
                    operation, &value,
                )));
            }
            let page = instances_array(&value, operation)?;
            if !page_count_matches(&value, page.len()) {
                return Err(ProviderError::invalid_response(format!(
                    "{operation} returned a page whose count disagrees with its rows"
                )));
            }
            expected_total = expected_total.max(total_instances(&value, operation)?);

            for raw in page {
                let instance = decode_instance(raw, operation)?;
                if seen_ids.insert(instance.id) {
                    instances.push(instance);
                }
            }

            let Some(token) = next_token(&value, operation)? else {
                let seen = u64::try_from(instances.len()).unwrap_or(u64::MAX);
                if seen < expected_total {
                    return Err(ProviderError::invalid_response(format!(
                        "{operation} ended before reaching total_instances"
                    )));
                }
                return Ok(instances);
            };
            if !seen_tokens.insert(token.clone()) {
                return Err(ProviderError::invalid_response(format!(
                    "{operation} pagination repeated a token"
                )));
            }
            after_token = Some(token);
        }

        Err(ProviderError::invalid_response(format!(
            "{operation} returned too many pages"
        )))
    }

    /// Finds the instances whose label is exactly `label` with `GET /api/v1/instances/`
    ///
    /// Vast.ai's label filter is an exact whole-string match. One page holds at most
    /// [`V1_PAGE_LIMIT`] rows, so a page that is full, continues or disagrees with its own
    /// count is rejected rather than read as the whole answer.
    pub async fn find_by_exact_label(&self, label: &str) -> ProviderResult<Vec<WireInstance>> {
        let operation = "find instances by label";
        let mut url = self.url_for("api/v1/instances/")?;
        let filter = serde_json::json!({ "label": { "eq": label } });
        url.query_pairs_mut()
            .append_pair("select_filters", &filter.to_string())
            .append_pair("limit", &V1_PAGE_LIMIT.to_string());

        let value = self.request(url, operation, HttpMethod::Get, None).await?;
        if refused(&value) {
            return Err(ProviderError::invalid_response(failure_message(
                operation, &value,
            )));
        }
        let instances = instances_array(&value, operation)?;
        let total = total_instances(&value, operation)?;
        let seen = u64::try_from(instances.len()).unwrap_or(u64::MAX);
        let continues = value
            .get("next_token")
            .is_some_and(|token| !token.is_null());
        if continues
            || !page_count_matches(&value, instances.len())
            || seen < total
            || instances.len() >= V1_PAGE_LIMIT
        {
            return Err(ProviderError::invalid_response(format!(
                "{operation} returned an incomplete page"
            )));
        }

        let instances = instances
            .iter()
            .map(|instance| decode_instance(instance, operation))
            .collect::<ProviderResult<Vec<_>>>()?;

        // the filter runs on Vast.ai's side, so its answer is checked here too
        Ok(instances
            .into_iter()
            .filter(|instance| instance.label.as_deref() == Some(label))
            .collect())
    }

    async fn request(
        &self,
        url: Url,
        operation: &str,
        method: HttpMethod,
        body: Option<Value>,
    ) -> ProviderResult<Value> {
        let body = body.as_ref().map(encode).transpose()?;
        let attempts = self.options.retry.max_attempts;

        let mut last_error = None;
        for attempt in 1..=attempts {
            if let Some(error) = &last_error {
                let delay = self
                    .options
                    .retry
                    .delay(attempt - 1, error, self.runtime.random_u64());
                self.runtime.sleep(delay).await;
            }

            let request = self.http_request(method, url.clone(), body.clone());
            let result = match self.transport.send(request).await {
                Ok(response) if response.is_success() => decode_body(&response, operation),
                Ok(response) => Err(self.status_error(&response, operation)),
                Err(error) => Err(transport_error(&error, operation)),
            };

            match result {
                Ok(value) => return Ok(value),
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

    fn http_request(&self, method: HttpMethod, url: Url, body: Option<Vec<u8>>) -> HttpRequest {
        let mut headers = vec![
            ("accept".to_owned(), "application/json".to_owned()),
            (
                "authorization".to_owned(),
                format!("Bearer {}", self.options.api_key.0),
            ),
        ];
        if body.is_some() {
            headers.push(("content-type".to_owned(), "application/json".to_owned()));
        }

        HttpRequest {
            method,
            url,
            headers,
            body,
            timeout: self.options.request_timeout,
        }
    }

    fn status_error(&self, response: &HttpResponse, operation: &str) -> ProviderError {
        let body = bounded(response)
            .and_then(|body| serde_json::from_slice::<Value>(body).ok())
            .unwrap_or(Value::Null);
        let message = match error_token(&body) {
            Some(token) => format!("{operation} failed with HTTP {}: {token}", response.status),
            None => format!("{operation} failed with HTTP {}", response.status),
        };
        let retry_after = (response.status == 429)
            .then(|| self.retry_after(response))
            .flatten();

        classify_status(response.status, message).with_response(response.status, retry_after, None)
    }

    // Vast.ai sends `x-ratelimit-reset` as Unix seconds; `Retry-After` wins when both arrive
    fn retry_after(&self, response: &HttpResponse) -> Option<Duration> {
        let now = self.runtime.now_millis();
        let maximum = self.options.retry.max_retry_after;
        parse_retry_after(response.header("retry-after"), now, maximum).or_else(|| {
            let reset = response
                .header("x-ratelimit-reset")?
                .trim()
                .parse::<f64>()
                .ok()?;
            if !reset.is_finite() || reset < 0.0 {
                return None;
            }
            let reset_millis = millis(Duration::try_from_secs_f64(reset).ok()?);
            Some(Duration::from_millis(reset_millis.saturating_sub(now)).min(maximum))
        })
    }

    fn url_for(&self, path: &str) -> ProviderResult<Url> {
        url_within(&self.options.base_url, path)
    }
}

/// Reads a `2xx` rent answer, where anything short of a `new_contract` or an explicit
/// `success: false` leaves the contract's existence unknown
fn created(response: &HttpResponse, operation: &str) -> ProviderResult<Rented> {
    let unknown = || {
        uncertain(
            ProviderErrorCode::InvalidResponse,
            format!("{operation} returned no readable contract ID"),
        )
        .with_response(response.status, None, None)
    };
    let Some(value) = bounded(response).and_then(|body| serde_json::from_slice::<Value>(body).ok())
    else {
        return Err(unknown());
    };
    if refused(&value) {
        return Err(ProviderError::new(
            ProviderErrorCode::Validation,
            false,
            failure_message(operation, &value),
        )
        .with_response(response.status, None, None));
    }

    value
        .get("new_contract")
        .and_then(Value::as_u64)
        .map(Rented::Created)
        .ok_or_else(unknown)
}

/// A create failure that does not prove nothing was created
fn uncertain(code: ProviderErrorCode, message: String) -> ProviderError {
    ProviderError::new(
        code,
        false,
        format!("{message}; the instance may exist, so find it by label before renting again"),
    )
}

fn encode(body: &Value) -> ProviderResult<Vec<u8>> {
    serde_json::to_vec(body)
        .map_err(|_| ProviderError::validation("the request body could not be encoded"))
}

fn bounded(response: &HttpResponse) -> Option<&[u8]> {
    (response.body.len() <= MAX_RESPONSE_BYTES).then_some(response.body.as_slice())
}

fn decode_body(response: &HttpResponse, operation: &str) -> ProviderResult<Value> {
    let body = bounded(response).ok_or_else(|| {
        ProviderError::invalid_response(format!("{operation} returned too large a body"))
    })?;
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }

    serde_json::from_slice(body)
        .map_err(|_| ProviderError::invalid_response(format!("{operation} returned invalid JSON")))
}

fn refused(value: &Value) -> bool {
    value.get("success").and_then(Value::as_bool) == Some(false)
}

/// Returns Vast.ai's short machine `error` code, never its free-text `msg`, which may echo
/// request fields
fn error_token(value: &Value) -> Option<&str> {
    value.get("error").and_then(Value::as_str).filter(|token| {
        !token.is_empty()
            && token.len() <= MAX_ERROR_TOKEN_BYTES
            && token
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
    })
}

fn failure_message(operation: &str, value: &Value) -> String {
    match error_token(value) {
        Some(token) => format!("{operation} was refused: {token}"),
        None => format!("{operation} was refused"),
    }
}

fn instances_array<'a>(value: &'a Value, operation: &str) -> ProviderResult<&'a Vec<Value>> {
    value
        .get("instances")
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::invalid_response(format!("{operation} has no instance list")))
}

fn page_count_matches(value: &Value, len: usize) -> bool {
    value
        .get("instances_found")
        .and_then(Value::as_u64)
        .is_some_and(|found| u64::try_from(len).ok() == Some(found))
}

fn total_instances(value: &Value, operation: &str) -> ProviderResult<u64> {
    value
        .get("total_instances")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            ProviderError::invalid_response(format!(
                "{operation} returned no valid total_instances"
            ))
        })
}

fn next_token(value: &Value, operation: &str) -> ProviderResult<Option<String>> {
    match value.get("next_token") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(token)) if !token.is_empty() => Ok(Some(token.clone())),
        Some(_) => Err(ProviderError::invalid_response(format!(
            "{operation} returned an invalid next_token"
        ))),
    }
}

fn decode_instance(value: &Value, operation: &str) -> ProviderResult<WireInstance> {
    // serde's message can quote a field value, so it stays out of the error
    WireInstance::deserialize(value).map_err(|_| {
        ProviderError::invalid_response(format!("{operation} returned an invalid instance"))
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{VastStatus, WireInstance, error_token};

    #[test]
    fn instances_keep_only_their_id_label_and_status() {
        let instance: WireInstance = serde_json::from_value(json!({
            "id": 7,
            "label": "cl-managed",
            "actual_status": "exited",
            "instance_api_key": "secret",
            "extra_env": [["TOKEN", "secret"]],
        }))
        .unwrap();

        assert_eq!(
            instance,
            WireInstance {
                id: 7,
                label: Some("cl-managed".to_owned()),
                status: VastStatus::Exited,
            }
        );
        assert!(!format!("{instance:?}").contains("secret"));

        let loading: WireInstance =
            serde_json::from_value(json!({ "id": 8, "label": null, "actual_status": null }))
                .unwrap();
        assert_eq!(
            (loading.label, loading.status),
            (None, VastStatus::Provisioning)
        );
    }

    #[test]
    fn only_short_machine_error_codes_reach_messages() {
        assert_eq!(
            error_token(&json!({ "error": "no_such_ask", "msg": "secret" })),
            Some("no_such_ask")
        );
        assert_eq!(error_token(&json!({ "error": "TOKEN=secret value" })), None);
        assert_eq!(error_token(&json!({ "msg": "only free text" })), None);
    }
}
