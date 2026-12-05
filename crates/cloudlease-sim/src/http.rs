//! The HTTP layer between the real provider adapters and the fake provider APIs, which
//! injects network faults by seed
//!
//! Every request an adapter sends goes through [`SimHttp`], which picks its latency and
//! fate from the world's seeded weather:
//!
//! - it may fail before the provider acts: a 5xx, a 429 with `Retry-After`, a refused
//!   connection, or a timeout that never reached the provider
//! - it may reach the provider and lose the answer: a connection reset after the provider
//!   accepted it, or a timeout after the provider acted
//! - the network may deliver it twice, so the provider acts twice and the adapter sees one
//!   answer; a create is delivered twice only with [`Faults::twin_creates`] on, since a
//!   provider that acts twice on one create breaks the contract cloudlease relies on
//!
//! [`Faults::twin_creates`]: crate::Faults::twin_creates
//!
//! A request that acts always does so before the adapter's request timeout, so a create
//! acts within the window [`TAG_SEARCH_SETTLE`] covers.
//!
//! [`TAG_SEARCH_SETTLE`]: cloudlease_core::holding::TAG_SEARCH_SETTLE

use std::{collections::BTreeSet, rc::Rc, time::Duration};

use cloudlease_core::ids::{OwnerId, ResourceId};
use cloudlease_provider::http::{
    HttpRequest, HttpResponse, HttpTransport, LocalFuture, Runtime, TransportError,
};
use serde_json::{Value, json};

use crate::{
    cloud::Twin,
    store::output_gate,
    world::{Health, Sim, World, acquiring_call, call, ms, secs},
};

/// One provider's fake API, serving requests that reached it from the world's cloud
pub(crate) trait FakeApi {
    /// The provider's name in labels and logs
    fn name(&self) -> &'static str;

    /// Whether the request may create a resource, so a run that ends with it in flight has
    /// not drained
    fn creates(&self, request: &HttpRequest) -> bool;

    /// Serves one request at `world.now`; `sent` is when the adapter sent it, which a list
    /// may answer from any time after
    fn serve(&self, world: &mut World, request: &HttpRequest, sent: u64) -> HttpResponse;

    /// The body of a 5xx or 429 the provider answers without acting
    fn error_body(&self, status: u16) -> Vec<u8> {
        let body: Value = json!({ "id": "sim", "message": format!("sim: {status}") });

        serde_json::to_vec(&body).expect("JSON encodes")
    }
}

/// What happens to one request
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Fate {
    /// The provider answers
    Answered,
    /// The provider answers 5xx without acting
    ServerError(u16),
    /// The provider answers 429 without acting, asking for a wait in seconds
    RateLimited(u64),
    /// The connection fails before the request reaches the provider
    Refused,
    /// The provider acts and the connection resets before the answer arrives
    Reset,
    /// The provider acts and its answer comes after the adapter's timeout
    LateAnswer,
    /// The request never reaches the provider and the adapter times out
    Unanswered,
    /// The network delivers the request twice, so the provider acts twice
    Duplicated,
}

impl Fate {
    const fn acts(self) -> bool {
        matches!(
            self,
            Self::Answered | Self::Reset | Self::LateAnswer | Self::Duplicated
        )
    }
}

impl World {
    /// The latency of a provider request, which now and then takes many seconds
    fn http_latency(&mut self) -> u64 {
        if self.rng.chance(50) {
            return self.rng.range(secs(5), secs(40));
        }

        self.rng.range(20, secs(3))
    }

    fn http_fate(&mut self) -> Fate {
        if !self.http_faults {
            return Fate::Answered;
        }
        let (fail, lost, duplicated) = match self.health {
            Health::Healthy => (15, 10, 5),
            Health::Degraded => (300, 100, 20),
            Health::Down => (1_000, 0, 0),
        };
        if self.rng.chance(fail) {
            return match self.rng.range(0, 4) {
                0 => Fate::ServerError(if self.rng.chance(500) { 503 } else { 502 }),
                1 => Fate::RateLimited(self.rng.range(1, 10)),
                2 => Fate::Refused,
                3 => Fate::Unanswered,
                _ => Fate::ServerError(500),
            };
        }
        if self.rng.chance(lost) {
            return if self.rng.chance(500) {
                Fate::Reset
            } else {
                Fate::LateAnswer
            };
        }
        if self.rng.chance(duplicated) {
            return Fate::Duplicated;
        }

        Fate::Answered
    }
}

/// The transport every simulated adapter sends through
#[derive(Clone)]
pub(crate) struct SimHttp {
    pub(crate) sim: Sim,
    pub(crate) api: Rc<dyn FakeApi>,
    /// The run object whose output gate a request waits on, or `None` for the sweep
    pub(crate) owner: Option<OwnerId>,
}

