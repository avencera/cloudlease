//! Trust zones: what a provider's machines may be told at boot
//!
//! A [`Trusted`] provider rents whole machines in a cloud account cloudlease controls, such
//! as a droplet or a bare metal server. Only that account and the machine itself can read its
//! boot data, a [`TrustedBoot`] that writes any file and runs any command as root. An
//! [`Untrusted`] provider, such as a Vast.ai host, runs a container on someone else's machine:
//! the host and every holder of the account key can read the image, its command and its
//! environment. Such a provider boots only an [`UntrustedBoot`]: a digest-pinned image, its
//! command, pull-only registry credentials and a one-time [`BootstrapEnv`], through which the
//! worker fetches everything else once it has proved itself. It has no field for any other
//! secret.
//!
//! [`CloudProvider::Trust`] names a provider's zone, and its spec's boot type must be the
//! zone's, so the boundary is checked at compile time. The zone trait is sealed, so no other
//! crate can declare a third zone.
//!
//! A caller that needs a trusted provider says so in its bounds, and an untrusted one cannot
//! satisfy them. Each refused example below has a twin that compiles, so it fails for the
//! reason shown rather than a typo:
//!
//! ```
//! use cloudlease_provider::{
//!     aws::{Aws, AwsRegions, Ec2},
//!     digitalocean::DigitalOcean,
//!     gcp::Gcp,
//!     http::{HttpTransport, Runtime},
//!     latitude::Latitude,
//!     phoenixnap::PhoenixNap,
//!     provider::CloudProvider,
//!     trust::Trusted,
//! };
//!
//! fn trusted_only<P: CloudProvider<Trust = Trusted>>() {}
//!
//! fn check<'a, T: HttpTransport, R: Runtime, C: Ec2 + 'a>() {
//!     trusted_only::<DigitalOcean<T, R>>();
//!     trusted_only::<PhoenixNap<T, R>>();
//!     trusted_only::<Latitude<T, R>>();
//!     trusted_only::<Gcp<T, R>>();
//!     trusted_only::<Aws<C>>();
//!     trusted_only::<AwsRegions<'a, C>>();
//! }
//! ```
//!
//! ```compile_fail,E0271
//! use cloudlease_provider::{
//!     http::{HttpTransport, Runtime},
//!     provider::CloudProvider,
//!     trust::Trusted,
//!     vast::Vast,
//! };
//!
//! fn trusted_only<P: CloudProvider<Trust = Trusted>>() {}
//!
//! fn check<T: HttpTransport, R: Runtime>() {
//!     trusted_only::<Vast<T, R>>();
//! }
//! ```
//!
//! The reverse holds too: neither DigitalOcean, AWS nor GCP is an untrusted provider.
//!
//! ```
//! use cloudlease_provider::{
//!     http::{HttpTransport, Runtime},
//!     provider::CloudProvider,
//!     trust::Untrusted,
//!     vast::Vast,
//! };
//!
//! fn untrusted_only<P: CloudProvider<Trust = Untrusted>>() {}
//!
//! fn check<T: HttpTransport, R: Runtime>() {
//!     untrusted_only::<Vast<T, R>>();
//! }
//! ```
//!
//! ```compile_fail,E0271
//! use cloudlease_provider::{
//!     digitalocean::DigitalOcean,
//!     http::{HttpTransport, Runtime},
//!     provider::CloudProvider,
//!     trust::Untrusted,
//! };
//!
//! fn untrusted_only<P: CloudProvider<Trust = Untrusted>>() {}
//!
//! fn check<T: HttpTransport, R: Runtime>() {
//!     untrusted_only::<DigitalOcean<T, R>>();
//! }
//! ```
//!
//! ```compile_fail,E0271
//! use cloudlease_provider::{
//!     aws::{Aws, Ec2},
//!     provider::CloudProvider,
//!     trust::Untrusted,
//! };
//!
//! fn untrusted_only<P: CloudProvider<Trust = Untrusted>>() {}
//!
//! fn check<C: Ec2>() {
//!     untrusted_only::<Aws<C>>();
//! }
//! ```
//!
//! ```compile_fail,E0271
//! use cloudlease_provider::{
//!     gcp::Gcp,
//!     http::{HttpTransport, Runtime},
//!     provider::CloudProvider,
//!     trust::Untrusted,
//! };
//!
//! fn untrusted_only<P: CloudProvider<Trust = Untrusted>>() {}
//!
//! fn check<T: HttpTransport, R: Runtime>() {
//!     untrusted_only::<Gcp<T, R>>();
//! }
//! ```
//!
//! A Vast.ai instance takes an [`UntrustedBoot`] and nothing else:
//!
//! ```
//! use cloudlease_provider::{trust::UntrustedBoot, vast::VastInstanceSpec};
//!
//! fn boot(spec: &mut VastInstanceSpec, boot: UntrustedBoot) {
//!     spec.boot = boot;
//! }
//! ```
//!
//! ```compile_fail,E0308
//! use cloudlease_provider::{trust::TrustedBoot, vast::VastInstanceSpec};
//!
//! fn boot(spec: &mut VastInstanceSpec, boot: TrustedBoot) {
//!     spec.boot = boot;
//! }
//! ```
//!
//! An [`UntrustedBoot`] has no place for secrets beyond its bootstrap token and registry
//! login:
//!
//! ```
//! use cloudlease_provider::trust::{BootstrapEnv, ImageRef, UntrustedBoot};
//!
//! fn boot(image: ImageRef, bootstrap: BootstrapEnv) -> UntrustedBoot {
//!     UntrustedBoot {
//!         image,
//!         command: Vec::new(),
//!         bootstrap,
//!         registry_auth: None,
//!     }
//! }
//! ```
//!
//! ```compile_fail,E0560
//! use cloudlease_provider::trust::{BootstrapEnv, ImageRef, UntrustedBoot};
//!
//! fn boot(image: ImageRef, bootstrap: BootstrapEnv) -> UntrustedBoot {
//!     UntrustedBoot {
//!         image,
//!         command: Vec::new(),
//!         bootstrap,
//!         registry_auth: None,
//!         allowed_secrets: vec!["HF_TOKEN".to_owned()],
//!     }
//! }
//! ```
//!
//! A provider's spec must take its zone's boot data, so an untrusted provider cannot be
//! given a trusted spec:
//!
//! ```
//! use cloudlease_core::{
//!     ids::{Generation, OwnerId, ResourceId},
//!     sweep::Inventory,
//!     tags::OwnerTags,
//! };
//! use cloudlease_provider::{
//!     digitalocean::{DoKind, DoSpec},
//!     error::ProviderResult,
//!     provider::{CloudProvider, Presence},
//!     trust::Trusted,
//! };
//!
//! struct Fake;
//!
//! impl CloudProvider for Fake {
//!     type Trust = Trusted;
//!     type Kind = DoKind;
//!     type Spec = DoSpec;
//!
//!     async fn create(&self, _: &OwnerTags, _: &DoSpec) -> ProviderResult<ResourceId> {
//!         unimplemented!()
//!     }
//!     async fn delete(&self, _: DoKind, _: &ResourceId) -> ProviderResult<()> {
//!         unimplemented!()
//!     }
//!     async fn presence(&self, _: DoKind, _: &ResourceId) -> ProviderResult<Presence> {
//!         unimplemented!()
//!     }
//!     async fn find(
//!         &self,
//!         _: &OwnerId,
//!         _: Generation,
//!         _: DoKind,
//!     ) -> ProviderResult<Vec<ResourceId>> {
//!         unimplemented!()
//!     }
//!     async fn inventory(&self) -> ProviderResult<Inventory<DoKind>> {
//!         unimplemented!()
//!     }
//! }
//! ```
//!
//! ```compile_fail,E0271
//! use cloudlease_core::{
//!     ids::{Generation, OwnerId, ResourceId},
//!     sweep::Inventory,
//!     tags::OwnerTags,
//! };
//! use cloudlease_provider::{
//!     digitalocean::{DoKind, DoSpec},
//!     error::ProviderResult,
//!     provider::{CloudProvider, Presence},
//!     trust::Untrusted,
//! };
//!
//! struct Fake;
//!
//! impl CloudProvider for Fake {
//!     type Trust = Untrusted;
//!     type Kind = DoKind;
//!     type Spec = DoSpec;
//!
//!     async fn create(&self, _: &OwnerTags, _: &DoSpec) -> ProviderResult<ResourceId> {
//!         unimplemented!()
//!     }
//!     async fn delete(&self, _: DoKind, _: &ResourceId) -> ProviderResult<()> {
//!         unimplemented!()
//!     }
//!     async fn presence(&self, _: DoKind, _: &ResourceId) -> ProviderResult<Presence> {
//!         unimplemented!()
//!     }
//!     async fn find(
//!         &self,
//!         _: &OwnerId,
//!         _: Generation,
//!         _: DoKind,
//!     ) -> ProviderResult<Vec<ResourceId>> {
//!         unimplemented!()
//!     }
//!     async fn inventory(&self) -> ProviderResult<Inventory<DoKind>> {
//!         unimplemented!()
//!     }
//! }
//! ```
//!
//! No crate outside this one can declare a zone:
//!
//! ```compile_fail,E0277
//! use cloudlease_provider::trust::TrustZone;
//!
//! enum Lenient {}
//!
//! impl TrustZone for Lenient {
//!     type Boot = ();
//! }
//! ```
//!
//! [`CloudProvider::Trust`]: crate::provider::CloudProvider::Trust

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::{Host, Url};

