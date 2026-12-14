//! Runtime-independent GitHub Actions admission, machine requests and job lifecycle

pub mod auth;
pub mod boot;
pub mod config;
pub mod jobs;
pub mod metrics;
pub mod policy;
pub mod types;
pub mod webhook;

#[cfg(test)]
mod tests;
