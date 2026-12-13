//! Build single-machine runs and preflight the full provider user data

use super::{
    auth::EncodedJitConfig,
    config::GithubActionsConfig,
    policy::MatchedJob,
    types::{job_request_id, job_run_name, job_run_request_id, runner_hostname},
};
use crate::{
    boot::{BootError, BootFile, BootPayload, TrustedBoot, TrustedBootError, check_fits},
    config::ProviderClass,
    ids::ClassName,
    time::Timestamp,
    wire::{CreateMachineRequest, CreateRunRequest},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use cloudlease_core::time::UnixMillis;
use std::time::Duration;
use thiserror::Error;

const RUNNER: &str = "/usr/local/sbin/cloudlease-github-runner";

/// A single runner with a route-specific lifetime and budget
pub fn build_run_request(
    _config: &GithubActionsConfig,
    matched: &MatchedJob,
    class: &ClassName,
    attempt: u16,
    now: UnixMillis,
) -> CreateRunRequest {
    let lifetime = Duration::from_secs(u64::from(matched.route.max_job_minutes.get()) * 60);
    CreateRunRequest {
        request_id: job_run_request_id(&matched.repo, matched.job_id, class, attempt),
        name: job_run_name(&matched.repo, matched.job_id),
        class: class.clone(),
        max_machines: 1,
        deadline_at: Timestamp(now.saturating_add(lifetime)),
        spend_cap_cents: matched.route.spend_cap_cents,
    }
}

/// Why the runner cannot boot on this provider
#[derive(Debug, Error)]
pub enum BootPayloadError {
    /// Boot files or commands exceed machine limits
    #[error(transparent)]
    Payload(#[from] TrustedBootError),
    /// Rendered data exceeds provider limits
    #[error(transparent)]
    Size(#[from] BootError),
}

/// Consumes the one-use JIT data. The returned boot files contain a secret
/// and must never be logged
pub fn build_machine_request(
    config: &GithubActionsConfig,
    matched: &MatchedJob,
    jit_config: EncodedJitConfig,
    provider: &ProviderClass,
) -> Result<CreateMachineRequest, BootPayloadError> {
    let boot = BootPayload {
        prepare: matched.route.prepare,
        files: vec![
            BootFile {
                path: "/etc/cloudlease/github-jit.b64".into(),
                mode: "0600".into(),
                content: jit_config.0,
            },
            BootFile {
                path: RUNNER.into(),
                mode: "0755".into(),
                content: include_str!("../../boot/github-runner.sh").into(),
            },
        ],
        run: vec![vec![
            RUNNER.into(),
            config.runner_version.to_string(),
            config.runner_sha256_x64.to_string(),
            config
                .runner_sha256_arm64
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
            STANDARD.encode(
                serde_json::to_vec(&(
                    &config.allowed_repos,
                    &config.allowed_actors,
                    &config.required_pr_label,
                    &config.allowed_events,
                    config.allowed_push_refs.as_deref().unwrap_or_default(),
                ))
                .expect("string lists serialize"),
            ),
        ]],
    };
    let trusted = TrustedBoot::new(boot.clone())?;
    let script = check_fits(&trusted, &config.api_base, provider.machine_report())?;
    provider.check_user_data(&script)?;
    Ok(CreateMachineRequest {
        request_id: job_request_id(&matched.repo, matched.job_id),
        hostname: runner_hostname(matched.job_id),
        boot,
        min_runtime_secs: None,
    })
}