use crate::error::{ProviderError, ProviderResult};

mod sealed {
    pub trait Sealed {}

    impl Sealed for super::Trusted {}
    impl Sealed for super::Untrusted {}
}

/// How far a provider's machines are trusted, which fixes the boot data they accept
///
/// Sealed: [`Trusted`] and [`Untrusted`] are the only zones.
pub trait TrustZone: sealed::Sealed {
    /// The boot data a provider in this zone accepts
    type Boot;
}

/// Whole machines in a cloud account cloudlease controls, which boot from a [`TrustedBoot`]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Trusted {}

impl TrustZone for Trusted {
    type Boot = TrustedBoot;
}

/// Containers on hosts someone else controls, which boot from an [`UntrustedBoot`]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Untrusted {}

impl TrustZone for Untrusted {
    type Boot = UntrustedBoot;
}

/// The largest trusted boot payload, as JSON
pub const MAX_BOOT_BYTES: usize = 32 * 1024;

/// The most files a trusted boot payload may write
pub const MAX_BOOT_FILES: usize = 16;

/// The most commands a trusted boot payload may run
pub const MAX_BOOT_RUNS: usize = 8;

const MAX_PATH_BYTES: usize = 255;

/// Why a trusted boot payload was refused
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum TrustedBootError {
    /// The payload is too large
    #[error("boot is {0} bytes as JSON; at most 32 KiB")]
    TooLarge(usize),
    /// Too many files
    #[error("boot writes {0} files; at most 16")]
    TooManyFiles(usize),
    /// Too many commands
    #[error("boot runs {0} commands; at most 8")]
    TooManyRuns(usize),
    /// A path is not a plain absolute path
    #[error(
        "{0:?} must be an absolute path of letters, digits and . _ - + @, with no . or .. parts"
    )]
    InvalidPath(String),
    /// A mode is not an octal permission
    #[error("{0:?} must be an octal mode such as \"0600\"")]
    InvalidMode(String),
    /// A command has no program
    #[error("command {0} is empty")]
    EmptyCommand(usize),
    /// An argument holds a NUL byte, which no argv can carry
    #[error("command {0} has an argument with a NUL byte")]
    NulArgument(usize),
}

