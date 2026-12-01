//! GPU instances on Vast.ai
//!
//! An instance is the only kind. Vast.ai has no tags, so the adapter writes the exact core
//! tag set into the instance label at create, space-separated: a live probe confirmed a
//! five-tag label of 99 characters reads back byte for byte, and labels of up to 1024
//! characters were accepted.
//!
//! A label is not proof of ownership: any holder of the account key can rewrite it. A label
//! whose whitespace around the managed tag is anything but single spaces is reported as
//! unrecognized rather than normalized, so a hand-edited label is never deleted
//! automatically.
//!
//! [`CloudProvider::create`] searches offers cheapest first and rents them in turn. An offer
//! taken before the rent (`404` or `410`) moves on to the next candidate; any answer that does
//! not prove the rent failed stops at once, so one generation never rents two contracts, and
//! the caller finds the instance by label. No offer is rented once the owner's ceiling has
//! passed, since the pauses between candidates can outlast the lease.
//!
//! The adapter lists the account with the unpaginated `GET /api/v0/instances/`, so
//! [`CloudProvider::find`] and [`CloudProvider::inventory`] see every instance. An instance
//! that has exited or stopped still exists, and bills for storage, until it is destroyed.

pub mod client;

use std::{
    collections::{BTreeMap, BTreeSet},
    num::{NonZeroU8, NonZeroU16, NonZeroU32},
};

use cloudlease_core::{
    ids::{Generation, OwnerId, ResourceId},
    sweep::{Inventory, Observed, Unrecognized},
    tags::{OwnerTags, ResourceKind, TagMatch, TagScheme, UnrecognizedReason},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    error::{ProviderError, ProviderErrorCode, ProviderResult},
    http::{HttpTransport, Runtime},
    provider::{CloudProvider, CreateSpec, Presence},
    validated::validated,
};

pub use client::{
    ClientOptions, OfferId, Rented, V1_PAGE_LIMIT, VastApiKey, VastClient, VastStatus, WireInstance,
};

/// The most offers one create may try
pub const MAX_OFFER_CANDIDATES: u8 = 25;

/// A Vast.ai resource kind cloudlease manages
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum VastKind {
    /// A rented GPU instance
    Instance,
}

impl ResourceKind for VastKind {
    const ALL: &'static [Self] = &[Self::Instance];

    fn tag_name(self) -> &'static str {
        match self {
            Self::Instance => "instance",
        }
    }

    fn delete_rank(self) -> u8 {
        match self {
            Self::Instance => 0,
        }
    }
}

validated!(
    /// A GPU model as Vast.ai names it, such as `RTX_4090` or `RTX 4090`
    ///
    /// Underscores are sent as spaces, the form offers report.
    GpuName,
    "a GPU name must be 1 to 128 characters without control characters",
    |value| {
        !value.trim().is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
    }
);

validated!(
    /// An ISO 3166-1 alpha-2 country code, such as `US`
    #[derive(Hash, Ord, PartialOrd)]
    CountryCode,
    "a country code must be two uppercase ASCII letters",
    |value| value.len() == 2
        && value
            .chars()
            .all(|character| character.is_ascii_uppercase())
);

/// A CUDA version as `major.minor`, such as `12.8`, which offers report as a decimal
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CudaVersion {
    major: u8,
    minor: u8,
}

impl CudaVersion {
    /// Creates a version whose minor part is a single digit
    pub fn new(major: u8, minor: u8) -> ProviderResult<Self> {
        if minor >= 10 {
            return Err(ProviderError::validation(
                "a CUDA minor version must be a single digit",
            ));
        }

        Ok(Self { major, minor })
    }

    /// Parses `major.minor`, such as `12.8`
    pub fn parse(value: &str) -> ProviderResult<Self> {
        let invalid = || ProviderError::validation("a CUDA version must look like 12.8");
        let (major, minor) = value.split_once('.').ok_or_else(invalid)?;
        let digits =
            |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
        if !digits(major) || minor.len() != 1 || !digits(minor) {
            return Err(invalid());
        }

        Self::new(
            major.parse().map_err(|_| invalid())?,
            minor.parse().map_err(|_| invalid())?,
        )
    }

