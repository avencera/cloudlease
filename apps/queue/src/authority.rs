//! The three separate authorities that guard the gateway
//!
//! The admin and operator credentials are deployment secrets the gateway can
//! verify by itself. The worker credential is queue-scoped and only its SHA-256
//! verifier exists, inside the queue's Durable Object, so the gateway forwards
//! an unrecognized credential for the object to check. No credential is ever
//! logged or persisted in plaintext.
//!
//! Every deployment secret is read under its `CLOUDLEASE_*` name first and under
//! the `CLOUDECK_*` name it had before the move second, so a deployment can keep
//! its existing secrets while it renames them.

use cloudlease_queue::{WorkAction, WorkerCredential, WorkerCredentialHash, WorkerId};
use thiserror::Error;
use worker::Env;

/// A deployment secret or variable, read under its current name and then its CloudDeck name
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    /// The current `CLOUDLEASE_*` name
    pub name: &'static str,
    /// The `CLOUDECK_*` name read when the current one is not set
    pub legacy: &'static str,
}

impl Binding {
    /// Reads a secret, or a plain variable of the same name as local tests bind them
    #[must_use]
    pub fn read(self, env: &Env) -> Option<String> {
        [self.name, self.legacy].into_iter().find_map(|name| {
            env.secret(name)
                .map(|value| value.to_string())
                .or_else(|_| env.var(name).map(|value| value.to_string()))
                .ok()
        })
    }
}

/// Deployment secret that authorizes queue initialization
pub const ADMIN_TOKEN_BINDING: Binding = Binding {
    name: "CLOUDLEASE_ADMIN_TOKEN",
    legacy: "CLOUDECK_ADMIN_TOKEN",
};
/// Deployment secret that authorizes operator inspection and intervention
pub const OPERATOR_TOKEN_BINDING: Binding = Binding {
    name: "CLOUDLEASE_OPERATOR_TOKEN",
    legacy: "CLOUDECK_OPERATOR_TOKEN",
};
/// Deployment secret used only for managed worker bootstrap signatures
pub const BOOTSTRAP_SIGNING_KEY_BINDING: Binding = Binding {
    name: "CLOUDLEASE_BOOTSTRAP_SIGNING_KEY",
    legacy: "CLOUDECK_BOOTSTRAP_SIGNING_KEY",
};
/// The public HTTPS origin managed workers bootstrap from
pub const PUBLIC_URL_BINDING: Binding = Binding {
    name: "CLOUDLEASE_PUBLIC_URL",
    legacy: "CLOUDECK_PUBLIC_URL",
};
/// The base URL of the external Modal adapter
pub const MODAL_PROVIDER_URL_BINDING: Binding = Binding {
    name: "CLOUDLEASE_MODAL_PROVIDER_URL",
    legacy: "CLOUDECK_MODAL_PROVIDER_URL",
};
/// The bearer token the external Modal adapter accepts
pub const MODAL_PROVIDER_TOKEN_BINDING: Binding = Binding {
    name: "CLOUDLEASE_MODAL_PROVIDER_TOKEN",
    legacy: "CLOUDECK_MODAL_PROVIDER_TOKEN",
};
/// Internal header carrying the authority the gateway proved
pub const AUTHORITY_HEADER: &str = "x-cloudlease-authority";

/// What the gateway proved about a presented credential
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayAuthority {
    /// The credential matched the deployment admin secret
    Admin,
    /// The credential matched the deployment operator secret
    Operator,
    /// A credential was presented that only the queue object can verify
    Unproven,
    /// No usable credential was presented
    Anonymous,
}

impl GatewayAuthority {
    /// Returns the stable internal header value
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Operator => "operator",
            Self::Unproven => "unproven",
            Self::Anonymous => "anonymous",
        }
    }

    /// Parses an internal header value
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "admin" => Self::Admin,
            "operator" => Self::Operator,
            "unproven" => Self::Unproven,
            _ => Self::Anonymous,
        }
    }
}

/// Authority a queue Durable Object accepted for one request
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueAuthority {
    /// Deployment administrator
    Admin,
    /// Deployment operator
    Operator,
    /// Holder of this queue's worker credential under the current verifier
    Worker(WorkerCredentialHash),
    /// Managed pool worker bound to one exact identity
    ManagedWorker {
        /// Worker-specific runtime credential verifier
        credential_hash: WorkerCredentialHash,
        /// Only worker identity this credential may operate
        worker_id: WorkerId,
    },
}

impl QueueAuthority {
    /// Returns whether this authority may run operator-only actions
    #[must_use]
    pub const fn is_operator(&self) -> bool {
        matches!(self, Self::Operator)
    }

    /// Returns the verifier generation proven for a worker request
    #[must_use]
    pub const fn worker_credential_hash(&self) -> Option<WorkerCredentialHash> {
        match self {
            Self::Worker(hash) => Some(*hash),
            Self::ManagedWorker {
                credential_hash, ..
            } => Some(*credential_hash),
            Self::Admin | Self::Operator => None,
        }
    }

    /// Returns the required worker identity for managed authority
    #[must_use]
    pub fn managed_worker_id(&self) -> Option<&WorkerId> {
        match self {
            Self::ManagedWorker { worker_id, .. } => Some(worker_id),
            Self::Admin | Self::Operator | Self::Worker(_) => None,
        }
    }
}

/// Verifiers for the two deployment-wide authorities
pub struct DeploymentAuthorities {
    admin: WorkerCredentialHash,
    operator: WorkerCredentialHash,
}

