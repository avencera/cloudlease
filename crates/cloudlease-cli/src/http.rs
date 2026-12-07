//! Single JSON reads from a Worker, for `cloudlease machines` and `cloudlease status`
//!
//! Each read is one attempt: a diagnosis should say what happened, not hide it behind retries

use std::time::Duration;

use reqwest::{
    blocking::Client,
    header::{ACCEPT, AUTHORIZATION},
    redirect::Policy,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use url::Url;

use crate::config::Token;

// the machines Worker asks its run objects a few at a time, each for up to five seconds, and
// still answers a partial report when some stall; the CLI must outwait that or lose the report
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Why a read gave no usable answer
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ReadFailure {
    /// No HTTP answer: DNS, connection, TLS or timeout
    Unreachable(String),
    /// `401` or `403`: the Worker refused the token
    Refused {
        /// The status
        status: u16,
        /// The Worker's message
        message: String,
    },
    /// Any other non-success status
    Status {
        /// The status
        status: u16,
        /// The Worker's error code, when its body has one
        code: Option<String>,
        /// The Worker's message
        message: String,
    },
    /// A success whose body is not the expected type
    Decode(String),
}

impl ReadFailure {
    /// The failure as one line
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Unreachable(error) => format!("no answer: {error}"),
            Self::Refused { status, message } => format!("HTTP {status}: {message}"),
            Self::Status {
                status,
                code: Some(code),
                message,
            } => format!("HTTP {status} {code}: {message}"),
            Self::Status {
                status,
                code: None,
                message,
            } => format!("HTTP {status}: {message}"),
            Self::Decode(error) => format!("unexpected answer: {error}"),
        }
    }
}

/// One HTTP answer
pub(crate) struct Answer {
    /// The status
    pub(crate) status: u16,
    /// The body
    pub(crate) body: Vec<u8>,
}

impl Answer {
    /// Decodes the body as `T`
    pub(crate) fn decode<T: DeserializeOwned>(&self) -> Result<T, ReadFailure> {
        serde_json::from_slice(&self.body).map_err(|error| ReadFailure::Decode(error.to_string()))
    }

    /// Decodes a success as `T`, or turns any other status into its failure
    pub(crate) fn success<T: DeserializeOwned>(&self) -> Result<T, ReadFailure> {
        if (200..300).contains(&self.status) {
            return self.decode();
        }
        let (code, message) = error_body(&self.body);
        Err(match self.status {
            401 | 403 => ReadFailure::Refused {
                status: self.status,
                message,
            },
            status => ReadFailure::Status {
                status,
                code,
                message,
            },
        })
    }
}

// reads both error shapes: the machines Worker's {"error":{"code","message"}} and the queue
// Worker's {"error":"code","message"}
fn error_body(body: &[u8]) -> (Option<String>, String) {
    let value: Value = serde_json::from_slice(body).unwrap_or_default();
    let error = value.get("error");
    let nested = error.filter(|error| error.is_object());
    let code = nested
        .and_then(|error| error.get("code"))
        .or(error)
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let message = nested
        .and_then(|error| error.get("message"))
        .or_else(|| value.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("the Worker answered without a readable error")
        .to_owned();
    (code, message)
}

/// A client for single JSON reads
pub(crate) struct Reader {
    client: Client,
}

impl Reader {
    /// Builds the client
    pub(crate) fn new() -> Result<Self, String> {
        Client::builder()
            .timeout(READ_TIMEOUT)
            // a redirect could carry the bearer token somewhere the config never named
            .redirect(Policy::none())
            .user_agent(concat!("cloudlease-cli/", env!("CARGO_PKG_VERSION")))
            .build()
            .map(|client| Self { client })
            .map_err(|error| format!("cannot create HTTP client: {error}"))
    }

    /// Reads `url`, with `token` as the bearer when given
    pub(crate) fn get(&self, url: Url, token: Option<&Token>) -> Result<Answer, ReadFailure> {
        let mut request = self.client.get(url).header(ACCEPT, "application/json");
        if let Some(token) = token {
            request = request.header(AUTHORIZATION, format!("Bearer {}", token.expose()));
        }
        let response = request.send().map_err(|error| {
            ReadFailure::Unreachable(error.without_url().to_string().replace('\n', " "))
        })?;
        let status = response.status().as_u16();
        let body = response
            .bytes()
            .map_err(|error| ReadFailure::Unreachable(error.without_url().to_string()))?
            .to_vec();
        Ok(Answer { status, body })
    }

    /// Reads `url` and decodes a success as `T`
    pub(crate) fn get_json<T: DeserializeOwned>(
        &self,
        url: Url,
        token: Option<&Token>,
    ) -> Result<T, ReadFailure> {
        self.get(url, token)?.success()
    }
}

#[cfg(test)]
mod tests {
    use super::{Answer, ReadFailure, error_body};

    #[test]
    fn both_worker_error_shapes_are_read() {
        assert_eq!(
            error_body(
                br#"{"error":{"code":"forbidden","message":"needs operator","retryable":false}}"#
            ),
            (Some("forbidden".to_owned()), "needs operator".to_owned())
        );
        assert_eq!(
            error_body(br#"{"error":"unauthorized","message":"no"}"#),
            (Some("unauthorized".to_owned()), "no".to_owned())
        );
        assert_eq!(
            error_body(b"<html>"),
            (
                None,
                "the Worker answered without a readable error".to_owned()
            )
        );
    }

    #[test]
    fn refused_tokens_are_their_own_failure() {
        let answer = Answer {
            status: 401,
            body:
                br#"{"error":{"code":"unauthorized","message":"a valid bearer token is required"}}"#
                    .to_vec(),
        };
        assert_eq!(
            answer.success::<serde_json::Value>(),
            Err(ReadFailure::Refused {
                status: 401,
                message: "a valid bearer token is required".to_owned()
            })
        );
    }
}
