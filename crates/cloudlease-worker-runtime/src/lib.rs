//! Reusable typed worker runtime for cloudlease work protocols v2 and v3
//!
//! This crate owns the capability handshake, local self-check, registration,
//! claim loop, lease renewal, cooperative cancellation, and terminal lease
//! reconciliation. Application crates implement [`WorkloadHandler`] and never
//! construct completion authority themselves.

#![deny(missing_docs)]
#![forbid(unsafe_code)]

mod artifact;
mod handler;
mod observe;
mod runtime;

pub use artifact::{ArtifactAccessBroker, ArtifactAccessError};
pub use handler::{
    BlockingAdapter, BlockingWorkContext, BlockingWorkloadHandler, ProgressRejected, WorkContext,
    WorkloadHandler,
};
pub use runtime::{
    WorkHandlerFailure, WorkHandlerResult, WorkRuntime, WorkRuntimeConfig, WorkRuntimeConfigError,
    WorkRuntimeError, WorkRuntimeExit,
};