    /// Returns the version as Vast.ai's `cuda_max_good` decimal
    #[must_use]
    pub fn as_decimal(self) -> f64 {
        // one correctly rounded division gives the same double as the literal `12.8`
        f64::from(u16::from(self.major) * 10 + u16::from(self.minor)) / 10.0
    }
}

/// A host reliability floor in whole percent, at most 100
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ReliabilityPercent(u8);

impl ReliabilityPercent {
    /// Wraps a percentage from 0 to 100
    pub fn new(percent: u8) -> ProviderResult<Self> {
        if percent > 100 {
            return Err(ProviderError::validation(
                "a reliability floor must be at most 100 percent",
            ));
        }

        Ok(Self(percent))
    }

    /// Returns the percentage
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// How many of the cheapest offers one create may try, from 1 to [`MAX_OFFER_CANDIDATES`]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct OfferCandidates(NonZeroU8);

impl OfferCandidates {
    /// Wraps a count from 1 to [`MAX_OFFER_CANDIDATES`]
    pub fn new(count: u8) -> ProviderResult<Self> {
        match NonZeroU8::new(count) {
            Some(count) if count.get() <= MAX_OFFER_CANDIDATES => Ok(Self(count)),
            _ => Err(ProviderError::validation(
                "offer candidates must be from 1 to 25",
            )),
        }
    }

    /// Returns the count
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0.get()
    }
}

/// A container image pinned by digest, `{repository}@sha256:{64 lowercase hex}`
///
/// A tag, alone or next to the digest, is refused, so the image an instance runs cannot move.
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

/// Pull-only registry credentials, sent as Vast.ai's `-u USER -p PASS REGISTRY` string
///
/// Vast.ai splits that string into arguments, so the user and password must be printable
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

    fn render(&self) -> String {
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

impl std::fmt::Debug for ImageLogin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ImageLogin")
            .field("registry", &self.registry)
            .field("credentials", &"<redacted>")
            .finish()
    }
}

/// Which offers a create may rent
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OfferFilter {
    /// The GPU model
    pub gpu_name: GpuName,
    /// GPUs per instance
    pub num_gpus: NonZeroU8,
    /// The lowest host reliability accepted
    pub min_reliability_percent: ReliabilityPercent,
    /// The highest total hourly price, storage included, in US cents
    pub max_hourly_price_cents: NonZeroU32,
    /// The disk to allocate, in GB
    pub disk_gb: NonZeroU16,
    /// The least host RAM, in MB
    pub min_cpu_ram_mb: NonZeroU32,
    /// The fewest effective CPU cores
    pub min_cpu_cores: NonZeroU32,
    /// The oldest CUDA the host driver must support, if any
    pub min_cuda: Option<CudaVersion>,
    /// Countries the host may be in; empty allows any
    pub geolocations: BTreeSet<CountryCode>,
    /// Whether to rent only from verified hosts
    pub verified_only: bool,
    /// How many of the cheapest offers to try
    pub offer_candidates: OfferCandidates,
}

/// An instance to rent
///
/// Vast.ai returns `env` as `extra_env` to any holder of the account key, and to the host,
/// so only a one-time bootstrap token belongs there, never a long-lived secret.
#[derive(Clone, Eq, PartialEq)]
pub struct VastInstanceSpec {
    /// Which offers to rent
    pub offer_filter: OfferFilter,
    /// The image the instance runs
    pub image: ImageRef,
    /// Credentials for a private registry
    pub image_login: Option<ImageLogin>,
    /// The container command and its arguments
    pub args: Vec<String>,
    /// Container environment variables
    pub env: BTreeMap<String, String>,
}

impl std::fmt::Debug for VastInstanceSpec {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VastInstanceSpec")
            .field("offer_filter", &self.offer_filter)
            .field("image", &self.image)
            .field("image_login", &self.image_login)
            .field("args", &self.args)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// A Vast.ai create request
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VastSpec {
    /// Rent an instance
    Instance(VastInstanceSpec),
}

impl CreateSpec for VastSpec {
    type Kind = VastKind;

