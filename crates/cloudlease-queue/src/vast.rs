//! Vast.ai launches built from a validated worker profile
//!
//! A Vast.ai host can read everything a container boots with, and so can every holder of the
//! account key. A launch therefore carries the profile's digest-pinned image and command, an
//! optional pull-only registry login and a one-time bootstrap, and nothing else: the result
//! is a [`VastInstanceSpec`], whose [`UntrustedBoot`] has no field for any other secret, and
//! [`WorkerProfile::validate`] refuses a Vast.ai profile that names worker secrets.
//!
//! The queue Worker renders a profile through [`WorkerProfile::vast_instance_spec`] only, so
//! no caller builds Vast.ai request JSON by hand.

use std::{collections::BTreeSet, num::NonZeroU32};

use cloudlease_provider::{
    error::{ProviderError, ProviderErrorCode},
    vast::{
        BootstrapEnv, CountryCode, CudaVersion as VastCudaVersion, GpuName, ImageLogin, ImageRef,
        OfferCandidates, OfferFilter, ReliabilityPercent, UntrustedBoot, VastInstanceSpec,
    },
};
use thiserror::Error;

use crate::{
    BootstrapClaims, BootstrapToken, ManagedProvider, VastAiProviderProfile, WorkerProfile,
    WorkerProfileValidationError,
};

/// The per-launch inputs a Vast.ai instance boots with
pub struct VastLaunch<'a> {
    /// Signed claims of the launch's bootstrap token
    pub claims: &'a BootstrapClaims,
    /// The signed one-time bootstrap token the worker spends to fetch its credential
    pub token: &'a BootstrapToken,
    /// The public bootstrap endpoint, such as `https://queue.example/v1/work/bootstrap`
    pub bootstrap_url: &'a str,
    /// Pull-only login for the registry the profile's `registry_auth_secret` names
    ///
    /// Required exactly when the profile names that secret, and for the image's registry
    pub registry_auth: Option<ImageLogin>,
    /// How many of the cheapest offers one create may try
    pub offer_candidates: OfferCandidates,
}

/// A worker profile that cannot become a Vast.ai launch
#[derive(Debug, Error)]
pub enum VastLaunchError {
    /// The profile selects another provider
    #[error("worker profile does not select Vast.ai")]
    NotVast,
    /// The profile failed its own validation
    #[error(transparent)]
    Profile(#[from] WorkerProfileValidationError),
    /// The bootstrap claims name another profile revision
    #[error("bootstrap claims are bound to another worker profile revision")]
    ClaimsForAnotherProfile,
    /// The profile pulls from a private registry but no login was supplied
    #[error("worker profile needs a registry login and none was supplied")]
    MissingRegistryAuth,
    /// A login was supplied for a profile that pulls a public image
    #[error("worker profile pulls a public image, so it takes no registry login")]
    UnexpectedRegistryAuth,
    /// The login is for another registry than the image's
    #[error("registry login is for {login} but the image is pulled from {image}")]
    RegistryMismatch {
        /// The login's registry host
        login: String,
        /// The image's registry host
        image: String,
    },
    /// The provider refused a launch field
    #[error("Vast.ai launch is invalid: {0}")]
    Provider(ProviderError),
}

impl WorkerProfile {
    /// Returns the offers a Vast.ai profile may rent
    ///
    /// CPU millicores round up to whole cores, and MiB of memory to the decimal MB that
    /// Vast.ai filters host RAM on, so no host below the profile's request qualifies
    pub fn vast_offer_filter(
        &self,
        offer_candidates: OfferCandidates,
    ) -> Result<OfferFilter, VastLaunchError> {
        let ManagedProvider::VastAi(vast) = &self.provider else {
            return Err(VastLaunchError::NotVast);
        };
        offer_filter(self, vast, offer_candidates).map_err(VastLaunchError::Provider)
    }

