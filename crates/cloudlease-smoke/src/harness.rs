//! PASS/FAIL recording and the raw JSON transport the typed client cannot send
//!
//! Every adversarial flow needs bytes the typed client refuses to produce: an
//! envelope for a protocol version this build does not know, a body past the
//! client's own 2 MiB bound, or a completion whose exact whitespace must reach
//! durable storage unchanged. Those go through [`RawHttp`]. Everything a real
//! worker does goes through `cloudlease_client::WorkClient` instead, so the smoke
//! run exercises the shipping client too.

use std::fmt;

use reqwest::{Client, Method};
use serde::de::DeserializeOwned;
use serde_json::Value;
use url::Url;

use crate::SmokeError;

/// Longest response excerpt printed beside a failed check
const MAX_DETAIL_BYTES: usize = 512;

/// One PASS or FAIL line for each protocol flow the phase drives
pub struct Checks {
    phase: &'static str,
    passed: usize,
    failures: Vec<String>,
}

impl Checks {
    /// Starts an empty report for one phase
    pub fn new(phase: &'static str) -> Self {
        println!("---- cloudlease smoke: {phase} phase");
        Self {
            phase,
            passed: 0,
            failures: Vec::new(),
        }
    }

    /// Records one check and prints its result line
    pub fn check(&mut self, name: &str, passed: bool, detail: impl fmt::Display) {
        if passed {
            self.passed += 1;
            println!("PASS {name}");
            return;
        }
        println!("FAIL {name}  [{detail}]");
        self.failures.push(name.to_owned());
    }

    /// Prints one progress line that is not itself a check
    pub fn note(&self, message: impl fmt::Display) {
        println!("---- {message}");
    }

    /// Prints the totals and reports whether every check passed
    #[must_use]
    pub fn succeeded(&self) -> bool {
        let total = self.passed + self.failures.len();
        if self.failures.is_empty() {
            println!("---- {phase}: {total} checks passed", phase = self.phase);
            return true;
        }
        println!(
            "---- {phase}: {failed} of {total} checks failed: {names}",
            phase = self.phase,
            failed = self.failures.len(),
            names = self.failures.join(", ")
        );
        false
    }
}

/// One raw HTTP response kept as text so a failure can be printed verbatim
pub struct RawResponse {
    /// HTTP status the deployment answered with
    pub status: u16,
    /// Exact response body bytes as UTF-8 text
    pub body: String,
}

impl RawResponse {
    /// Parses the body, or returns null when it is not JSON
    #[must_use]
    pub fn value(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    /// Returns the wire code of a work-protocol or handshake failure envelope
    #[must_use]
    pub fn protocol_code(&self) -> String {
        self.value()
            .pointer("/payload/code")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    /// Returns the stable label of a failure outside the work protocol
    #[must_use]
    pub fn route_error(&self) -> String {
        self.value()
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    /// Decodes the body into one typed protocol value
    pub fn typed<T: DeserializeOwned>(&self) -> Result<T, SmokeError> {
        serde_json::from_str(&self.body).map_err(SmokeError::Decode)
    }
}

impl fmt::Display for RawResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut end = self.body.len().min(MAX_DETAIL_BYTES);
        while !self.body.is_char_boundary(end) {
            end -= 1;
        }
        write!(
            formatter,
            "{status} {body}",
            status = self.status,
            body = &self.body[..end]
        )
    }
}

/// Bearer authority presented on one raw request
#[derive(Clone, Copy)]
pub enum Bearer<'a> {
    /// No authorization header at all
    None,
    /// The exact token text
    Token(&'a str),
}

/// Untyped HTTP access to one deployment base URL
pub struct RawHttp {
    client: Client,
    base: Url,
}

impl RawHttp {
    /// Binds a bounded client to one deployment base URL
    pub fn new(base: Url) -> Result<Self, SmokeError> {
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .map_err(SmokeError::Transport)?;
        Ok(Self { client, base })
    }

    /// Sends one request and reads its status and exact body text
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        bearer: Bearer<'_>,
        body: Option<String>,
    ) -> Result<RawResponse, SmokeError> {
        let url = self
            .base
            .join(path.trim_start_matches('/'))
            .map_err(SmokeError::InvalidUrl)?;
        let mut request = self.client.request(method, url);
        if let Bearer::Token(token) = bearer {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body);
        }
        let response = request.send().await.map_err(SmokeError::Transport)?;
        let status = response.status().as_u16();
        let body = response.text().await.map_err(SmokeError::Transport)?;
        Ok(RawResponse { status, body })
    }

    /// Reads one route with the given authority
    pub async fn get(&self, path: &str, bearer: Bearer<'_>) -> Result<RawResponse, SmokeError> {
        self.send(Method::GET, path, bearer, None).await
    }

    /// Posts one already-encoded JSON body
    pub async fn post(
        &self,
        path: &str,
        bearer: Bearer<'_>,
        body: String,
    ) -> Result<RawResponse, SmokeError> {
        self.send(Method::POST, path, bearer, Some(body)).await
    }

    /// Posts one serializable value as compact JSON
    pub async fn post_json<T: serde::Serialize>(
        &self,
        path: &str,
        bearer: Bearer<'_>,
        value: &T,
    ) -> Result<RawResponse, SmokeError> {
        let body = serde_json::to_string(value).map_err(SmokeError::Encode)?;
        self.post(path, bearer, body).await
    }
}
