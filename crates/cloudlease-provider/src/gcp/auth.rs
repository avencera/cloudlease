//! Service account keys and the RS256 JWT bearer grant for the Compute Engine API
//!
//! A [`GcpServiceAccountKey`] is parsed once from the JSON key file Google issues, and its
//! private key never appears in debug output. The client signs a short JWT assertion with
//! it ([RFC 7523](https://www.rfc-editor.org/rfc/rfc7523)) and trades it at the OAuth2 token
//! endpoint for a bearer token scoped to Compute Engine only.
//!
//! Signing uses the pure-Rust `rsa` crate, whose modular exponentiation is constant time,
//! so the same code runs natively and inside a Worker.

use std::fmt;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rsa::{
    pkcs1v15::SigningKey,
    pkcs8::DecodePrivateKey,
    sha2::Sha256,
    signature::{SignatureEncoding, Signer},
    traits::PublicKeyParts,
};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    error::{ProviderError, ProviderResult},
    validated::validated,
};

/// The OAuth2 token endpoint every Google service account key names
pub const DEFAULT_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";

/// The only OAuth2 scope the client asks for
pub const COMPUTE_SCOPE: &str = "https://www.googleapis.com/auth/compute";

/// How long a signed assertion is valid, the most Google accepts
pub const ASSERTION_LIFETIME_SECS: u64 = 3_600;

// Google issues 2048-bit keys; anything shorter is refused rather than signed with
const MIN_KEY_BITS: usize = 2_048;

const SERVICE_ACCOUNT_DOMAIN: &str = ".iam.gserviceaccount.com";

validated!(
    /// A Google Cloud project ID, such as `my-project-123456`: 6 to 30 lowercase letters,
    /// digits or dashes, starting with a letter and not ending with a dash
    GcpProjectId,
    "a GCP project ID must be 6 to 30 lowercase letters, digits or dashes, start with a letter and not end with a dash",
    |value| {
        (6..=30).contains(&value.len())
            && value.starts_with(|character: char| character.is_ascii_lowercase())
            && !value.ends_with('-')
            && value.chars().all(|character| {
                character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
            })
    }
);

validated!(
    /// A user-managed service account email, `{name}@{project}.iam.gserviceaccount.com`
    ///
    /// The default Compute Engine account, `{number}-compute@developer.gserviceaccount.com`,
    /// does not parse, so a VM can never be given it by name.
    GcpServiceAccountEmail,
    "a service account email must be {name}@{project}.iam.gserviceaccount.com",
    |value| {
        value.split_once('@').is_some_and(|(name, domain)| {
            (6..=30).contains(&name.len())
                && name.starts_with(|character: char| character.is_ascii_lowercase())
                && !name.ends_with('-')
                && name.chars().all(|character| {
                    character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
                })
                && domain
                    .strip_suffix(SERVICE_ACCOUNT_DOMAIN)
                    .is_some_and(|project| GcpProjectId::parse(project).is_ok())
        })
    }
);

impl GcpServiceAccountEmail {
    /// Returns the project the account belongs to, from its email domain
    #[must_use]
    pub fn project(&self) -> &str {
        self.as_str()
            .split_once('@')
            .and_then(|(_, domain)| domain.strip_suffix(SERVICE_ACCOUNT_DOMAIN))
            .unwrap_or_default()
    }

    /// Reports whether the account belongs to `project`
    #[must_use]
    pub fn belongs_to(&self, project: &GcpProjectId) -> bool {
        self.project() == project.as_str()
    }
}

/// A service account JSON key, parsed once at the edge
///
/// It holds a 2048-bit or longer RSA key ready to sign. Debug output shows the account and
/// project but never the private key.
#[derive(Clone)]
pub struct GcpServiceAccountKey {
    project_id: GcpProjectId,
    client_email: GcpServiceAccountEmail,
    private_key_id: Option<String>,
    token_uri: Url,
    signing_key: SigningKey<Sha256>,
}

#[derive(Deserialize)]
struct KeyFile {
    #[serde(rename = "type")]
    kind: String,
    project_id: String,
    client_email: String,
    private_key: String,
    #[serde(default)]
    private_key_id: Option<String>,
    #[serde(default)]
    token_uri: Option<String>,
}

