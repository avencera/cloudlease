//! Modal workers through the external command-only adapter
//!
//! The adapter answers four operations at `CLOUDLEASE_MODAL_PROVIDER_URL`, each a `POST` of
//! JSON with `Authorization: Bearer <CLOUDLEASE_MODAL_PROVIDER_TOKEN>`: `ensure_worker`,
//! `inspect_worker`, `terminate_worker` and `prove_absence`. Every call is idempotent for one
//! launch ID, so a retried call after a lost answer recovers the same sandbox.

use cloudlease_queue::{
    EnsureWorkerRequest, EnsureWorkerResponse, InspectWorkerRequest, InspectWorkerResponse,
    ManagedWorkerLifecycle, ProveAbsenceRequest, ProveAbsenceResponse, ProviderResourceId,
    ProviderWorkerState, ProviderWorkerTarget, TerminateWorkerRequest, TerminateWorkerResponse,
};
use serde::{Serialize, de::DeserializeOwned};
use worker::{
    Fetch, Headers, Method, Request, RequestInit, RequestRedirect, wasm_bindgen::JsValue,
};

use super::{
    ManagedWorkerPoolDurableObject, ReconcileError, ReconcileResult,
    decide::{interruption_failure, managed_failure, provider_http_failure},
    state::{PoolRow, PoolWorkerRow, stored_draining},
};
use crate::{
    authority::{MODAL_PROVIDER_TOKEN_BINDING, MODAL_PROVIDER_URL_BINDING},
    unix_seconds,
    wire::ManagedWorkerActivity,
};

const MAX_PROVIDER_RESPONSE_BYTES: usize = 64 * 1024;

/// The adapter's base URL and token
pub(super) struct ModalCredentials {
    base_url: String,
    token: String,
}

