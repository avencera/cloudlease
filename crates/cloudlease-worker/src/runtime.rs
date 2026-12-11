//! A Fetch transport and runtime for provider clients inside a Worker

use std::{
    future::{Future, poll_fn},
    task::Poll,
    time::Duration,
};

use cloudlease_core::time::UnixMillis;
use cloudlease_provider::http::{
    HttpMethod, HttpRequest, HttpResponse, HttpTransport, LocalFuture, Runtime, TransportError,
};
use worker::{AbortController, Date, Delay, Fetch, Headers, Method, RequestInit};

/// Returns the current time from `Date.now()`
#[must_use]
pub fn now() -> UnixMillis {
    UnixMillis::new(Date::now().as_millis()).unwrap_or(UnixMillis::EPOCH)
}

/// Sends provider requests with `fetch`, aborting each at its timeout or when it is dropped
/// before it settles
#[derive(Clone, Copy, Debug, Default)]
pub struct WorkersFetchTransport;

impl HttpTransport for WorkersFetchTransport {
    fn send(&self, request: HttpRequest) -> LocalFuture<'_, Result<HttpResponse, TransportError>> {
        Box::pin(send(request))
    }
}

async fn send(request: HttpRequest) -> Result<HttpResponse, TransportError> {
    let headers = Headers::new();
    for (name, value) in &request.headers {
        headers
            .set(name, value)
            .map_err(|error| TransportError::network(format!("set header: {error}")))?;
    }

    let mut init = RequestInit::new();
    init.with_method(method(request.method))
        .with_headers(headers);
    if let Some(body) = request.body {
        let body = String::from_utf8(body)
            .map_err(|_| TransportError::network("the request body is not UTF-8"))?;
        init.with_body(Some(body.into()));
    }

    let outbound = worker::Request::new_with_init(request.url.as_str(), &init)
        .map_err(|error| TransportError::network(format!("build request: {error}")))?;
    let controller = AbortController::default();
    let signal = controller.signal();
    let fetch = Fetch::Request(outbound);
    // the timeout covers the body as well as the headers, since a stalled body would
    // otherwise hold a cleanup pass or a sweep until the Worker is stopped
    let exchange = async {
        let mut response = fetch
            .send_with_signal(&signal)
            .await
            .map_err(|error| TransportError::network(format!("send request: {error}")))?;
        let status = response.status_code();
        let headers = response.headers().entries().collect();
        let body = response
            .bytes()
            .await
            .map_err(|error| TransportError::network(format!("read response: {error}")))?;

        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    };
    let mut exchange = std::pin::pin!(exchange);
    let mut timeout = std::pin::pin!(Delay::from(request.timeout));
    let mut controller = AbortOnDrop(Some(controller));
    let mut timed_out = false;

    // poll the exchange first so a response that is already complete wins over the timeout;
    // after an abort, keep polling until the aborted exchange settles
    let result = poll_fn(|context| {
        if let Poll::Ready(result) = exchange.as_mut().poll(context) {
            return Poll::Ready(result);
        }
        if !timed_out && timeout.as_mut().poll(context).is_ready() {
            timed_out = true;
            controller.abort();
        }

        Poll::Pending
    })
    .await;
    controller.disarm();
    if timed_out {
        return Err(TransportError::timeout(format!(
            "the request timed out after {}ms",
            request.timeout.as_millis()
        )));
    }

    result
}

/// Aborts a fetch whose exchange is dropped before it settles, such as by a create's
/// deadline, so the request cannot go on unobserved past the caller giving up on it
struct AbortOnDrop(Option<AbortController>);

impl AbortOnDrop {
    fn abort(&mut self) {
        if let Some(controller) = self.0.take() {
            controller.abort();
        }
    }

    /// Lets the controller go without aborting, once the exchange has settled
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.abort();
    }
}

const fn method(method: HttpMethod) -> Method {
    match method {
        HttpMethod::Get => Method::Get,
        HttpMethod::Post => Method::Post,
        HttpMethod::Put => Method::Put,
        HttpMethod::Delete => Method::Delete,
    }
}

/// Waits for `future` at most `limit`, returning `None` once the limit passes
///
/// A future that is already done wins over the timer. The future is dropped at the limit; a
/// fetch it started may still complete, unobserved.
pub async fn within<F: Future>(limit: Duration, future: F) -> Option<F::Output> {
    let mut future = std::pin::pin!(future);
    let mut timer = std::pin::pin!(Delay::from(limit));

    poll_fn(|context| {
        if let Poll::Ready(output) = future.as_mut().poll(context) {
            return Poll::Ready(Some(output));
        }

        timer.as_mut().poll(context).map(|()| None)
    })
    .await
}

/// `Date.now()`, timer delays and `crypto.getRandomValues`
#[derive(Clone, Copy, Debug, Default)]
pub struct WorkersRuntime;

impl Runtime for WorkersRuntime {
    fn now_millis(&self) -> u64 {
        Date::now().as_millis()
    }

    fn sleep(&self, duration: Duration) -> LocalFuture<'_, ()> {
        Box::pin(Delay::from(duration))
    }

    fn random_u64(&self) -> u64 {
        let mut bytes = [0_u8; 8];
        // jitter only spreads retries, so the clock is an acceptable fallback
        if getrandom::fill(&mut bytes).is_ok() {
            u64::from_le_bytes(bytes)
        } else {
            self.now_millis()
        }
    }
}