    fn kind(&self) -> VastKind {
        match self {
            Self::Instance(_) => VastKind::Instance,
        }
    }
}

/// The Vast.ai adapter for one app's tag scheme
pub struct Vast<T, R> {
    client: VastClient<T, R>,
    scheme: TagScheme,
}

impl<T: HttpTransport, R: Runtime> Vast<T, R> {
    /// Creates an adapter that manages instances with `scheme`'s tags in their labels
    pub const fn new(client: VastClient<T, R>, scheme: TagScheme) -> Self {
        Self { client, scheme }
    }

    /// Returns the REST client
    pub const fn client(&self) -> &VastClient<T, R> {
        &self.client
    }

    /// Returns the tag scheme
    pub const fn scheme(&self) -> &TagScheme {
        &self.scheme
    }

    /// Returns the exact label an instance of `owner` carries
    #[must_use]
    pub fn label(&self, owner: &OwnerTags, kind: VastKind) -> String {
        self.scheme.render(owner, kind).join(" ")
    }

    fn classify(&self, instance: WireInstance) -> Option<Result<Observed<VastKind>, Unrecognized>> {
        let label = instance.label.unwrap_or_default();
        let id = instance.id.to_string();
        let tags = match label_tags(&self.scheme, &label) {
            LabelTags::Foreign => return None,
            LabelTags::Mangled => {
                let tags = label.split_whitespace().map(str::to_owned).collect();
                return Some(Err(unrecognized(
                    id,
                    label,
                    UnrecognizedReason::WrongShape,
                    tags,
                )));
            }
            LabelTags::Tags(tags) => tags,
        };

        let reason = match self.scheme.classify::<VastKind>(&tags) {
            TagMatch::Foreign => return None,
            TagMatch::Managed(parsed) if parsed.kind == VastKind::Instance => {
                return Some(match ResourceId::parse(&id) {
                    Ok(id) => Ok(Observed { id, tags: parsed }),
                    Err(_) => Err(unrecognized(
                        id,
                        label,
                        UnrecognizedReason::InvalidValue,
                        tags,
                    )),
                });
            }
            TagMatch::Managed(_) => UnrecognizedReason::KindMismatch,
            TagMatch::Unrecognized(reason) => reason,
        };

        Some(Err(unrecognized(id, label, reason, tags)))
    }

    async fn classified(&self) -> ProviderResult<Vec<Result<Observed<VastKind>, Unrecognized>>> {
        let instances = self.client.list_instances().await?;

        Ok(instances
            .into_iter()
            .filter_map(|instance| self.classify(instance))
            .collect())
    }

