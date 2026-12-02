//! The hourly spend gate Durable Object
//!
//! The `durable_object` attribute macro generates JavaScript-facing items without
//! documentation, so this module relaxes the documentation lint for them alone

#![allow(missing_docs)]

use cloudlease_worker::capacity::CapacityGate;
use worker::{DurableObject, Env, Request, Response, Result, State, durable_object};

use crate::GATE_CONFIG;

/// The hourly spend gate shared by every Vast.ai pool
#[durable_object(alarm)]
pub struct Gate(CapacityGate);

impl DurableObject for Gate {
    fn new(state: State, env: Env) -> Self {
        Self(CapacityGate::new(state, env, GATE_CONFIG))
    }

    async fn fetch(&self, request: Request) -> Result<Response> {
        self.0.fetch(request).await
    }

    async fn alarm(&self) -> Result<Response> {
        self.0.alarm().await
    }
}
