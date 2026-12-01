//! Queue-scoped bearer credential primitives

use std::fmt;

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq as _;
use thiserror::Error;

use crate::{hex, random::RandomError};

const CREDENTIAL_BYTES: usize = 32;
const MIN_CREDENTIAL_LENGTH: usize = 32;
const MAX_CREDENTIAL_LENGTH: usize = 256;

/// A queue-scoped bearer credential kept outside serializable queue state
///
/// Credentials must contain at least 32 visible ASCII bytes. This makes the
/// fast SHA-256 verifier safe for generated bearer credentials while keeping
/// request authentication cheap enough for lease renewals.
pub struct WorkerCredential(String);

impl WorkerCredential {
    /// Generates a credential with 256 bits of platform randomness
    pub fn generate() -> Result<Self, RandomError> {
        let mut bytes = [0_u8; CREDENTIAL_BYTES];
        crate::random::fill(&mut bytes)?;
        Ok(Self(hex::encode(&bytes)))
    }

    /// Validates a credential loaded from a provider-native secret source
    pub fn parse(value: impl Into<String>) -> Result<Self, CredentialError> {
        let value = value.into();
        if !(MIN_CREDENTIAL_LENGTH..=MAX_CREDENTIAL_LENGTH).contains(&value.len()) {
            return Err(CredentialError::InvalidLength);
        }
        if !value.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(CredentialError::InvalidCharacters);
        }

        Ok(Self(value))
    }

    /// Computes the one-way value stored in queue state
    #[must_use]
    pub fn hash(&self) -> WorkerCredentialHash {
        WorkerCredentialHash(Sha256::digest(self.0.as_bytes()).into())
    }

    /// Exposes the credential only at the HTTP authorization boundary
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for WorkerCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("WorkerCredential([REDACTED])")
    }
}

/// Stored SHA-256 verifier for one high-entropy queue credential
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WorkerCredentialHash([u8; 32]);

impl WorkerCredentialHash {
    /// Restores a hash from durable state
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CredentialError> {
        let bytes = <[u8; 32]>::try_from(bytes).map_err(|_| CredentialError::InvalidHash)?;
        Ok(Self(bytes))
    }

    /// Returns the fixed-width stored representation
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Verifies a credential without data-dependent comparison timing
    #[must_use]
    pub fn verifies(&self, credential: &WorkerCredential) -> bool {
        self.0.ct_eq(&credential.hash().0).into()
    }

    /// Returns the canonical lowercase hexadecimal stored representation
    #[must_use]
    pub fn to_hex(&self) -> String {
        hex::encode(&self.0)
    }

    /// Restores a hash from its canonical hexadecimal stored representation
    pub fn from_hex(value: &str) -> Result<Self, CredentialError> {
        hex::decode(value)
            .map(Self)
            .ok_or(CredentialError::InvalidHash)
    }
}

impl fmt::Debug for WorkerCredentialHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("WorkerCredentialHash([REDACTED])")
    }
}

/// Invalid queue credential input or durable verifier
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CredentialError {
    /// The bearer credential is shorter or longer than the supported bounds
    #[error("credential length must be 32..=256 bytes")]
    InvalidLength,
    /// The bearer credential contains whitespace or control bytes
    #[error("credential must contain only visible ASCII bytes")]
    InvalidCharacters,
    /// Durable state does not contain one SHA-256 value
    #[error("stored credential hash must contain 32 bytes")]
    InvalidHash,
}

#[cfg(test)]
mod tests {
    use super::{WorkerCredential, WorkerCredentialHash};

    #[test]
    fn generated_credentials_verify_without_exposing_debug_output() {
        let credential = WorkerCredential::generate().unwrap();
        let hash = credential.hash();

        assert!(hash.verifies(&credential));
        assert_eq!(format!("{credential:?}"), "WorkerCredential([REDACTED])");
        assert_eq!(format!("{hash:?}"), "WorkerCredentialHash([REDACTED])");
    }

    #[test]
    fn another_credential_does_not_verify() {
        let credential = WorkerCredential::generate().unwrap();
        let other = WorkerCredential::generate().unwrap();

        assert!(!credential.hash().verifies(&other));
        assert_eq!(
            WorkerCredentialHash::from_bytes(credential.hash().as_bytes()).unwrap(),
            credential.hash()
        );
    }

    #[test]
    fn stored_hash_representation_round_trips_lowercase_hex() {
        let hash = WorkerCredential::generate().unwrap().hash();
        let hex = hash.to_hex();

        assert_eq!(hex.len(), 64);
        assert!(
            hex.bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        assert_eq!(WorkerCredentialHash::from_hex(&hex).unwrap(), hash);
        assert!(WorkerCredentialHash::from_hex(&hex.to_uppercase()).is_err());
    }

    #[test]
    fn generated_credentials_parse_back_through_the_secret_boundary() {
        let credential = WorkerCredential::generate().unwrap();

        let restored = WorkerCredential::parse(credential.expose()).unwrap();

        assert!(credential.hash().verifies(&restored));
        assert!(WorkerCredential::parse("short").is_err());
        assert!(WorkerCredential::parse("x".repeat(31)).is_err());
        assert!(WorkerCredential::parse(format!("{}\n", "x".repeat(40))).is_err());
    }
}