/// One file a trusted machine writes at boot
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BootFile {
    /// An absolute path
    pub path: String,
    /// An octal mode, such as `0600`
    pub mode: String,
    /// UTF-8 content
    pub content: String,
}

/// The toolchain `prepare` installs before the client's files and commands
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Toolchain {
    /// Ubuntu's `build-essential`, `pkg-config`, `clang`, `lld`, `cmake`, `git`, `curl`,
    /// `libssl-dev` and `unzip`
    BuildTools,
    /// The build tools, and stable Rust's minimal profile through rustup for root, linked into
    /// `/usr/local/bin`
    Rust,
}

/// What cloudlease prepares on a trusted machine before the client's files and commands
///
/// Each step is a helper cloudlease ships and tests, so every client gets the same machine
/// without copying the scripts into its own boot data. A failed step stops the boot, so a
/// machine never joins half prepared; its lease then ends at the boot grace.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Prepare {
    /// Mount build scratch at `/scratch`: every local NVMe instance-store disk of an AWS type
    /// striped into one ext4 array, or a directory on the root volume elsewhere
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub scratch: bool,
    /// Install a build toolchain
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolchain: Option<Toolchain>,
}

impl Prepare {
    /// Reports whether nothing is prepared
    #[must_use]
    pub const fn is_nothing(&self) -> bool {
        !self.scratch && self.toolchain.is_none()
    }
}

