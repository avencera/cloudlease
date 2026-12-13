//! GitHub REST transport with errors that contain no request or response data

use cloudlease_core::time::UnixMillis;
use cloudlease_machines::github::{
    auth::{
        GithubApiToken, GithubCredentials, JitConfigRequest, JitConfigResponse, WorkflowJobStatus,
        installation_token_request, sign_app_jwt,
    },
    policy::{PullRequestDetails, WorkflowRunDetails},
    types::{InstallationId, PullRequestNumber, RepoSlug, WorkflowJobId, WorkflowRunId},
};
use serde::{Deserialize, de::DeserializeOwned};
use worker::{Fetch, Headers, Method, Request, RequestInit, RequestRedirect};

pub(super) struct GithubClient<'a>(pub &'a str);

pub(super) enum GithubClientError {
    Transient,
    Permanent,
}
use GithubClientError::{Permanent, Transient};

#[derive(Deserialize)]
struct InstallationToken {
    token: String,
}

impl GithubClient<'_> {
    async fn request<T: DeserializeOwned>(
        &self,
        token: &str,
        path: &str,
        body: Option<String>,
    ) -> Result<T, GithubClientError> {
        let headers = Headers::new();
        for (key, value) in [
            ("Accept", "application/vnd.github+json"),
            ("X-GitHub-Api-Version", "2022-11-28"),
            ("User-Agent", "cloudlease-machines"),
            ("Authorization", &format!("Bearer {token}")),
        ] {
            headers.set(key, value).map_err(|_| Permanent)?;
        }
        let mut init = RequestInit::new();
        if let Some(json) = body {
            headers
                .set("Content-Type", "application/json")
                .map_err(|_| Permanent)?;
            init.with_method(Method::Post).with_body(Some(json.into()));
        }
        init.with_headers(headers)
            .with_redirect(RequestRedirect::Manual);
        let request =
            Request::new_with_init(&format!("{}{path}", self.0), &init).map_err(|_| Permanent)?;
        let mut response = Fetch::Request(request)
            .send()
            .await
            .map_err(|_| Transient)?;
        match response.status_code() {
            200..=299 => {
                let data = response.bytes().await.map_err(|_| Transient)?;
                serde_json::from_slice(&data).map_err(|_| Permanent)
            }
            429 | 500..=599 => Err(Transient),
            _ => Err(Permanent),
        }
    }

    pub async fn resolve_token(
        &self,
        creds: &GithubCredentials,
        repo: &RepoSlug,
        installation_id: Option<InstallationId>,
        now: UnixMillis,
    ) -> Result<GithubApiToken, GithubClientError> {
        match creds {
            GithubCredentials::Token(token) => Ok(token.clone()),
            GithubCredentials::App {
                app_id,
                private_key,
            } => {
                let id = installation_id.ok_or(Permanent)?;
                let jwt = sign_app_jwt(*app_id, private_key, now).map_err(|_| Permanent)?;
                let body = serde_json::to_string(&installation_token_request(repo))
                    .map_err(|_| Permanent)?;
                let response: InstallationToken = self
                    .request(
                        &jwt,
                        &format!("/app/installations/{id}/access_tokens"),
                        Some(body),
                    )
                    .await?;
                GithubApiToken::parse(&response.token).map_err(|_| Permanent)
            }
        }
    }

    pub async fn get_workflow_run(
        &self,
        token: &GithubApiToken,
        repo: &RepoSlug,
        id: WorkflowRunId,
    ) -> Result<WorkflowRunDetails, GithubClientError> {
        self.request(
            token.expose(),
            &format!("/repos/{repo}/actions/runs/{id}"),
            None,
        )
        .await
    }
    pub async fn get_pull_request(
        &self,
        token: &GithubApiToken,
        repo: &RepoSlug,
        id: PullRequestNumber,
    ) -> Result<PullRequestDetails, GithubClientError> {
        self.request(token.expose(), &format!("/repos/{repo}/pulls/{id}"), None)
            .await
    }
    pub async fn get_workflow_job(
        &self,
        token: &GithubApiToken,
        repo: &RepoSlug,
        id: WorkflowJobId,
    ) -> Result<WorkflowJobStatus, GithubClientError> {
        self.request(
            token.expose(),
            &format!("/repos/{repo}/actions/jobs/{id}"),
            None,
        )
        .await
    }
    pub async fn generate_jit_config(
        &self,
        token: &GithubApiToken,
        repo: &RepoSlug,
        req: &JitConfigRequest,
    ) -> Result<JitConfigResponse, GithubClientError> {
        let body = serde_json::to_string(req).map_err(|_| Permanent)?;
        self.request(
            token.expose(),
            &format!("/repos/{repo}/actions/runners/generate-jitconfig"),
            Some(body),
        )
        .await
    }
}