    async fn rent(
        &self,
        owner: &OwnerTags,
        spec: &VastInstanceSpec,
        label: String,
    ) -> ProviderResult<ResourceId> {
        let filter = &spec.offer_filter;
        let offers = self.client.search_offers(offer_search_body(filter)).await?;
        let body = instance_body(spec, label);

        let candidates = offers
            .into_iter()
            .take(usize::from(filter.offer_candidates.get()));
        for (index, offer) in candidates.enumerate() {
            if index > 0 {
                self.client
                    .runtime()
                    .sleep(self.client.candidate_interval())
                    .await;
            }
            // the pauses between candidates can outlast the lease, and an instance rented past
            // its ceiling would bill until the sweep destroys it
            if let Some(ceiling) = owner.ceiling {
                let now_seconds = self.client.runtime().now_millis() / 1_000;
                if now_seconds >= ceiling.as_unix_seconds() {
                    return Err(ProviderError::new(
                        ProviderErrorCode::Conflict,
                        false,
                        "the lease ceiling passed before an offer was rented",
                    ));
                }
            }
            match self.client.create_instance(offer, body.clone()).await? {
                Rented::Created(id) => return resource_id(id),
                Rented::OfferUnavailable => {}
            }
        }

        Err(ProviderError::new(
            ProviderErrorCode::NoCapacity,
            false,
            "no Vast.ai offer matching the filter could be rented",
        ))
    }
}

enum LabelTags {
    Foreign,
    Mangled,
    Tags(Vec<String>),
}

/// Splits a label into tags, refusing any spacing but single spaces once the managed tag is
/// one of its words
fn label_tags(scheme: &TagScheme, label: &str) -> LabelTags {
    let managed = scheme.managed_tag();
    if !label.split_whitespace().any(|word| word == managed) {
        return LabelTags::Foreign;
    }

    let tags: Vec<String> = label.split(' ').map(str::to_owned).collect();
    if tags
        .iter()
        .any(|tag| tag.is_empty() || tag.chars().any(char::is_whitespace))
    {
        return LabelTags::Mangled;
    }

    LabelTags::Tags(tags)
}

fn unrecognized(
    id: String,
    label: String,
    reason: UnrecognizedReason,
    tags: Vec<String>,
) -> Unrecognized {
    Unrecognized {
        provider_kind: VastKind::Instance.tag_name().to_owned(),
        id,
        name: label,
        reason,
        tags,
    }
}

fn operator(name: &str, value: impl Into<Value>) -> Value {
    json!({ name: value.into() })
}

fn offer_search_body(filter: &OfferFilter) -> Value {
    let mut body = Map::new();
    // `verified: false` would exclude verified hosts rather than widen the search
    if filter.verified_only {
        body.insert("verified".to_owned(), operator("eq", true));
    }
    body.insert("rentable".to_owned(), operator("eq", true));
    body.insert("rented".to_owned(), operator("eq", false));
    body.insert("external".to_owned(), operator("eq", false));
    body.insert(
        "gpu_name".to_owned(),
        operator("eq", filter.gpu_name.as_str().replace('_', " ")),
    );
    body.insert("num_gpus".to_owned(), operator("eq", filter.num_gpus.get()));
    body.insert(
        "reliability".to_owned(),
        operator(
            "gte",
            f64::from(filter.min_reliability_percent.get()) / 100.0,
        ),
    );
    body.insert(
        "dph_total".to_owned(),
        operator(
            "lte",
            f64::from(filter.max_hourly_price_cents.get()) / 100.0,
        ),
    );
    if let Some(cuda) = filter.min_cuda {
        body.insert(
            "cuda_max_good".to_owned(),
            operator("gte", cuda.as_decimal()),
        );
    }
    body.insert(
        "disk_space".to_owned(),
        operator("gte", filter.disk_gb.get()),
    );
    body.insert(
        "cpu_ram".to_owned(),
        operator("gte", filter.min_cpu_ram_mb.get()),
    );
    body.insert(
        "cpu_cores_effective".to_owned(),
        operator("gte", filter.min_cpu_cores.get()),
    );
    if !filter.geolocations.is_empty() {
        let codes: Vec<&str> = filter
            .geolocations
            .iter()
            .map(CountryCode::as_str)
            .collect();
        body.insert("geolocation".to_owned(), operator("in", codes));
    }
    body.insert("order".to_owned(), json!([["dph_total", "asc"]]));
    body.insert("type".to_owned(), json!("on-demand"));
    body.insert("limit".to_owned(), json!(filter.offer_candidates.get()));
    body.insert("allocated_storage".to_owned(), json!(filter.disk_gb.get()));

    Value::Object(body)
}

fn instance_body(spec: &VastInstanceSpec, label: String) -> Value {
    let mut body = Map::new();
    body.insert("client_id".to_owned(), json!("me"));
    body.insert("image".to_owned(), json!(spec.image.as_str()));
    if let Some(login) = &spec.image_login {
        body.insert("image_login".to_owned(), json!(login.render()));
    }
    body.insert("disk".to_owned(), json!(spec.offer_filter.disk_gb.get()));
    body.insert("label".to_owned(), json!(label));
    body.insert("runtype".to_owned(), json!("args"));
    body.insert("args".to_owned(), json!(spec.args));
    body.insert("env".to_owned(), json!(spec.env));
    // a host that cannot start the instance now cancels the rent instead of queueing it
    body.insert("cancel_unavail".to_owned(), json!(true));
    body.insert("target_state".to_owned(), json!("running"));

    Value::Object(body)
}

fn resource_id(id: u64) -> ProviderResult<ResourceId> {
    ResourceId::parse(id.to_string())
        .map_err(|_| ProviderError::invalid_response("the provider returned an invalid ID"))
}

fn instance_id(id: &ResourceId) -> ProviderResult<u64> {
    id.as_str()
        .parse()
        .map_err(|_| ProviderError::validation("a Vast.ai instance ID must be a number"))
}

impl<T: HttpTransport, R: Runtime> CloudProvider for Vast<T, R> {
    type Kind = VastKind;
    type Spec = VastSpec;

