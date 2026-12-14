//! GitHub REST transport with errors that contain no request or response data

use cloudlease_core::time::UnixMillis;
use cloudlease_machines::github::{
    auth::{
        GithubApiToken, GithubCredentials, JitConfigRequest, JitConfigResponse, WorkflowJobStatus,
        body_retry_delay, installation_token_request, retry_delay, sign_app_jwt,
    },
    jobs::Deletion,
    policy::{PullRequestDetails, WorkflowRunDetails},
    types::{InstallationId, PullRequestNumber, RepoSlug, WorkflowJobId, WorkflowRunId},
};
use cloudlease_worker::runtime::now;
use serde::{Deserialize, de::DeserializeOwned};
use std::{cell::RefCell, collections::BTreeMap, num::NonZeroU64, time::Duration};
use worker::{Fetch, Headers, Method, Request, RequestInit, RequestRedirect, Response};

pub(super) struct GithubClient<'a> {
    base: &'a str,
    tokens: RefCell<BTreeMap<RepoSlug, GithubApiToken>>,
}
impl<'a> GithubClient<'a> {
    pub fn new(base: &'a str) -> Self {
        Self {
            base,
            tokens: RefCell::default(),
        }
    }
}

#[derive(Debug)]
pub(super) enum GithubClientError {
    Transient(Duration),
    Auth(u16),
    Http(u16),
    InvalidResponse,
    Setup,
}
use GithubClientError::{Setup, Transient};
impl GithubClientError {
    pub fn is_auth(&self) -> bool {
        matches!(self, Self::Auth(_) | Self::Setup)
    }

    pub fn description(&self) -> String {
        match self {
            Self::Auth(status) | Self::Http(status) => format!("HTTP {status}"),
            Self::InvalidResponse => "invalid response".into(),
            Self::Setup => "invalid request or credentials".into(),
            Self::Transient(delay) => format!("retry after {delay:?}"),
        }
    }
}

#[derive(Deserialize)]
struct InstallationToken {
    token: String,
}

fn transient() -> GithubClientError {
    Transient(Duration::from_secs(30))
}

impl GithubClient<'_> {
    async fn send(
        &self,
        token: &str,
        path: &str,
        body: Option<String>,
        method: Method,
    ) -> Result<Response, GithubClientError> {
        let headers = Headers::new();
        for (key, value) in [
            ("Accept", "application/vnd.github+json"),
            ("X-GitHub-Api-Version", "2022-11-28"),
            ("User-Agent", "cloudlease-machines"),
            ("Authorization", &format!("Bearer {token}")),
        ] {
            headers.set(key, value).map_err(|_| Setup)?;
        }
        let mut init = RequestInit::new();
        if let Some(json) = body {
            headers
                .set("Content-Type", "application/json")
                .map_err(|_| Setup)?;
            init.with_body(Some(json.into()));
        }
        init.with_method(method)
            .with_headers(headers)
            .with_redirect(RequestRedirect::Manual);
        let request =
            Request::new_with_init(&format!("{}{path}", self.base), &init).map_err(|_| Setup)?;
        let mut response = Fetch::Request(request)
            .send()
            .await
            .map_err(|_| transient())?;
        let status = response.status_code();
        let header = |name| response.headers().get(name).ok().flatten();
        if let Some(delay) = retry_delay(
            status,
            header("retry-after").as_deref(),
            header("x-ratelimit-remaining").as_deref(),
            header("x-ratelimit-reset").as_deref(),
            now(),
        ) {
            return Err(Transient(delay));
        }
        if status == 403 {
            let data = response.bytes().await.map_err(|_| transient())?;
            if let Some(delay) = body_retry_delay(status, &data) {
                return Err(Transient(delay));
            }
            return Err(GithubClientError::Auth(status));
        }
        Ok(response)
    }

    async fn request<T: DeserializeOwned>(
        &self,
        token: &str,
        path: &str,
        body: Option<String>,
    ) -> Result<T, GithubClientError> {
        let method = if body.is_some() {
            Method::Post
        } else {
            Method::Get
        };
        let mut response = self.send(token, path, body, method).await?;
        let status = response.status_code();
        if !(200..300).contains(&status) {
            return Err(match status {
                401 | 403 | 404 => GithubClientError::Auth(status),
                _ => GithubClientError::Http(status),
            });
        }
        let data = response.bytes().await.map_err(|_| transient())?;
        serde_json::from_slice(&data).map_err(|_| GithubClientError::InvalidResponse)
    }

    pub async fn find_runner_by_name(
        &self,
        token: &GithubApiToken,
        repo: &RepoSlug,
        name: &str,
    ) -> Result<Option<NonZeroU64>, GithubClientError> {
        #[derive(Deserialize)]
        struct List {
            runners: Vec<Runner>,
        }
        #[derive(Deserialize)]
        struct Runner {
            id: NonZeroU64,
            name: String,
        }
        let list: List = self
            .request(
                token.expose(),
                &format!("/repos/{repo}/actions/runners?name={name}"),
                None,
            )
            .await?;
        Ok(list
            .runners
            .into_iter()
            .find(|r| r.name == name)
            .map(|r| r.id))
    }

    pub async fn delete_runner(
        &self,
        token: &GithubApiToken,
        repo: &RepoSlug,
        id: NonZeroU64,
    ) -> Result<Deletion, GithubClientError> {
        let status = self
            .send(
                token.expose(),
                &format!("/repos/{repo}/actions/runners/{id}"),
                None,
                Method::Delete,
            )
            .await?
            .status_code();
        Deletion::from_status(status).ok_or(match status {
            401 | 403 => GithubClientError::Auth(status),
            _ => GithubClientError::Http(status),
        })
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
                if let Some(token) = self.tokens.borrow().get(repo) {
                    return Ok(token.clone());
                }
                let id = installation_id.ok_or(Setup)?;
                let jwt = sign_app_jwt(*app_id, private_key, now).map_err(|_| Setup)?;
                let body =
                    serde_json::to_string(&installation_token_request(repo)).map_err(|_| Setup)?;
                let response: InstallationToken = self
                    .request(
                        &jwt,
                        &format!("/app/installations/{id}/access_tokens"),
                        Some(body),
                    )
                    .await?;
                let token = GithubApiToken::parse(&response.token).map_err(|_| Setup)?;
                self.tokens.borrow_mut().insert(repo.clone(), token.clone());
                Ok(token)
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
        let body = serde_json::to_string(req).map_err(|_| Setup)?;
        self.request(
            token.expose(),
            &format!("/repos/{repo}/actions/runners/generate-jitconfig"),
            Some(body),
        )
        .await
    }
}