/// Files to write and commands to run on a trusted machine, as a client sent them
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BootPayload {
    /// What cloudlease prepares first; left out of stored records when empty, so a Worker
    /// rolled back to a build without it still reads them
    #[serde(default, skip_serializing_if = "Prepare::is_nothing")]
    pub prepare: Prepare,
    /// Files to write, in order
    pub files: Vec<BootFile>,
    /// Commands to run in order as root, each an argv
    pub run: Vec<Vec<String>>,
}

/// A boot payload that passed every check, for a [`Trusted`] provider only
///
/// It writes files and runs commands as root, so no untrusted host may ever run it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrustedBoot(BootPayload);

impl TrustedBoot {
    /// Checks the size and count limits and that every path and mode is plain
    pub fn new(payload: BootPayload) -> Result<Self, TrustedBootError> {
        let size = serde_json::to_vec(&payload).map_or(usize::MAX, |json| json.len());
        if size > MAX_BOOT_BYTES {
            return Err(TrustedBootError::TooLarge(size));
        }
        if payload.files.len() > MAX_BOOT_FILES {
            return Err(TrustedBootError::TooManyFiles(payload.files.len()));
        }
        if payload.run.len() > MAX_BOOT_RUNS {
            return Err(TrustedBootError::TooManyRuns(payload.run.len()));
        }
        for file in &payload.files {
            check_path(&file.path)?;
            check_mode(&file.mode)?;
        }
        for (index, command) in payload.run.iter().enumerate() {
            if command.first().is_none_or(String::is_empty) {
                return Err(TrustedBootError::EmptyCommand(index));
            }
            if command.iter().any(|argument| argument.contains('\0')) {
                return Err(TrustedBootError::NulArgument(index));
            }
        }

        Ok(Self(payload))
    }

    /// Returns the payload
    #[must_use]
    pub const fn payload(&self) -> &BootPayload {
        &self.0
    }
}

fn check_path(path: &str) -> Result<(), TrustedBootError> {
    let invalid = || TrustedBootError::InvalidPath(path.to_owned());
    let Some(relative) = path.strip_prefix('/') else {
        return Err(invalid());
    };
    if path.len() > MAX_PATH_BYTES {
        return Err(invalid());
    }
    let plain = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part.chars().all(|character| {
                character.is_ascii_alphanumeric()
                    || matches!(character, '.' | '_' | '-' | '+' | '@')
            })
    };
    if !relative.split('/').all(plain) {
        return Err(invalid());
    }

    Ok(())
}

fn check_mode(mode: &str) -> Result<(), TrustedBootError> {
    let octal = (3..=4).contains(&mode.len()) && mode.chars().all(|c| matches!(c, '0'..='7'));
    if !octal {
        return Err(TrustedBootError::InvalidMode(mode.to_owned()));
    }

    Ok(())
}

/// The boot of a container on an [`Untrusted`] host
///
/// Everything here is readable by the host and by any holder of the provider account key,
/// so it carries no secret beyond the one-time bootstrap token and pull-only registry
/// credentials. The caller must keep secrets out of the command too, which no type can
/// check. Debug output shows only the image and the argument count.
#[derive(Clone, Eq, PartialEq)]
pub struct UntrustedBoot {
    /// The image the container runs
    pub image: ImageRef,
    /// The container command and its arguments
    pub command: Vec<String>,
    /// How the worker reaches its queue and proves itself once
    pub bootstrap: BootstrapEnv,
    /// Pull-only credentials for a private registry
    pub registry_auth: Option<ImageLogin>,
}