/// A Modal adapter setting that is missing or unusable
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(super) enum ModalBindingError {
    #[error("{0} is not configured")]
    Missing(&'static str),
    #[error("{0} is not valid HTTPS")]
    InvalidUrl(&'static str),
}

impl ModalCredentials {
    pub(super) fn from_values(
        base_url: Option<String>,
        token: Option<String>,
    ) -> Result<Self, ModalBindingError> {
        let token = token.ok_or(ModalBindingError::Missing(
            MODAL_PROVIDER_TOKEN_BINDING.name,
        ))?;
        let base_url =
            base_url.ok_or(ModalBindingError::Missing(MODAL_PROVIDER_URL_BINDING.name))?;
        if !base_url.starts_with("https://") || base_url.len() > 2000 {
            return Err(ModalBindingError::InvalidUrl(
                MODAL_PROVIDER_URL_BINDING.name,
            ));
        }
        Ok(Self { base_url, token })
    }
}

impl ManagedWorkerPoolDurableObject {
    pub(super) async fn reconcile_modal_worker(
        &self,
        pool: &mut PoolRow,
        row: &mut PoolWorkerRow,
        activity: Option<&ManagedWorkerActivity>,
    ) -> ReconcileResult<()> {
        match &row.worker.lifecycle {
            ManagedWorkerLifecycle::Requested => {
                if pool.draining {
                    self.prove_modal_absence(pool, row, None).await?;
                } else {
                    row.worker.lifecycle = ManagedWorkerLifecycle::Launching {
                        provider_resource_id: None,
                    };
                }
            }
            // a create whose answer was lost or refused may still have landed, so find it by
            // name before asking for an absence proof. A failed ensure is settled this way even
            // while the pool runs: the adapter fences a launch whose create it may have
            // submitted, so the same launch could never create again, and once this one is
            // proven absent the slot relaunches under a new identity
            ManagedWorkerLifecycle::Launching {
                provider_resource_id: None,
            }
            | ManagedWorkerLifecycle::Failed {
                provider_resource_id: None,
                ..
            } if pool.draining
                || matches!(row.worker.lifecycle, ManagedWorkerLifecycle::Failed { .. }) =>
            {
                let observation = self.inspect_modal(pool, row, None).await?;
                match observation.provider_resource_id {
                    Some(provider_resource_id) if pool.draining => {
                        row.worker.lifecycle = ManagedWorkerLifecycle::Terminating {
                            provider_resource_id,
                        };
                    }
                    // the create landed, under this launch's claims, so the slot keeps it
                    Some(provider_resource_id) => {
                        row.worker.lifecycle = ManagedWorkerLifecycle::Launching {
                            provider_resource_id: Some(provider_resource_id),
                        };
                    }
                    None if observation.state == ProviderWorkerState::Absent => {
                        self.prove_modal_absence(pool, row, None).await?;
                    }
                    None => {
                        return Err(worker::Error::RustError(
                            "provider observation omitted an existing resource id".to_owned(),
                        )
                        .into());
                    }
                }
            }
            ManagedWorkerLifecycle::Launching {
                provider_resource_id: None,
            } => self.ensure_modal_worker(pool, row).await?,
            ManagedWorkerLifecycle::Launching {
                provider_resource_id: Some(provider_resource_id),
            } => {
                let provider_resource_id = provider_resource_id.clone();
                let observation = self
                    .inspect_modal(pool, row, Some(provider_resource_id.clone()))
                    .await?;
                record_interruption(pool, row, &observation);
                if pool.draining
                    || observation.state != ProviderWorkerState::Active
                    || row
                        .bootstrap_claims
                        .as_ref()
                        .is_some_and(|claims| !claims.is_live_at(unix_seconds()))
                    || matches!(activity, Some(ManagedWorkerActivity::ClaimsClosed { .. }))
                {
                    row.worker.lifecycle = ManagedWorkerLifecycle::Terminating {
                        provider_resource_id,
                    };
                } else if !matches!(
                    activity,
                    None | Some(ManagedWorkerActivity::PendingBootstrap)
                ) {
                    row.worker.lifecycle = ManagedWorkerLifecycle::Active {
                        provider_resource_id,
                        authenticated_at_unix_seconds: unix_seconds(),
                    };
                }
            }
            ManagedWorkerLifecycle::Active {
                provider_resource_id,
                ..
            } => {
                let provider_resource_id = provider_resource_id.clone();
                let observation = self
                    .inspect_modal(pool, row, Some(provider_resource_id.clone()))
                    .await?;
                record_interruption(pool, row, &observation);
                if pool.draining
                    || observation.state != ProviderWorkerState::Active
                    || matches!(activity, Some(ManagedWorkerActivity::ClaimsClosed { .. }))
                {
                    row.worker.lifecycle = ManagedWorkerLifecycle::Draining {
                        provider_resource_id,
                    };
                }
            }
            ManagedWorkerLifecycle::Draining {
                provider_resource_id,
            } => {
                row.worker.lifecycle = ManagedWorkerLifecycle::Terminating {
                    provider_resource_id: provider_resource_id.clone(),
                };
            }
            ManagedWorkerLifecycle::Terminating {
                provider_resource_id,
            } => {
                let provider_resource_id = provider_resource_id.clone();
                self.modal_call::<_, TerminateWorkerResponse>(
                    "/v1/terminate_worker",
                    &TerminateWorkerRequest {
                        provider_resource_id: provider_resource_id.clone(),
                    },
                )
                .await?;
                self.prove_modal_absence(pool, row, Some(provider_resource_id))
                    .await?;
            }
            ManagedWorkerLifecycle::Failed {
                failure,
                provider_resource_id,
            } if failure.retryable => {
                row.worker.lifecycle = ManagedWorkerLifecycle::Launching {
                    provider_resource_id: provider_resource_id.clone(),
                };
            }
            ManagedWorkerLifecycle::Failed {
                provider_resource_id: Some(provider_resource_id),
                ..
            } if pool.draining => {
                row.worker.lifecycle = ManagedWorkerLifecycle::Terminating {
                    provider_resource_id: provider_resource_id.clone(),
                };
            }
            ManagedWorkerLifecycle::Failed { .. } | ManagedWorkerLifecycle::Absent { .. } => {}
        }
        Ok(())
    }

    async fn ensure_modal_worker(
        &self,
        pool: &mut PoolRow,
        row: &mut PoolWorkerRow,
    ) -> ReconcileResult<()> {
        let (claims, token) = self.prepare_bootstrap(pool, row).await?;
        if stored_draining(&self.state.storage().sql())? {
            // the pool was cancelled while this pass waited; the draining pass settles the slot
            pool.draining = true;
            return Ok(());
        }
        let response = self
            .modal_call::<_, EnsureWorkerResponse>(
                "/v1/ensure_worker",
                &EnsureWorkerRequest {
                    pool: pool.initialization.pool.clone(),
                    profile: pool.initialization.profile.clone(),
                    bootstrap_claims: claims,
                    bootstrap_token: token.expose().to_owned(),
                    bootstrap_url: pool.initialization.bootstrap_url.clone(),
                },
            )
            .await?;
        row.worker.lifecycle = ManagedWorkerLifecycle::Launching {
            provider_resource_id: Some(response.provider_resource_id),
        };
        Ok(())
    }

    async fn inspect_modal(
        &self,
        pool: &PoolRow,
        row: &PoolWorkerRow,
        provider_resource_id: Option<ProviderResourceId>,
    ) -> ReconcileResult<InspectWorkerResponse> {
        self.modal_call(
            "/v1/inspect_worker",
            &InspectWorkerRequest {
                target: ProviderWorkerTarget {
                    launch_id: row.worker.launch_id.clone(),
                    provider_resource_id,
                },
                profile: pool.initialization.profile.clone(),
            },
        )
        .await
    }

    /// Asks the adapter to prove the sandbox gone, then revokes the worker's credential
    async fn prove_modal_absence(
        &self,
        pool: &PoolRow,
        row: &mut PoolWorkerRow,
        provider_resource_id: Option<ProviderResourceId>,
    ) -> ReconcileResult<()> {
        let absence = self
            .modal_call::<_, ProveAbsenceResponse>(
                "/v1/prove_absence",
                &ProveAbsenceRequest {
                    target: ProviderWorkerTarget {
                        launch_id: row.worker.launch_id.clone(),
                        provider_resource_id,
                    },
                    profile: pool.initialization.profile.clone(),
                },
            )
            .await?;
        self.revoke_managed_worker(row).await?;
        row.worker.lifecycle = ManagedWorkerLifecycle::Absent {
            proof: absence.proof,
        };
        Ok(())
    }

    async fn modal_call<T: Serialize, R: DeserializeOwned>(
        &self,
        path: &str,
        request: &T,
    ) -> ReconcileResult<R> {
        let body = serde_json::to_string(request)
            .map_err(|error| worker::Error::RustError(error.to_string()))?;
        let credentials = ModalCredentials::from_values(
            MODAL_PROVIDER_URL_BINDING.read(&self.env),
            MODAL_PROVIDER_TOKEN_BINDING.read(&self.env),
        )
        .map_err(|error| worker::Error::RustError(error.to_string()))?;
        let headers = Headers::new();
        headers.set("content-type", "application/json")?;
        headers.set("authorization", &format!("Bearer {}", credentials.token))?;
        let mut init = RequestInit::new();
        // a redirect must not carry the adapter token elsewhere, so a 3xx is an uncertain
        // answer the slot retries
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_redirect(RequestRedirect::Manual)
            .with_body(Some(JsValue::from_str(&body)));
        let base_url = credentials.base_url.trim_end_matches('/');
        let request = Request::new_with_init(&format!("{base_url}{path}"), &init)?;
        let mut response = Fetch::Request(request).send().await.map_err(|_| {
            ReconcileError::Provider(managed_failure(
                "provider_unavailable",
                "managed provider request outcome is uncertain",
                true,
            ))
        })?;
        let status = response.status_code();
        if status >= 300 {
            return Err(ReconcileError::Provider(provider_http_failure(status)));
        }
        let body = response.text().await.map_err(|_| {
            ReconcileError::Provider(managed_failure(
                "provider_unavailable",
                "managed provider response outcome is uncertain",
                true,
            ))
        })?;
        if body.len() > MAX_PROVIDER_RESPONSE_BYTES {
            return Err(ReconcileError::Provider(managed_failure(
                "provider_contract",
                "managed provider response exceeded its bound",
                false,
            )));
        }
        serde_json::from_str(&body).map_err(|_| {
            ReconcileError::Provider(managed_failure(
                "provider_contract",
                "managed provider response is invalid",
                false,
            ))
        })
    }
}

fn record_interruption(
    pool: &mut PoolRow,
    row: &mut PoolWorkerRow,
    observation: &InspectWorkerResponse,
) {
    let Some(failure) = interruption_failure(observation) else {
        return;
    };
    super::count_interruption(pool, row, failure);
}

#[cfg(test)]
mod tests {
    use super::{ModalBindingError, ModalCredentials};

    #[test]
    fn modal_credentials_require_both_bindings_and_https() {
        assert!(matches!(
            ModalCredentials::from_values(None, Some("token".to_owned())),
            Err(ModalBindingError::Missing("CLOUDLEASE_MODAL_PROVIDER_URL"))
        ));
        assert!(matches!(
            ModalCredentials::from_values(Some("https://modal.example".to_owned()), None),
            Err(ModalBindingError::Missing(
                "CLOUDLEASE_MODAL_PROVIDER_TOKEN"
            ))
        ));
        assert!(matches!(
            ModalCredentials::from_values(
                Some("http://modal.example".to_owned()),
                Some("token".to_owned())
            ),
            Err(ModalBindingError::InvalidUrl(
                "CLOUDLEASE_MODAL_PROVIDER_URL"
            ))
        ));
        let credentials = ModalCredentials::from_values(
            Some("https://modal.example".to_owned()),
            Some("token".to_owned()),
        )
        .unwrap();
        assert_eq!(credentials.base_url, "https://modal.example");
    }
}