impl HttpTransport for SimHttp {
    fn send(&self, request: HttpRequest) -> LocalFuture<'_, Result<HttpResponse, TransportError>> {
        Box::pin(async move {
            if let Some(owner) = &self.owner {
                output_gate(&self.sim, owner).await;
            }
            self.exchange(request).await
        })
    }
}

impl SimHttp {
    async fn exchange(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
        let api = Rc::clone(&self.api);
        let creates = api.creates(&request);
        let (sent, latency, fate) = {
            let mut world = self.sim.borrow_mut();
            let latency = world.http_latency();
            let fate = match world.http_fate() {
                Fate::Duplicated if creates && !world.faults.twin_creates => Fate::Answered,
                fate => fate,
            };
            (world.now, latency, fate)
        };
        let timeout = u64::try_from(request.timeout.as_millis()).unwrap_or(u64::MAX);
        // a request slower than its timeout gets no answer in time, whatever the provider
        // does with it
        let late = latency > timeout || matches!(fate, Fate::LateAnswer | Fate::Unanswered);
        let label = format!(
            "{} {} {}",
            api.name(),
            request.method.as_str(),
            request.url.path()
        );
        let apply = move |world: &mut World| {
            if fate.acts() {
                let before: BTreeSet<ResourceId> = world.cloud.resources.keys().cloned().collect();
                let response = api.serve(world, &request, sent);
                if fate == Fate::Duplicated {
                    world.stats.duplicated_requests += 1;
                    let once: BTreeSet<ResourceId> =
                        world.cloud.resources.keys().cloned().collect();
                    api.serve(world, &request, sent);
                    // a twin is whatever the second delivery made, whether the first made a
                    // resource or was refused for stock; with the answer lost too, no holding
                    // records either, so the first delivery's resource is as much a twin
                    let first = if late { &before } else { &once };
                    let twins: Vec<ResourceId> = world
                        .cloud
                        .resources
                        .keys()
                        .filter(|id| !first.contains(*id))
                        .cloned()
                        .collect();
                    if world.cloud.resources.len() > once.len() {
                        world.stats.twin_creates.add(api.name());
                        let now = world.now;
                        world.cloud.twins.extend(twins.into_iter().map(|id| {
                            let twin = Twin {
                                made: now,
                                claimed_at: now,
                            };
                            (id, twin)
                        }));
                    }
                }
                // a billed server, not a Latitude.sh user-data object made on the way to one
                let created =
                    world.cloud.resources.iter().any(|(id, resource)| {
                        !before.contains(id) && resource.tags.kind.is_billed()
                    });
                let lost = match fate {
                    _ if late => Err(TransportError::timeout("sim: no answer in time")),
                    Fate::Reset => Err(TransportError::network("sim: connection reset")),
                    _ => Ok(response),
                };
                if created && lost.is_err() {
                    world.stats.lost_creates.add(api.name());
                }
                lost
            } else {
                match fate {
                    Fate::ServerError(status) => Ok(HttpResponse {
                        status,
                        headers: Vec::new(),
                        body: api.error_body(status),
                    }),
                    Fate::RateLimited(wait) => {
                        world.stats.rate_limited += 1;
                        Ok(HttpResponse {
                            status: 429,
                            headers: vec![("Retry-After".to_owned(), wait.to_string())],
                            body: api.error_body(429),
                        })
                    }
                    Fate::Refused => Err(TransportError::network("sim: connection refused")),
                    _ => Err(TransportError::timeout("sim: no answer in time")),
                }
            }
        };

        let start = |delay: u64, label: String| {
            if creates {
                acquiring_call(&self.sim, delay, label, apply)
            } else {
                call(&self.sim, delay, label, apply)
            }
        };
        if !late {
            return start(latency, label).await;
        }
        // the provider acts at its own pace while the adapter hears nothing until its
        // timeout, so a reset, release or alarm may land between the two; it still acts by
        // the timeout, the contract cleanup's settle relies on, and the sweep owns anything
        // later
        let waited = format!("{label} timeout");
        if fate.acts() {
            drop(start(latency.min(timeout), label));
        }

        call(&self.sim, timeout, waited, |_| {
            Err(TransportError::timeout("sim: no answer in time"))
        })
        .await
    }
}

/// The simulated clock, timers and randomness
#[derive(Clone)]
pub(crate) struct SimRuntime {
    pub(crate) sim: Sim,
}

impl Runtime for SimRuntime {
    fn now_millis(&self) -> u64 {
        self.sim.borrow().now
    }

    fn sleep(&self, duration: Duration) -> LocalFuture<'_, ()> {
        Box::pin(call(&self.sim, ms(duration), "sleep".to_owned(), |_| ()))
    }

    fn random_u64(&self) -> u64 {
        self.sim.borrow_mut().rng.next_u64()
    }
}

/// A JSON response
pub(crate) fn respond(status: u16, body: &Value) -> HttpResponse {
    HttpResponse {
        status,
        headers: vec![("content-type".to_owned(), "application/json".to_owned())],
        body: if body.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(body).expect("JSON encodes")
        },
    }
}