/// A container image pinned by digest, `{repository}@sha256:{64 lowercase hex}`
///
/// A tag, alone or next to the digest, is refused, so the image a container runs cannot move.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageRef(String);

impl ImageRef {
    /// Parses a digest-pinned reference, such as `ghcr.io/acme/worker@sha256:…`
    pub fn parse(value: impl Into<String>) -> ProviderResult<Self> {
        let value = value.into();
        if !valid_image_ref(&value) {
            return Err(ProviderError::validation(
                "an image must be a lowercase repository pinned as @sha256: with 64 hex digits",
            ));
        }

        Ok(Self(value))
    }

    /// Returns the reference
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn valid_image_ref(value: &str) -> bool {
    let Some((repository, digest)) = value.split_once("@sha256:") else {
        return false;
    };
    let digest_ok = digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    let segments: Vec<&str> = repository.split('/').collect();
    let segments_ok = segments.iter().enumerate().all(|(index, segment)| {
        let allowed = |character: char| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '.' | '-' | '_')
                // a port belongs to the registry host, never to the last segment, where it
                // would be a tag
                || (character == ':' && index == 0 && segments.len() > 1)
        };
        !segment.is_empty() && segment.chars().all(allowed)
    });

    digest_ok && repository.len() <= 255 && segments_ok
}

/// Pull-only registry credentials, rendered as `-u USER -p PASS REGISTRY`
///
/// The host can read them, so the caller must issue a token the registry scopes to pulls
/// only; no type here can check that. Vast.ai splits that string into arguments, so the user and password must be printable
/// ASCII without spaces, quotes, backslashes or `$`. Never appears in debug output.
#[derive(Clone, Eq, PartialEq)]
pub struct ImageLogin {
    username: String,
    password: String,
    registry: String,
}

impl ImageLogin {
    /// Validates credentials for one registry host, such as `ghcr.io`
    pub fn parse(
        username: impl Into<String>,
        password: impl Into<String>,
        registry: impl Into<String>,
    ) -> ProviderResult<Self> {
        let (username, password, registry) = (username.into(), password.into(), registry.into());
        if !argv_safe(&username) || !argv_safe(&password) {
            return Err(ProviderError::validation(
                "registry credentials must be 1 to 512 printable ASCII characters without \
                 quotes, backslashes or $",
            ));
        }
        let registry_ok = !registry.is_empty()
            && registry.len() <= 253
            && registry.chars().all(|character| {
                character.is_ascii_lowercase()
                    || character.is_ascii_digit()
                    || matches!(character, '.' | '-' | ':')
            });
        if !registry_ok {
            return Err(ProviderError::validation(
                "a registry must be a lowercase host, optionally with a port",
            ));
        }

        Ok(Self {
            username,
            password,
            registry,
        })
    }

    /// Returns the registry host
    #[must_use]
    pub fn registry(&self) -> &str {
        &self.registry
    }

    /// Renders the credentials as `-u USER -p PASS REGISTRY`
    pub(crate) fn render(&self) -> String {
        format!(
            "-u {} -p {} {}",
            self.username, self.password, self.registry
        )
    }
}

fn argv_safe(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value.chars().all(|character| {
            character.is_ascii_graphic() && !matches!(character, '\'' | '"' | '`' | '\\' | '$')
        })
}

impl fmt::Debug for ImageLogin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ImageLogin")
            .field("registry", &self.registry)
            .field("credentials", &"<redacted>")
            .finish()
    }
}

/// The variable holding the URL a worker bootstraps from
pub const BOOTSTRAP_URL_VAR: &str = "CLOUDECK_BOOTSTRAP_URL";

/// The variable holding the one-time bootstrap token
pub const BOOTSTRAP_TOKEN_VAR: &str = "CLOUDECK_BOOTSTRAP_TOKEN";

/// The variable holding the work queue the worker serves
pub const QUEUE_ID_VAR: &str = "CLOUDECK_WORK_QUEUE_ID";

/// The variable holding the worker's own ID
pub const WORKER_ID_VAR: &str = "CLOUDECK_WORKER_ID";