impl DeploymentAuthorities {
    /// Builds the verifiers from the configured deployment secrets
    ///
    /// The two secrets must differ so that operator authority never implies
    /// administrator authority.
    pub fn new(admin: &str, operator: &str) -> Result<Self, AuthorityError> {
        let admin = WorkerCredential::parse(admin)
            .map_err(|_| AuthorityError::Malformed(ADMIN_TOKEN_BINDING.name))?
            .hash();
        let operator = WorkerCredential::parse(operator)
            .map_err(|_| AuthorityError::Malformed(OPERATOR_TOKEN_BINDING.name))?
            .hash();
        if admin == operator {
            return Err(AuthorityError::Indistinct);
        }
        Ok(Self { admin, operator })
    }

    /// Classifies a presented credential without revealing which secret matched
    #[must_use]
    pub fn classify(&self, presented: Option<&WorkerCredential>) -> GatewayAuthority {
        let Some(credential) = presented else {
            return GatewayAuthority::Anonymous;
        };
        if self.admin.verifies(credential) {
            return GatewayAuthority::Admin;
        }
        if self.operator.verifies(credential) {
            return GatewayAuthority::Operator;
        }
        GatewayAuthority::Unproven
    }
}

/// Returns whether an action requires operator authority
///
/// Inspection beyond the aggregate summary and every intervention in a running
/// queue belong to an operator rather than to a worker holding the queue
/// credential.
#[must_use]
pub const fn requires_operator(action: &WorkAction) -> bool {
    matches!(
        action,
        WorkAction::WorkerSummaries(_)
            | WorkAction::QueueControls(_)
            | WorkAction::QueueClaimControl(_)
            | WorkAction::UnitSummaries(_)
            | WorkAction::UnitResults(_)
            | WorkAction::UnitInspection(_)
            | WorkAction::WorkerLogs(_)
            | WorkAction::Cancel(_)
            | WorkAction::Requeue(_)
            | WorkAction::SetMaxActiveLeases(_)
            | WorkAction::SetQueueClaimMode(_)
    )
}

/// Extracts a bearer credential from an `Authorization` header value
#[must_use]
pub fn bearer_credential(header: Option<&str>) -> Option<WorkerCredential> {
    WorkerCredential::parse(header?.strip_prefix("Bearer ")?).ok()
}

/// The deployment's authority configuration is missing or unusable
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum AuthorityError {
    /// A required secret binding is absent
    #[error("{0} is not configured")]
    Missing(&'static str),
    /// A secret does not meet the credential format
    #[error("{0} must contain 32 to 256 visible ASCII bytes")]
    Malformed(&'static str),
    /// The admin and operator secrets are the same value
    #[error("CLOUDLEASE_ADMIN_TOKEN and CLOUDLEASE_OPERATOR_TOKEN must differ")]
    Indistinct,
}

#[cfg(test)]
mod tests {
    use cloudlease_queue::{
        CancelQueueRequest, ClaimWorkRequest, MutationId, QueueSummaryRequest, WorkAction,
        WorkQueueId, WorkerCredential, WorkerId,
    };

    use super::{
        AuthorityError, DeploymentAuthorities, GatewayAuthority, bearer_credential,
        requires_operator,
    };

    fn queue_id() -> WorkQueueId {
        "01912345-6789-7abc-8def-0123456789ab".parse().unwrap()
    }

    fn mutation_id() -> MutationId {
        "01912345-6789-7abc-8def-0123456789ac".parse().unwrap()
    }

    #[test]
    fn classification_separates_the_three_authorities() {
        let admin = WorkerCredential::generate().unwrap();
        let operator = WorkerCredential::generate().unwrap();
        let worker = WorkerCredential::generate().unwrap();
        let authorities = DeploymentAuthorities::new(admin.expose(), operator.expose()).unwrap();

        assert_eq!(authorities.classify(Some(&admin)), GatewayAuthority::Admin);
        assert_eq!(
            authorities.classify(Some(&operator)),
            GatewayAuthority::Operator
        );
        assert_eq!(
            authorities.classify(Some(&worker)),
            GatewayAuthority::Unproven
        );
        assert_eq!(authorities.classify(None), GatewayAuthority::Anonymous);
    }

    #[test]
    fn deployment_secrets_must_be_distinct_and_well_formed() {
        let shared = WorkerCredential::generate().unwrap();

        assert!(matches!(
            DeploymentAuthorities::new(shared.expose(), shared.expose()),
            Err(AuthorityError::Indistinct)
        ));
        assert!(DeploymentAuthorities::new("short", shared.expose()).is_err());
    }

    #[test]
    fn only_intervention_and_deep_inspection_need_an_operator() {
        let worker_action = WorkAction::Claim(ClaimWorkRequest {
            queue_id: queue_id(),
            worker_id: WorkerId::new("worker-a").unwrap(),
            mutation_id: mutation_id(),
        });
        let summary = WorkAction::QueueSummary(QueueSummaryRequest {
            queue_id: queue_id(),
        });
        let cancel = WorkAction::Cancel(CancelQueueRequest {
            queue_id: queue_id(),
            mutation_id: mutation_id(),
        });

        assert!(!requires_operator(&worker_action));
        assert!(!requires_operator(&summary));
        assert!(requires_operator(&cancel));
    }

    #[test]
    fn bearer_parsing_requires_the_scheme_and_a_usable_credential() {
        let credential = WorkerCredential::generate().unwrap();
        let header = format!("Bearer {}", credential.expose());

        assert!(bearer_credential(Some(&header)).is_some());
        assert!(bearer_credential(Some(credential.expose())).is_none());
        assert!(bearer_credential(Some("Bearer short")).is_none());
        assert!(bearer_credential(None).is_none());
    }
}
