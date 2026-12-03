//! CloudFront signed URLs: one custom policy covers every object of a run, so a single
//! signature opens them all

use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rsa::PrivateKey;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::sha2::Sha256;
use rsa::signature::{SignatureEncoding, Signer};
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

/// What signs a run's policy: the RSA key, its CloudFront ID and the distribution's domain
#[derive(Debug, Clone)]
pub struct UrlSigner {
    key: SigningKey<Sha256>,
    key_pair_id: KeyPairId,
    domain: Domain,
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
        let fail = |reason: &str| KeyError {
            path: path.display().to_string(),
            reason: reason.to_owned(),
        };
        if pem.contains("ENCRYPTED") {
            return Err(fail("it is encrypted"));
        }
        let key = PrivateKey::from_pkcs8_pem(pem)
            .or_else(|_| PrivateKey::from_pkcs1_pem(pem))
            .map_err(|error| fail(&error.to_string()))?;
        Ok(Self {
            key: SigningKey::new(key),
            key_pair_id,
            domain,
        })
    }

    /// The query string that opens every object of `run` until `expires` (Unix seconds):
    /// `Policy=<b64>&Signature=<b64>&Key-Pair-Id=<id>&Hash-Algorithm=SHA256`
    ///
    /// The signature is RSASSA-PKCS1-v1_5 with SHA-256 over the policy's bytes, as
    /// `openssl dgst -sha256 -sign` makes it
    pub fn query(&self, prefix: &StagePrefix, run: &RunName, expires: u64) -> String {
        let policy = format!(
            r#"{{"Statement":[{{"Resource":"https://{}/{prefix}{run}/*","Condition":{{"DateLessThan":{{"AWS:EpochTime":{expires}}}}}}}]}}"#,
            self.domain.as_str()
        );
        let signature = self.key.sign(policy.as_bytes()).to_bytes();
        format!(
            "Policy={}&Signature={}&Key-Pair-Id={}&Hash-Algorithm=SHA256",
            cloudfront_base64(policy.as_bytes()),
            cloudfront_base64(&signature),
            self.key_pair_id.as_str()
        )
    }
}

/// CloudFront's URL-safe base64: standard base64 with padding, then `+` → `-`, `=` → `_` and
/// `/` → `~`
pub fn cloudfront_base64(bytes: &[u8]) -> String {
    STANDARD
        .encode(bytes)
        .chars()
        .map(|c| match c {
            '+' => '-',
            '=' => '_',
            '/' => '~',
            other => other,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{Domain, KeyPairId, cloudfront_base64};

    #[test]
    fn base64_swaps_the_three_url_unsafe_characters() {
        // 0xfb 0xff encodes as "+/8=" in standard base64
        assert_eq!(cloudfront_base64(&[0xfb, 0xff]), "-~8_");
        assert_eq!(cloudfront_base64(b"abc"), "YWJj");
    }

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