/// The only environment an untrusted worker boots with
///
/// The token is good for one bootstrap of one worker, so a host that reads it gains nothing
/// once the worker has used it. Debug output redacts it.
#[derive(Clone, Eq, PartialEq)]
pub struct BootstrapEnv {
    bootstrap_url: Url,
    bootstrap_token: String,
    queue_id: String,
    worker_id: String,
}

impl BootstrapEnv {
    /// Validates the bootstrap fields
    ///
    /// The URL must be HTTPS without credentials, a query or a fragment, so it cannot be a
    /// signed URL that smuggles a second secret; plain HTTP is allowed only to a loopback
    /// host, for tests. The token and IDs must be non-blank and free of
    /// control characters.
    pub fn new(
        bootstrap_url: &str,
        bootstrap_token: impl Into<String>,
        queue_id: impl Into<String>,
        worker_id: impl Into<String>,
    ) -> ProviderResult<Self> {
        let bootstrap_url = parse_bootstrap_url(bootstrap_url)?;
        let bootstrap_token = plain_field("a bootstrap token", bootstrap_token.into())?;
        let queue_id = plain_field("a queue ID", queue_id.into())?;
        let worker_id = plain_field("a worker ID", worker_id.into())?;

        Ok(Self {
            bootstrap_url,
            bootstrap_token,
            queue_id,
            worker_id,
        })
    }

    /// Returns the URL the worker bootstraps from
    #[must_use]
    pub const fn bootstrap_url(&self) -> &Url {
        &self.bootstrap_url
    }

    /// Returns the work queue the worker serves
    #[must_use]
    pub fn queue_id(&self) -> &str {
        &self.queue_id
    }

    /// Returns the worker's ID
    #[must_use]
    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    /// Returns the container environment, name and value, token included
    #[must_use]
    pub fn vars(&self) -> [(&'static str, &str); 4] {
        [
            (BOOTSTRAP_URL_VAR, self.bootstrap_url.as_str()),
            (BOOTSTRAP_TOKEN_VAR, &self.bootstrap_token),
            (QUEUE_ID_VAR, &self.queue_id),
            (WORKER_ID_VAR, &self.worker_id),
        ]
    }
}

impl fmt::Debug for UntrustedBoot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // a caller may still pass a secret as an argument, so arguments never reach logs
        formatter
            .debug_struct("UntrustedBoot")
            .field("image", &self.image)
            .field("command_args", &self.command.len())
            .field("bootstrap", &self.bootstrap)
            .field("registry_auth", &self.registry_auth)
            .finish()
    }
}

impl fmt::Debug for BootstrapEnv {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // a path segment could still hold a token, so logs get the origin only
        formatter
            .debug_struct("BootstrapEnv")
            .field(
                "bootstrap_origin",
                &self.bootstrap_url.origin().ascii_serialization(),
            )
            .field("bootstrap_token", &"<redacted>")
            .field("queue_id", &self.queue_id)
            .field("worker_id", &self.worker_id)
            .finish()
    }
}

fn parse_bootstrap_url(value: &str) -> ProviderResult<Url> {
    let invalid = || {
        ProviderError::validation(
            "a bootstrap URL must be HTTPS, or HTTP to a loopback host, without credentials, a \
             query or a fragment",
        )
    };
    let url = Url::parse(value).map_err(|_| invalid())?;
    let loopback = match url.host() {
        Some(Host::Domain(domain)) => domain == "localhost",
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    };
    let scheme_ok = url.scheme() == "https" || (url.scheme() == "http" && loopback);
    if !scheme_ok
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }

    Ok(url)
}

