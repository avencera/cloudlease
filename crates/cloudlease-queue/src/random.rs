//! Platform randomness for the unguessable values the service mints itself

use thiserror::Error;

/// The platform random source rejected a request for entropy
///
/// On `wasm32-unknown-unknown` the source is the Web Crypto
/// `getRandomValues` interface, which a Cloudflare Worker exposes only while
/// it handles a request or an alarm
#[derive(Debug, Error)]
#[error("platform random source is unavailable: {0}")]
pub struct RandomError(getrandom::Error);

/// Fills a buffer with cryptographically secure platform randomness
pub(crate) fn fill(bytes: &mut [u8]) -> Result<(), RandomError> {
    getrandom::fill(bytes).map_err(RandomError)
}