    async fn create(&self, owner: &OwnerTags, spec: &VastSpec) -> ProviderResult<ResourceId> {
        let label = self.label(owner, spec.kind());

        match spec {
            VastSpec::Instance(spec) => self.rent(owner, spec, label).await,
        }
    }

    async fn delete(&self, kind: VastKind, id: &ResourceId) -> ProviderResult<()> {
        match kind {
            VastKind::Instance => self.client.destroy_instance(instance_id(id)?).await,
        }
    }

    async fn presence(&self, kind: VastKind, id: &ResourceId) -> ProviderResult<Presence> {
        // an exited or stopped instance still exists until it is destroyed
        let present = match kind {
            VastKind::Instance => self.client.show_instance(instance_id(id)?).await?.is_some(),
        };

        Ok(if present {
            Presence::Present
        } else {
            Presence::Absent
        })
    }

    async fn find(
        &self,
        owner: &OwnerId,
        generation: Generation,
        kind: VastKind,
    ) -> ProviderResult<Vec<ResourceId>> {
        let classified = self.classified().await?;

        Ok(classified
            .into_iter()
            .filter_map(Result::ok)
            .filter(|observed| {
                observed.tags.owner == *owner
                    && observed.tags.generation == generation
                    && observed.tags.kind == kind
            })
            .map(|observed| observed.id)
            .collect())
    }

    async fn inventory(&self) -> ProviderResult<Inventory<VastKind>> {
        let classified = self.classified().await?;
        let mut inventory = Inventory {
            managed: Vec::new(),
            unrecognized: Vec::new(),
            unlisted: Vec::new(),
        };
        for entry in classified {
            match entry {
                Ok(observed) => inventory.managed.push(observed),
                Err(unrecognized) => inventory.unrecognized.push(unrecognized),
            }
        }

        Ok(inventory)
    }
}

#[cfg(test)]
mod tests {
    use super::{CudaVersion, ImageLogin, ImageRef, OfferCandidates, ReliabilityPercent};

    const DIGEST: &str = "c64c1ba0d6d3e1ee1d5b4bf4f2a0b0b5a5d3c5e43c1e6b0f2b3d5b6a7c8d3b5e";

    #[test]
    fn cuda_versions_parse_to_the_decimal_vast_reports() {
        assert_eq!(CudaVersion::parse("12.8").unwrap().as_decimal(), 12.8);
        assert_eq!(CudaVersion::parse("13.0").unwrap().as_decimal(), 13.0);
        for invalid in [
            "12", "12.10", "12.", ".8", "12.8.1", "v12.8", "12,8", "-1.2",
        ] {
            assert!(CudaVersion::parse(invalid).is_err(), "{invalid}");
        }
        assert!(CudaVersion::new(12, 10).is_err());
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

    #[test]
    fn bounded_counts_refuse_values_out_of_range() {
        assert_eq!(ReliabilityPercent::new(100).unwrap().get(), 100);
        assert!(ReliabilityPercent::new(101).is_err());
        assert_eq!(OfferCandidates::new(25).unwrap().get(), 25);
        assert!(OfferCandidates::new(0).is_err());
        assert!(OfferCandidates::new(26).is_err());
    }
}