fn plain_field(name: &str, value: String) -> ProviderResult<String> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(ProviderError::validation(format!(
            "{name} must be non-blank without control characters"
        )));
    }

    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::{
        BootFile, BootPayload, BootstrapEnv, ImageLogin, ImageRef, Prepare, TrustedBoot,
        TrustedBootError, UntrustedBoot,
    };

    const DIGEST: &str = "c64c1ba0d6d3e1ee1d5b4bf4f2a0b0b5a5d3c5e43c1e6b0f2b3d5b6a7c8d3b5e";

    fn payload() -> BootPayload {
        BootPayload {
            prepare: Prepare::default(),
            files: vec![BootFile {
                path: "/etc/homebased/config.toml".to_owned(),
                mode: "0600".to_owned(),
                content: "join_token = \"it's $(secret)\"\n".to_owned(),
            }],
            run: vec![vec![
                "/bin/sh".to_owned(),
                "/usr/local/lib/homebased/boot.sh".to_owned(),
            ]],
        }
    }

    fn bootstrap() -> BootstrapEnv {
        BootstrapEnv::new(
            "https://queue.example.test/v1/bootstrap",
            "cdb_one-time-SECRET",
            "q_gpu",
            "w_0123",
        )
        .unwrap()
    }

    #[test]
    fn trusted_boot_outside_the_contract_is_refused() {
        let with = |change: fn(&mut BootPayload)| {
            let mut payload = payload();
            change(&mut payload);
            TrustedBoot::new(payload)
        };

        assert_eq!(with(|_| {}).unwrap().payload(), &payload());
        assert!(matches!(
            with(|p| p.files[0].path = "etc/relative".into()),
            Err(TrustedBootError::InvalidPath(_))
        ));
        assert!(with(|p| p.files[0].path = "/etc/../shadow".into()).is_err());
        assert!(with(|p| p.files[0].path = "/etc/x'y".into()).is_err());
        assert!(with(|p| p.files[0].path = "/etc/dir/".into()).is_err());
        assert!(matches!(
            with(|p| p.files[0].mode = "rw".into()),
            Err(TrustedBootError::InvalidMode(_))
        ));
        assert!(with(|p| p.files[0].mode = "0800".into()).is_err());
        assert_eq!(
            with(|p| p.run.push(Vec::new())),
            Err(TrustedBootError::EmptyCommand(1))
        );
        assert_eq!(
            with(|p| p.run[0].push("a\0b".into())),
            Err(TrustedBootError::NulArgument(0))
        );
        assert_eq!(
            with(|p| p.files = vec![p.files[0].clone(); 17]),
            Err(TrustedBootError::TooManyFiles(17))
        );
        assert_eq!(
            with(|p| p.run = vec![vec!["true".into()]; 9]),
            Err(TrustedBootError::TooManyRuns(9))
        );
        assert!(matches!(
            with(|p| p.files[0].content = "x".repeat(33 * 1024)),
            Err(TrustedBootError::TooLarge(_))
        ));
        assert!(
            serde_json::from_value::<BootPayload>(serde_json::json!({
                "files": [], "run": [], "env": {}
            }))
            .is_err()
        );
    }

    #[test]
    fn bootstrap_env_renders_the_four_worker_variables() {
        let env = bootstrap();

        assert_eq!(
            env.vars(),
            [
                (
                    "CLOUDECK_BOOTSTRAP_URL",
                    "https://queue.example.test/v1/bootstrap"
                ),
                ("CLOUDECK_BOOTSTRAP_TOKEN", "cdb_one-time-SECRET"),
                ("CLOUDECK_WORK_QUEUE_ID", "q_gpu"),
                ("CLOUDECK_WORKER_ID", "w_0123"),
            ]
        );
        assert_eq!(env.queue_id(), "q_gpu");
        assert_eq!(env.worker_id(), "w_0123");
    }

    #[test]
    fn bootstrap_urls_must_be_https_or_loopback_http() {
        for valid in [
            "https://queue.example.test/",
            "https://queue.example.test:8443/v1/bootstrap",
            "http://127.0.0.1:8787/",
            "http://localhost:8787/",
            "http://[::1]:8787/",
        ] {
            assert!(
                BootstrapEnv::new(valid, "token", "q", "w").is_ok(),
                "{valid}"
            );
        }

        for invalid in [
            "http://queue.example.test/",
            "http://10.0.0.1/",
            "ftp://queue.example.test/",
            "https://user:pass@queue.example.test/",
            "https://token@queue.example.test/",
            "https://queue.example.test/#fragment",
            "https://queue.example.test/v1/bootstrap?signature=abc",
            "queue.example.test",
            "",
            "file:///etc/passwd",
        ] {
            assert!(
                BootstrapEnv::new(invalid, "token", "q", "w").is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn bootstrap_fields_must_be_non_blank_without_control_characters() {
        let url = "https://queue.example.test/";
        for (token, queue, worker) in [
            ("", "q", "w"),
            ("  ", "q", "w"),
            ("tok\nen", "q", "w"),
            ("token", "", "w"),
            ("token", "q\0", "w"),
            ("token", "q", ""),
            ("token", "q", "w\t1"),
        ] {
            assert!(
                BootstrapEnv::new(url, token, queue, worker).is_err(),
                "{token:?} {queue:?} {worker:?}"
            );
        }
    }

    #[test]
    fn untrusted_boot_debug_redacts_the_token_and_registry_credentials() {
        let boot = UntrustedBoot {
            image: ImageRef::parse(format!("ghcr.io/acme/worker@sha256:{DIGEST}")).unwrap(),
            command: vec![
                "/usr/local/bin/worker".to_owned(),
                "--flag=ARG-SECRET".to_owned(),
            ],
            bootstrap: BootstrapEnv::new(
                "https://queue.example.test/v1/bootstrap/PATH-SECRET",
                "cdb_one-time-SECRET",
                "q_gpu",
                "w_0123",
            )
            .unwrap(),
            registry_auth: Some(ImageLogin::parse("bot", "ghp_PULL-SECRET", "ghcr.io").unwrap()),
        };

        let debug = format!("{boot:?}");
        for secret in [
            "cdb_one-time-SECRET",
            "ghp_PULL-SECRET",
            "bot",
            "ARG-SECRET",
            "PATH-SECRET",
        ] {
            assert!(!debug.contains(secret), "{secret} leaked into {debug}");
        }
        for shown in [
            "q_gpu",
            "w_0123",
            "ghcr.io",
            "https://queue.example.test",
            "command_args: 2",
        ] {
            assert!(debug.contains(shown), "{shown} missing from {debug}");
        }
    }

    #[test]
    fn images_must_be_pinned_by_digest_without_a_tag() {
        for valid in [
            format!("docker.io/library/alpine@sha256:{DIGEST}"),
            format!("ghcr.io/acme/worker@sha256:{DIGEST}"),
            format!("registry.local:5000/acme/worker@sha256:{DIGEST}"),
        ] {
            assert_eq!(ImageRef::parse(valid.clone()).unwrap().as_str(), valid);
        }

        for invalid in [
            "alpine:3.20".to_owned(),
            "ghcr.io/acme/worker".to_owned(),
            format!("ghcr.io/acme/worker:latest@sha256:{DIGEST}"),
            format!("alpine:3.20@sha256:{DIGEST}"),
            format!("ghcr.io/acme/worker@sha256:{}", DIGEST.to_uppercase()),
            format!("ghcr.io/acme/worker@sha256:{}", &DIGEST[1..]),
            format!("ghcr.io/Acme/worker@sha256:{DIGEST}"),
            format!("ghcr.io//worker@sha256:{DIGEST}"),
            format!("@sha256:{DIGEST}"),
        ] {
            assert!(ImageRef::parse(invalid.clone()).is_err(), "{invalid}");
        }
    }

    #[test]
    fn image_logins_render_argv_safe_and_never_debug_their_secrets() {
        let login = ImageLogin::parse("bot", "ghp_s3cr3t-Token", "ghcr.io").unwrap();

        assert_eq!(login.render(), "-u bot -p ghp_s3cr3t-Token ghcr.io");
        assert_eq!(login.registry(), "ghcr.io");
        let debug = format!("{login:?}");
        assert!(
            !debug.contains("ghp_s3cr3t") && !debug.contains("bot"),
            "{debug}"
        );

        for (user, password) in [
            ("bot", "has space"),
            ("bot", "quo'te"),
            ("bot", "dollar$"),
            ("bot", "back\\slash"),
            ("", "password"),
            ("bot", "tick`"),
        ] {
            assert!(
                ImageLogin::parse(user, password, "ghcr.io").is_err(),
                "{password}"
            );
        }
        assert!(ImageLogin::parse("bot", "password", "GHCR.io").is_err());
    }
}