    /// Renders one validated launch as the instance spec the Vast.ai adapter rents
    pub fn vast_instance_spec(
        &self,
        launch: VastLaunch<'_>,
    ) -> Result<VastInstanceSpec, VastLaunchError> {
        let ManagedProvider::VastAi(vast) = &self.provider else {
            return Err(VastLaunchError::NotVast);
        };
        let digest = self.validate()?;
        if launch.claims.profile_digest != digest {
            return Err(VastLaunchError::ClaimsForAnotherProfile);
        }
        let image_registry = registry_host(&self.image.repository);
        let registry_auth = match (&self.registry_auth_secret, launch.registry_auth) {
            (None, None) => None,
            (Some(_), None) => return Err(VastLaunchError::MissingRegistryAuth),
            (None, Some(_)) => return Err(VastLaunchError::UnexpectedRegistryAuth),
            (Some(_), Some(login)) if login.registry() != image_registry => {
                return Err(VastLaunchError::RegistryMismatch {
                    login: login.registry().to_owned(),
                    image: image_registry.to_owned(),
                });
            }
            (Some(_), Some(login)) => Some(login),
        };
        let bootstrap = BootstrapEnv::new(
            launch.bootstrap_url,
            launch.token.expose(),
            launch.claims.queue_id.as_str(),
            launch.claims.worker_id.as_str(),
        )
        .map_err(VastLaunchError::Provider)?;

        Ok(VastInstanceSpec {
            offer_filter: offer_filter(self, vast, launch.offer_candidates)
                .map_err(VastLaunchError::Provider)?,
            boot: UntrustedBoot {
                image: image_ref(self).map_err(VastLaunchError::Provider)?,
                command: self.command.clone(),
                bootstrap,
                registry_auth,
            },
        })
    }
}

/// Checks that a Vast.ai profile renders to a launch, for [`WorkerProfile::validate`]
pub(crate) fn check_profile(
    profile: &WorkerProfile,
    vast: &VastAiProviderProfile,
) -> Result<(), WorkerProfileValidationError> {
    let invalid = |_| WorkerProfileValidationError::InvalidProviderProfile("Vast.ai");
    // the host reads the container environment, so no worker secret may ride along
    if !profile.allowed_secrets.is_empty() {
        return Err(WorkerProfileValidationError::UntrustedSecrets);
    }
    let candidates = OfferCandidates::new(1).map_err(invalid)?;
    offer_filter(profile, vast, candidates).map_err(invalid)?;
    image_ref(profile).map_err(invalid)?;
    Ok(())
}

/// Checks the offer settings a Vast.ai profile owns by itself
pub(crate) fn check_offer_settings(vast: &VastAiProviderProfile) -> Result<(), ProviderError> {
    offer_settings(vast).map(|_| ())
}

struct OfferSettings {
    gpu_name: GpuName,
    min_reliability_percent: ReliabilityPercent,
    min_cuda: Option<VastCudaVersion>,
    geolocations: BTreeSet<CountryCode>,
}

fn offer_settings(vast: &VastAiProviderProfile) -> Result<OfferSettings, ProviderError> {
    Ok(OfferSettings {
        gpu_name: GpuName::parse(vast.gpu_name.as_str())?,
        min_reliability_percent: ReliabilityPercent::new(vast.min_reliability_percent)?,
        min_cuda: vast
            .min_cuda
            .map(|cuda| VastCudaVersion::new(cuda.major(), cuda.minor()))
            .transpose()?,
        geolocations: vast
            .geolocations
            .iter()
            .map(|code| CountryCode::parse(code.as_str()))
            .collect::<Result<_, _>>()?,
    })
}

fn offer_filter(
    profile: &WorkerProfile,
    vast: &VastAiProviderProfile,
    offer_candidates: OfferCandidates,
) -> Result<OfferFilter, ProviderError> {
    let settings = offer_settings(vast)?;
    let cores = profile.cpu_millis.get().div_ceil(1_000);
    let min_cpu_cores = NonZeroU32::new(cores).unwrap_or(NonZeroU32::MIN);
    let min_cpu_ram_mb = NonZeroU32::new(mib_to_mb(profile.memory_mib.get())).ok_or_else(|| {
        ProviderError::new(
            ProviderErrorCode::Validation,
            false,
            "worker memory must be positive",
        )
    })?;

    Ok(OfferFilter {
        gpu_name: settings.gpu_name,
        num_gpus: vast.num_gpus,
        min_reliability_percent: settings.min_reliability_percent,
        max_hourly_price_cents: vast.max_hourly_price_cents,
        disk_gb: vast.disk_gb,
        min_cpu_ram_mb,
        min_cpu_cores,
        min_cuda: settings.min_cuda,
        geolocations: settings.geolocations,
        verified_only: vast.verified_only,
        offer_candidates,
    })
}

fn image_ref(profile: &WorkerProfile) -> Result<ImageRef, ProviderError> {
    ImageRef::parse(format!(
        "{}@sha256:{}",
        profile.image.repository, profile.image.digest
    ))
}

/// Converts MiB to the decimal MB Vast.ai filters host RAM on, rounding up
///
/// Asking for the raw MiB count would accept a host with about five percent less memory
fn mib_to_mb(memory_mib: u32) -> u32 {
    let bytes = u64::from(memory_mib) * 1_048_576;
    u32::try_from(bytes.div_ceil(1_000_000)).unwrap_or(u32::MAX)
}

/// Returns the registry host an image is pulled from, as `docker login` names it
fn registry_host(repository: &str) -> &str {
    let first = repository.split('/').next().unwrap_or(repository);
    // a first segment without a dot, port or `localhost` is a Docker Hub namespace
    if repository.contains('/')
        && (first.contains('.') || first.contains(':') || first == "localhost")
    {
        first
    } else {
        "docker.io"
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        num::{NonZeroU8, NonZeroU16, NonZeroU32},
    };

    use cloudlease_provider::vast::{ImageLogin, OfferCandidates};

    use super::{VastLaunch, VastLaunchError, mib_to_mb, registry_host};
    use crate::{
        BootstrapClaims, BootstrapId, BootstrapSigningKey, CapabilityDigest, ContainerImage,
        CpuMillis, LaunchId, ManagedPoolId, ManagedProvider, MemoryMib, ModalWorkerProfile,
        NetworkPolicy, PoolCapacity, RegionName, SecretBindingName, Sha256Digest,
        VastAiProviderProfile, WorkerId, WorkerProfile, WorkerProfileId, WorkerTimeoutSeconds,
        managed::ManagedRuntime,
    };

    const BOOTSTRAP_URL: &str = "https://queue.example/v1/work/bootstrap";

    fn vast_profile() -> WorkerProfile {
        WorkerProfile {
            profile_id: WorkerProfileId::new("vast-4090").unwrap(),
            provider: ManagedProvider::vast_ai(VastAiProviderProfile {
                gpu_name: "RTX_4090".to_owned(),
                num_gpus: NonZeroU8::new(2).unwrap(),
                min_reliability_percent: 98,
                max_hourly_price_cents: NonZeroU32::new(75).unwrap(),
                disk_gb: NonZeroU16::new(64).unwrap(),
                min_cuda: Some("12.8".parse().unwrap()),
                geolocations: BTreeSet::from(["US".to_owned(), "DE".to_owned()]),
                verified_only: true,
            }),
            image: ContainerImage::new(
                "ghcr.io/acme/worker",
                "1".repeat(64).parse::<Sha256Digest>().unwrap(),
            )
            .unwrap(),
            command: vec!["/usr/local/bin/worker".to_owned(), "--serve".to_owned()],
            cpu_millis: CpuMillis::new(1_500).unwrap(),
            memory_mib: MemoryMib::new(16_000).unwrap(),
            timeout_seconds: WorkerTimeoutSeconds::new(3600).unwrap(),
            network: NetworkPolicy::Egress,
            registry_auth_secret: None,
            allowed_secrets: BTreeSet::new(),
            capacity_limit: PoolCapacity::new(4).unwrap(),
            capability_digest: CapabilityDigest::from_sha256([7; 32]),
        }
    }

    fn claims(profile: &WorkerProfile) -> BootstrapClaims {
        BootstrapClaims {
            queue_id: "01912345-6789-7abc-8def-0123456789ab".parse().unwrap(),
            pool_id: ManagedPoolId::new(),
            worker_id: WorkerId::new("worker-0").unwrap(),
            launch_id: LaunchId::new(),
            profile_digest: profile.validate().unwrap(),
            expires_at_unix_seconds: 1_900_000_000,
            bootstrap_id: BootstrapId::new().unwrap(),
        }
    }

    fn launch<'a>(
        claims: &'a BootstrapClaims,
        token: &'a crate::BootstrapToken,
        registry_auth: Option<ImageLogin>,
    ) -> VastLaunch<'a> {
        VastLaunch {
            claims,
            token,
            bootstrap_url: BOOTSTRAP_URL,
            registry_auth,
            offer_candidates: OfferCandidates::new(5).unwrap(),
        }
    }

    #[test]
    fn a_vast_profile_renders_the_offer_filter_and_untrusted_boot() {
        let profile = vast_profile();
        let claims = claims(&profile);
        let token = BootstrapSigningKey::new([7_u8; 32])
            .unwrap()
            .sign(&claims)
            .unwrap();

        let spec = profile
            .vast_instance_spec(launch(&claims, &token, None))
            .unwrap();

        let filter = &spec.offer_filter;
        assert_eq!(filter.gpu_name.as_str(), "RTX_4090");
        assert_eq!(filter.num_gpus.get(), 2);
        assert_eq!(filter.min_reliability_percent.get(), 98);
        assert_eq!(filter.max_hourly_price_cents.get(), 75);
        assert_eq!(filter.disk_gb.get(), 64);
        // 1500 millicores round up to two cores, and 16000 MiB is 16777.216 MB
        assert_eq!(filter.min_cpu_cores.get(), 2);
        assert_eq!(filter.min_cpu_ram_mb.get(), 16_778);
        assert_eq!(filter.min_cuda.unwrap().as_decimal(), 12.8);
        assert_eq!(
            filter
                .geolocations
                .iter()
                .map(|code| code.as_str())
                .collect::<Vec<_>>(),
            ["DE", "US"]
        );
        assert!(filter.verified_only);
        assert_eq!(filter.offer_candidates.get(), 5);

        let boot = &spec.boot;
        assert_eq!(
            boot.image.as_str(),
            format!("ghcr.io/acme/worker@sha256:{}", "1".repeat(64))
        );
        assert_eq!(boot.command, ["/usr/local/bin/worker", "--serve"]);
        assert_eq!(boot.registry_auth, None);
        assert_eq!(
            boot.bootstrap.vars(),
            [
                ("CLOUDECK_BOOTSTRAP_URL", BOOTSTRAP_URL),
                ("CLOUDECK_BOOTSTRAP_TOKEN", token.expose()),
                (
                    "CLOUDECK_WORK_QUEUE_ID",
                    "01912345-6789-7abc-8def-0123456789ab"
                ),
                ("CLOUDECK_WORKER_ID", "worker-0"),
            ]
        );
    }

    #[test]
    fn a_registry_login_must_match_the_profile_and_the_image_registry() {
        let mut profile = vast_profile();
        let ghcr = || ImageLogin::parse("puller", "pull-only-token", "ghcr.io").unwrap();
        let claims = claims(&profile);
        let token = BootstrapSigningKey::new([7_u8; 32])
            .unwrap()
            .sign(&claims)
            .unwrap();
        assert!(matches!(
            profile.vast_instance_spec(launch(&claims, &token, Some(ghcr()))),
            Err(VastLaunchError::UnexpectedRegistryAuth)
        ));

        profile.registry_auth_secret = Some(SecretBindingName::new("REGISTRY").unwrap());
        let claims = self::claims(&profile);
        assert!(matches!(
            profile.vast_instance_spec(launch(&claims, &token, None)),
            Err(VastLaunchError::MissingRegistryAuth)
        ));
        let docker_hub = ImageLogin::parse("puller", "pull-only-token", "docker.io").unwrap();
        assert!(matches!(
            profile.vast_instance_spec(launch(&claims, &token, Some(docker_hub))),
            Err(VastLaunchError::RegistryMismatch { login, image })
                if login == "docker.io" && image == "ghcr.io"
        ));

        let spec = profile
            .vast_instance_spec(launch(&claims, &token, Some(ghcr())))
            .unwrap();
        assert_eq!(
            spec.boot.registry_auth.as_ref().map(ImageLogin::registry),
            Some("ghcr.io")
        );
    }

    #[test]
    fn a_launch_is_refused_for_claims_of_another_profile_or_provider() {
        let profile = vast_profile();
        let mut changed = profile.clone();
        changed.command.push("--verbose".to_owned());
        let claims = claims(&changed);
        let token = BootstrapSigningKey::new([7_u8; 32])
            .unwrap()
            .sign(&claims)
            .unwrap();
        assert!(matches!(
            profile.vast_instance_spec(launch(&claims, &token, None)),
            Err(VastLaunchError::ClaimsForAnotherProfile)
        ));

        let mut modal = profile;
        modal.provider = ManagedProvider::Modal(ModalWorkerProfile {
            app_name: "cloudlease-workers".to_owned(),
            runtime: ManagedRuntime::Sandbox,
            region: RegionName::new("us-east").unwrap(),
        });
        assert!(matches!(
            modal.vast_instance_spec(launch(&claims, &token, None)),
            Err(VastLaunchError::NotVast)
        ));
        assert!(matches!(
            modal.vast_offer_filter(OfferCandidates::new(1).unwrap()),
            Err(VastLaunchError::NotVast)
        ));
    }

    #[test]
    fn a_launch_is_refused_for_a_bootstrap_url_that_could_leak_its_token() {
        let profile = vast_profile();
        let claims = claims(&profile);
        let token = BootstrapSigningKey::new([7_u8; 32])
            .unwrap()
            .sign(&claims)
            .unwrap();
        let mut plain_http = launch(&claims, &token, None);
        plain_http.bootstrap_url = "http://queue.example/v1/work/bootstrap";

        assert!(matches!(
            profile.vast_instance_spec(plain_http),
            Err(VastLaunchError::Provider(_))
        ));
    }

    #[test]
    fn memory_and_registry_hosts_convert_as_vast_and_docker_name_them() {
        assert_eq!(mib_to_mb(1), 2);
        assert_eq!(mib_to_mb(4096), 4295);
        assert_eq!(registry_host("ghcr.io/acme/worker"), "ghcr.io");
        assert_eq!(registry_host("localhost:5000/worker"), "localhost:5000");
        assert_eq!(registry_host("acme/worker"), "docker.io");
        assert_eq!(registry_host("ubuntu"), "docker.io");
    }
}
