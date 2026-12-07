//! CloudFront signed URLs: one custom policy covers every object of a run, so a single
//! signature opens them all
//!
//! blob-beam signs; cloudlease keeps its own stricter rules for the domain, the key pair ID and
//! the key file, so a value blob-beam would take but CloudFront never issues is refused

use std::path::Path;

use blob_beam::cloudfront::{CloudFrontSigner, SignedQuery};
use blob_beam::stage::{StageDomain, StagePrefix as BeamPrefix, StageRun, run_resource};
use thiserror::Error;

use crate::types::{RunName, StagePrefix};

/// The distribution's domain, which the policy names: letters, digits, '.' and '-'
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Domain(String);

/// A domain that is not a plain host name
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("STAGE_DOMAIN is not a host name: {0}")]
pub struct DomainError(pub String);

impl Domain {
    /// Parses `^[A-Za-z0-9.-]+$`, which is safe in the policy JSON and in a URL
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let valid = !raw.is_empty()
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
        if valid {
            Ok(Self(raw.to_owned()))
        } else {
            Err(DomainError(raw.to_owned()))
        }
    }

    /// The domain as text
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The ID of the distribution's public key, which goes into the query string as is
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPairId(String);

/// A key pair ID that is not capital letters and digits
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("STAGE_KEY_PAIR_ID must be capital letters and digits: {0}")]
pub struct KeyPairIdError(pub String);

impl KeyPairId {
    /// Parses `^[A-Z0-9]+$`, the shape CloudFront gives public key IDs
    pub fn parse(raw: &str) -> Result<Self, KeyPairIdError> {
        let valid = !raw.is_empty()
            && raw
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
        if valid {
            Ok(Self(raw.to_owned()))
        } else {
            Err(KeyPairIdError(raw.to_owned()))
        }
    }

    /// The ID as text
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A private key file that is not an unencrypted RSA key in PEM
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{path} is not an unencrypted RSA private key in PEM: {reason}")]
pub struct KeyError {
    /// The key file
    pub path: String,
    /// What was wrong with it
    pub reason: String,
}

/// A policy blob-beam could not sign
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("cannot sign the policy: {0}")]
pub struct SignError(pub String);

/// What signs a run's policy: the RSA key with its CloudFront ID, and the distribution's
/// domain
#[derive(Debug)]
pub struct UrlSigner {
    signer: CloudFrontSigner,
    domain: StageDomain,
}

impl UrlSigner {
    /// Parses a PEM key as OpenSSL writes it: PKCS#8 (`BEGIN PRIVATE KEY`, what `genrsa`
    /// writes since OpenSSL 3) or PKCS#1 (`BEGIN RSA PRIVATE KEY`)
    ///
    /// An encrypted key is refused, since there is nobody to ask for its passphrase
    pub fn from_pem(
        pem: &str,
        path: &Path,
        key_pair_id: KeyPairId,
        domain: Domain,
    ) -> Result<Self, KeyError> {
        let fail = |reason: String| KeyError {
            path: path.display().to_string(),
            reason,
        };
        if pem.contains("ENCRYPTED") {
            return Err(fail("it is encrypted".to_owned()));
        }
        // both parse: ours are stricter than blob-beam's rules
        let key_pair_id = key_pair_id
            .as_str()
            .parse()
            .map_err(|error| fail(format!("{error:#}")))?;
        let domain = domain
            .as_str()
            .parse()
            .map_err(|error| fail(format!("{error:#}")))?;
        let signer = CloudFrontSigner::from_pem(pem, key_pair_id)
            .map_err(|error| fail(format!("{error:#}")))?;
        Ok(Self { signer, domain })
    }

    /// The query string that opens every object of `run` until `expires` (Unix seconds):
    /// `Policy=<b64>&Signature=<b64>&Key-Pair-Id=<id>&Hash-Algorithm=SHA256`
    ///
    /// The signature is RSASSA-PKCS1-v1_5 with SHA-256 over the policy's bytes, as
    /// `openssl dgst -sha256 -sign` makes it
    pub fn query(
        &self,
        prefix: &StagePrefix,
        run: &RunName,
        expires: u64,
    ) -> Result<SignedQuery, SignError> {
        let fail = |error: eyre::Report| SignError(format!("{error:#}"));
        let prefix: BeamPrefix = prefix.as_str().parse().map_err(fail)?;
        let run: StageRun = run.as_str().parse().map_err(fail)?;
        self.signer
            .sign_query(&run_resource(&self.domain, &prefix, &run), expires)
            .map_err(fail)
    }
}

#[cfg(test)]
mod tests {
    use super::{Domain, KeyPairId};

    #[test]
    fn domains_and_key_ids_stay_plain() {
        assert!(Domain::parse("d111111abcdef8.cloudfront.net").is_ok());
        for bad in ["", "a/b", "a\"b", "a b", "a?b"] {
            assert_eq!(
                Domain::parse(bad).unwrap_err().to_string(),
                format!("STAGE_DOMAIN is not a host name: {bad}")
            );
        }
        assert!(KeyPairId::parse("K2JCJMDEHXQW5F").is_ok());
        for bad in ["", "k2j", "K2&x", "K 2"] {
            assert!(KeyPairId::parse(bad).is_err(), "{bad:?}");
        }
    }
}
