//! SHA-256 digest values carried by the leased-work protocol
//!
//! [`Sha256Digest`] is a value-only digest. It accepts raw 32-byte SHA-256
//! output or one canonical lowercase hexadecimal string, which lets workers
//! in other languages reproduce the same wire value

use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use thiserror::Error;

/// A lowercase hexadecimal SHA-256 digest value
///
/// The value is validated at construction and stored in its one canonical
/// 64-character lowercase hexadecimal form
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256Digest(String);

impl Sha256Digest {
    /// Encodes raw SHA-256 output into its canonical wire representation
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        const HEX: &[u8; 16] = b"0123456789abcdef";

        let mut encoded = String::with_capacity(64);
        for byte in bytes {
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
        Self(encoded)
    }

    /// Returns the canonical lowercase hexadecimal representation
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for Sha256Digest {
    type Err = Sha256DigestError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Ok(Self(value.to_owned()));
        }
        Err(Sha256DigestError::InvalidDigest)
    }
}

impl Serialize for Sha256Digest {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Sha256Digest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

/// A digest value has invalid syntax
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum Sha256DigestError {
    /// A digest is not 64 lowercase hexadecimal digits
    #[error("digest must contain 64 lowercase hexadecimal digits")]
    InvalidDigest,
}

#[cfg(test)]
mod tests {
    use super::Sha256Digest;

    #[test]
    fn raw_bytes_use_canonical_lowercase_hex() {
        assert_eq!(
            Sha256Digest::from_bytes([0xab; 32]).as_str(),
            "abababababababababababababababababababababababababababababababab"
        );
    }

    #[test]
    fn parser_rejects_noncanonical_hex() {
        assert!("A".repeat(64).parse::<Sha256Digest>().is_err());
        assert!("a".repeat(63).parse::<Sha256Digest>().is_err());
    }
}