impl GcpServiceAccountKey {
    /// Parses a service account key file, as `gcloud iam service-accounts keys create`
    /// writes it
    ///
    /// The file must have `type` `service_account`, a valid `project_id` and
    /// `client_email` in that project, a PKCS#8 PEM RSA `private_key` of at least 2048 bits,
    /// and, when present, an HTTPS `token_uri`. Errors never quote the file.
    pub fn from_json(json: &str) -> ProviderResult<Self> {
        // serde's messages can quote a value, so only the position of a failure is kept
        let file: KeyFile = serde_json::from_str(json).map_err(|error| {
            ProviderError::validation(format!(
                "the GCP service account key is not a JSON key file with type, project_id, client_email and private_key (line {}, column {})",
                error.line(),
                error.column()
            ))
        })?;
        if file.kind != "service_account" {
            return Err(ProviderError::validation(
                "the GCP key file is not a service account key",
            ));
        }
        let project_id = GcpProjectId::parse(file.project_id)?;
        let client_email = GcpServiceAccountEmail::parse(file.client_email)?;
        if !client_email.belongs_to(&project_id) {
            return Err(ProviderError::validation(
                "the GCP service account key's client_email is not in its project_id",
            ));
        }
        let token_uri = match file.token_uri {
            Some(uri) => parse_token_endpoint(&uri)?,
            None => parse_token_endpoint(DEFAULT_TOKEN_ENDPOINT)?,
        };
        let private_key_id = file
            .private_key_id
            .filter(|id| !id.is_empty())
            .map(|id| {
                if id.len() <= 128
                    && id
                        .chars()
                        .all(|character| character.is_ascii_alphanumeric())
                {
                    Ok(id)
                } else {
                    Err(ProviderError::validation(
                        "the GCP service account key's private_key_id must be letters and digits",
                    ))
                }
            })
            .transpose()?;
        let signing_key =
            SigningKey::<Sha256>::from_pkcs8_pem(&file.private_key).map_err(|_| {
                ProviderError::validation(
                    "the GCP service account key's private_key is not a PKCS#8 PEM RSA key",
                )
            })?;
        if signing_key.as_ref().size() * 8 < MIN_KEY_BITS {
            return Err(ProviderError::validation(
                "the GCP service account key's private_key is shorter than 2048 bits",
            ));
        }

        Ok(Self {
            project_id,
            client_email,
            private_key_id,
            token_uri,
            signing_key,
        })
    }

    /// Returns the project the key's account belongs to
    #[must_use]
    pub const fn project_id(&self) -> &GcpProjectId {
        &self.project_id
    }

    /// Returns the key's service account
    #[must_use]
    pub const fn client_email(&self) -> &GcpServiceAccountEmail {
        &self.client_email
    }

    /// Returns the key's ID, which the assertion names as its `kid`
    #[must_use]
    pub fn private_key_id(&self) -> Option<&str> {
        self.private_key_id.as_deref()
    }

    /// Returns the token endpoint the key file names
    #[must_use]
    pub const fn token_uri(&self) -> &Url {
        &self.token_uri
    }

    /// Signs a JWT bearer assertion for `audience`, issued at `issued_at_secs`
    ///
    /// The assertion asks for [`COMPUTE_SCOPE`] only and expires
    /// [`ASSERTION_LIFETIME_SECS`] after it is issued.
    pub fn assertion(&self, audience: &Url, issued_at_secs: u64) -> ProviderResult<String> {
        let header = AssertionHeader {
            alg: "RS256",
            typ: "JWT",
            kid: self.private_key_id(),
        };
        let claims = AssertionClaims {
            iss: self.client_email.as_str(),
            scope: COMPUTE_SCOPE,
            aud: audience.as_str(),
            iat: issued_at_secs,
            exp: issued_at_secs.saturating_add(ASSERTION_LIFETIME_SECS),
        };
        let signing_input = format!("{}.{}", encode_part(&header)?, encode_part(&claims)?);
        let signature = self
            .signing_key
            .try_sign(signing_input.as_bytes())
            .map_err(|_| ProviderError::validation("the JWT assertion could not be signed"))?;

        Ok(format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(signature.to_bytes())
        ))
    }
}

impl fmt::Debug for GcpServiceAccountKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GcpServiceAccountKey")
            .field("project_id", &self.project_id)
            .field("client_email", &self.client_email)
            .field("private_key_id", &self.private_key_id)
            .field("token_uri", &self.token_uri.as_str())
            .field("private_key", &"<redacted>")
            .finish()
    }
}

#[derive(Serialize)]
struct AssertionHeader<'a> {
    alg: &'static str,
    typ: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    kid: Option<&'a str>,
}

#[derive(Serialize)]
struct AssertionClaims<'a> {
    iss: &'a str,
    scope: &'static str,
    aud: &'a str,
    iat: u64,
    exp: u64,
}

fn encode_part<T: Serialize>(value: &T) -> ProviderResult<String> {
    serde_json::to_vec(value)
        .map(|json| URL_SAFE_NO_PAD.encode(json))
        .map_err(|_| ProviderError::validation("the JWT assertion could not be encoded"))
}

/// Parses an OAuth2 token endpoint: HTTPS, with no credentials, query or fragment
pub(crate) fn parse_token_endpoint(value: &str) -> ProviderResult<Url> {
    let url = Url::parse(value)
        .map_err(|_| ProviderError::validation("the GCP token endpoint is not a URL"))?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(ProviderError::validation(
            "the GCP token endpoint must be an HTTPS URL without credentials, query or fragment",
        ));
    }

    Ok(url)
}
