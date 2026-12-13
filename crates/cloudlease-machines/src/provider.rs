//! The providers a machine class can name, behind one [`CloudProvider`]
//!
//! A run object owns holdings of one kind enum, and the sweep lists one inventory, whatever
//! provider each class uses. [`Providers`] is that one provider: it dispatches each create
//! by its spec and each delete, read and tag search by its kind, and its inventory is every
//! configured provider's together, so absence is proven across all of them before the sweep
//! returns a permit.
//!
//! Adding a provider is one more [`MachineKind`] per resource kind, one more
//! [`MachineSpec`] variant and one more field here.
//!
//! A Latitude.sh machine is two resources: the user data record that names its owner, then
//! the server that boots from it. Only the server is billed.
//!
//! An AWS machine is one Spot instance whose root volume and network interface are deleted
//! with it. It is a one-time request that terminates on interruption, so EC2 never leaves a
//! stopped instance or a volume behind for the sweep; cleanup tries to cancel a one-time
//! request EC2 left open after its instance terminated, but never waits on that cancel. One
//! launch offers EC2 every pool of the class at once, and EC2's `price-capacity-optimized`
//! allocation picks the pool least likely to be interrupted.
//!
//! A GCP machine is one Compute Engine VM (Spot, On-Demand or Flex-start) in a single pinned
//! project whose boot disk and local SSDs are deleted with it. The GCP adapter tries the
//! class's ordered zones in turn on stockout within its create budget.

use std::{fmt, future::Future};

use cloudlease_core::{
    ids::{Generation, OwnerId, ResourceId},
    sweep::{Inventory, Observed, Unlisted},
    tags::{ManagedTags, OwnerTags, ResourceKind},
};
use cloudlease_provider::{
    aws::{
        AvailabilityZone, AwsInstance, AwsKind, AwsRegion, AwsSpotProvider, LaunchedInstance,
        RegionalSpec, SpotPricePoint, SpotPriceQuery, SubnetId,
    },
    digitalocean::{DoKind, DoSpec},
    error::{ProviderError, ProviderErrorCode, ProviderResult},
    gcp::{Gcp, GcpInstanceSpec, GcpKind},
    http::{HttpTransport, Runtime},
    latitude::{self, LatKind, LatSpec},
    phoenixnap::{Location, PnapKind, PnapSpec, ServerSpec},
    provider::{CloudProvider, CreateSpec, Presence},
    trust::{Trusted, TrustedBoot},
};
use serde::{Deserialize, Serialize};

use crate::money::PaidTime;

/// The most locations a phoenixNAP class or sites a Latitude.sh class may try in turn, and
/// the most zones an AWS region's classes launch in
///
/// Each phoenixNAP or Latitude.sh attempt can take the client's 30 second request timeout,
/// and a create still in flight when its lease ends is found only by the sweep once the
/// core's tag search settles, so the list stays short. AWS offers every zone in one launch,
/// and `infra/aws-machines` makes a subnet in at most this many.
pub const MAX_LOCATIONS: usize = 3;

/// A provider a machine class can use
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderName {
    /// DigitalOcean droplets
    DigitalOcean,
    /// phoenixNAP Bare Metal Cloud servers
    PhoenixNap,
    /// Latitude.sh bare metal servers
    Latitude,
    /// AWS EC2 Spot instances
    Aws,
    /// Google Cloud Compute Engine VMs
    Gcp,
}

impl ProviderName {
    /// Returns the name the configuration uses
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DigitalOcean => "digitalocean",
            Self::PhoenixNap => "phoenixnap",
            Self::Latitude => "latitude",
            Self::Aws => "aws",
            Self::Gcp => "gcp",
        }
    }

    /// Reports whether the provider may take a machine back while its lease is live, as EC2
    /// and Compute Engine do with Spot VMs when they need the capacity back (or when a
    /// queued Flex-start VM fails provisioning asynchronously)
    ///
    /// The run object checks such a machine's presence while it is leased, so a lease whose
    /// machine was taken ends as `interrupted` instead of waiting for its heartbeat to lapse.
    #[must_use]
    pub const fn reclaims_machines(self) -> bool {
        matches!(self, Self::Aws | Self::Gcp)
    }

    /// Returns the provider's billing increment when it is long enough for an idle machine to
    /// wait out, or `None` for one that bills by the second
    ///
    /// phoenixNAP bills every started hour from the server's `provisionedOn`, and Latitude.sh
    /// every started hour from within about a minute of the create (live tests of 2026-11-24).
    #[must_use]
    pub const fn paid_time(self) -> Option<PaidTime> {
        match self {
            Self::PhoenixNap | Self::Latitude => Some(PaidTime::HOURLY),
            Self::DigitalOcean | Self::Aws | Self::Gcp => None,
        }
    }
}

impl fmt::Display for ProviderName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Every resource kind a machine can hold, across providers
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MachineKind {
    /// A DigitalOcean droplet
    Droplet,
    /// A phoenixNAP Bare Metal Cloud server
    PnapServer,
    /// A Latitude.sh server
    LatServer,
    /// The Latitude.sh user data record a server boots from, which names its owner
    LatUserData,
    /// An AWS EC2 Spot instance, with its root volume
    AwsInstance,
    /// A GCP Compute Engine VM, with its boot disk and local SSDs
    GcpInstance,
}

impl MachineKind {
    /// Returns the provider that holds resources of this kind
    #[must_use]
    pub const fn provider(self) -> ProviderName {
        match self {
            Self::Droplet => ProviderName::DigitalOcean,
            Self::PnapServer => ProviderName::PhoenixNap,
            Self::LatServer | Self::LatUserData => ProviderName::Latitude,
            Self::AwsInstance => ProviderName::Aws,
            Self::GcpInstance => ProviderName::Gcp,
        }
    }

    /// Reports whether this kind is the machine itself rather than a record it boots from
    #[must_use]
    pub const fn is_machine(self) -> bool {
        matches!(
            self,
            Self::Droplet
                | Self::PnapServer
                | Self::LatServer
                | Self::AwsInstance
                | Self::GcpInstance
        )
    }

    /// Reports whether the provider bills for a resource of this kind
    ///
    /// A machine whose only created resources are unbilled, such as a Latitude.sh user data
    /// record before a server create refused for stock, has cost nothing.
    #[must_use]
    pub const fn is_billed(self) -> bool {
        !matches!(self, Self::LatUserData)
    }
}

impl ResourceKind for MachineKind {
    const ALL: &'static [Self] = &[
        Self::Droplet,
        Self::PnapServer,
        Self::LatServer,
        Self::LatUserData,
        Self::AwsInstance,
        Self::GcpInstance,
    ];

    // each provider writes and parses its own kind tags, so these only have to match them;
    // Latitude.sh's `server` repeats phoenixNAP's and GCP's `instance` repeats AWS's, so
    // nothing may parse a machine kind with `from_tag_name`
    fn tag_name(self) -> &'static str {
        match self {
            Self::Droplet => DoKind::Droplet.tag_name(),
            Self::PnapServer => PnapKind::Server.tag_name(),
            Self::LatServer => LatKind::Server.tag_name(),
            Self::LatUserData => LatKind::UserData.tag_name(),
            Self::AwsInstance => AwsKind::Instance.tag_name(),
            Self::GcpInstance => GcpKind::Instance.tag_name(),
        }
    }

    fn delete_rank(self) -> u8 {
        match self {
            Self::Droplet => DoKind::Droplet.delete_rank(),
            Self::PnapServer => PnapKind::Server.delete_rank(),
            Self::LatServer => LatKind::Server.delete_rank(),
            Self::LatUserData => LatKind::UserData.delete_rank(),
            Self::AwsInstance => AwsKind::Instance.delete_rank(),
            Self::GcpInstance => GcpKind::Instance.delete_rank(),
        }
    }
}

impl From<DoKind> for MachineKind {
    fn from(kind: DoKind) -> Self {
        match kind {
            DoKind::Droplet => Self::Droplet,
        }
    }
}

impl From<PnapKind> for MachineKind {
    fn from(kind: PnapKind) -> Self {
        match kind {
            PnapKind::Server => Self::PnapServer,
        }
    }
}

impl From<AwsKind> for MachineKind {
    fn from(kind: AwsKind) -> Self {
        match kind {
            AwsKind::Instance => Self::AwsInstance,
        }
    }
}

impl From<GcpKind> for MachineKind {
    fn from(kind: GcpKind) -> Self {
        match kind {
            GcpKind::Instance => Self::GcpInstance,
        }
    }
}

impl From<LatKind> for MachineKind {
    fn from(kind: LatKind) -> Self {
        match kind {
            LatKind::Server => Self::LatServer,
            LatKind::UserData => Self::LatUserData,
        }
    }
}

/// The places a class tries, in order, each at most once: phoenixNAP locations or
/// Latitude.sh sites
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Locations<L = Location>(Vec<L>);

/// A rejected location list
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("locations must be 1 to {MAX_LOCATIONS} distinct location codes")]
pub struct LocationsError;

impl<L: PartialEq> Locations<L> {
    /// Checks a location list: not empty, at most [`MAX_LOCATIONS`], no repeats
    pub fn new(locations: Vec<L>) -> Result<Self, LocationsError> {
        let repeated = locations
            .iter()
            .enumerate()
            .any(|(index, location)| locations[..index].contains(location));
        if locations.is_empty() || locations.len() > MAX_LOCATIONS || repeated {
            return Err(LocationsError);
        }

        Ok(Self(locations))
    }

    /// Returns the locations in the order they are tried
    #[must_use]
    pub fn as_slice(&self) -> &[L] {
        &self.0
    }
}

/// A phoenixNAP server and the locations it may be created in
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PnapPlacement {
    /// The server; its `location` is replaced by each location in turn
    pub server: ServerSpec,
    /// Where to try, first to last
    pub locations: Locations,
}

/// A Latitude.sh server and the sites it may be created in
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LatPlacement {
    /// The server; its `site` is replaced by each site in turn
    pub server: latitude::ServerSpec,
    /// Where to try, first to last
    pub sites: Locations<latitude::Slug>,
}

/// A Latitude.sh create request
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LatitudeSpec {
    /// The user data record, created first
    UserData(latitude::UserDataSpec),
    /// The server, tried in each site until one has stock
    Server(LatPlacement),
}

/// An Availability Zone and the subnet an instance is launched into there
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AwsZone {
    /// The zone, such as `us-east-1a`
    pub zone: AvailabilityZone,
    /// A subnet in that zone, such as the default VPC's
    pub subnet_id: SubnetId,
}

/// A create request for one resource of a machine
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MachineSpec {
    /// A DigitalOcean droplet
    DigitalOcean(DoSpec),
    /// A phoenixNAP server, tried in each location until one has stock
    PhoenixNap(PnapPlacement),
    /// A Latitude.sh user data record or server
    Latitude(LatitudeSpec),
    /// An AWS Spot instance, launched in whichever of its pools EC2 picks
    Aws(RegionalSpec),
    /// A GCP Compute Engine VM, tried across its ordered zones on stockout
    Gcp(Box<GcpInstanceSpec>),
}

impl CreateSpec for MachineSpec {
    type Kind = MachineKind;
    type Boot = TrustedBoot;

    fn kind(&self) -> MachineKind {
        match self {
            Self::DigitalOcean(spec) => spec.kind().into(),
            Self::PhoenixNap(_) => MachineKind::PnapServer,
            Self::Latitude(LatitudeSpec::UserData(_)) => MachineKind::LatUserData,
            Self::Latitude(LatitudeSpec::Server(_)) => MachineKind::LatServer,
            Self::Aws(_) => MachineKind::AwsInstance,
            Self::Gcp(_) => MachineKind::GcpInstance,
        }
    }
}

/// An optional provider's adapter, or why the Worker has none
#[derive(Clone, Debug)]
pub enum Optional<P> {
    /// Its settings are complete
    Configured(P),
    /// The operator retired this provider after draining its machines
    Disabled,
    /// None of its settings are set, so this deployment never used it
    Unset,
    /// Some of its settings are set but they do not build an adapter, such as one secret
    /// without the other; it may still have machines, which nothing can then see
    Broken(String),
}

impl<P> Optional<P> {
    /// Sorts the result of reading a provider's settings: an adapter, no settings, or an
    /// error
    pub fn from_settings<E: fmt::Display>(settings: Result<Option<P>, E>) -> Self {
        match settings {
            Ok(Some(adapter)) => Self::Configured(adapter),
            Ok(None) => Self::Unset,
            Err(error) => Self::Broken(error.to_string()),
        }
    }

    fn get(&self, name: &str, settings: &str) -> ProviderResult<&P> {
        match self {
            Self::Configured(adapter) => Ok(adapter),
            Self::Disabled => Err(ProviderError::new(
                ProviderErrorCode::Validation,
                false,
                format!("{name} is disabled on this Worker"),
            )),
            Self::Unset => Err(ProviderError::new(
                ProviderErrorCode::Validation,
                false,
                format!("{name} is not configured: set {settings}"),
            )),
            Self::Broken(error) => Err(broken(name, error)),
        }
    }
}

fn broken(name: &str, error: &str) -> ProviderError {
    ProviderError::new(
        ProviderErrorCode::Validation,
        false,
        format!("{name} settings are broken: {error}"),
    )
}

/// Every provider the machines app can use, as one [`Trusted`] [`CloudProvider`]
///
/// Each adapter must itself be trusted, so a machine's boot data never reaches a host
/// outside a controlled account.
///
/// Each provider is built on its own, so one provider's broken settings never stop another's
/// creates, deletes or sweep: without a provider, its own creates, deletes, reads and tag
/// searches fail with a validation error. The inventory omits unset and disabled providers and
/// lists a broken one as unlisted, since it may still have machines
pub struct Providers<D, P, L, A, G> {
    digitalocean: Optional<D>,
    phoenixnap: Optional<P>,
    latitude: Optional<L>,
    aws: Optional<A>,
    gcp: Optional<G>,
}

impl<D, P, L, A, G> Providers<D, P, L, A, G>
where
    D: CloudProvider<Trust = Trusted, Kind = DoKind, Spec = DoSpec>,
    P: CloudProvider<Trust = Trusted, Kind = PnapKind, Spec = PnapSpec>,
    L: CloudProvider<Trust = Trusted, Kind = LatKind, Spec = LatSpec>,
    A: CloudProvider<Trust = Trusted, Kind = AwsKind, Spec = RegionalSpec>,
    G: CloudProvider<Trust = Trusted, Kind = GcpKind, Spec = GcpInstanceSpec>,
{
    /// Combines the configured adapters
    pub const fn new(
        digitalocean: Optional<D>,
        phoenixnap: Optional<P>,
        latitude: Optional<L>,
        aws: Optional<A>,
        gcp: Optional<G>,
    ) -> Self {
        Self {
            digitalocean,
            phoenixnap,
            latitude,
            aws,
            gcp,
        }
    }

    /// Reports whether resources of `provider` can be created and cleaned up
    #[must_use]
    pub const fn has(&self, provider: ProviderName) -> bool {
        match provider {
            ProviderName::DigitalOcean => matches!(self.digitalocean, Optional::Configured(_)),
            ProviderName::PhoenixNap => matches!(self.phoenixnap, Optional::Configured(_)),
            ProviderName::Latitude => matches!(self.latitude, Optional::Configured(_)),
            ProviderName::Aws => matches!(self.aws, Optional::Configured(_)),
            ProviderName::Gcp => matches!(self.gcp, Optional::Configured(_)),
        }
    }

    fn digitalocean(&self) -> ProviderResult<&D> {
        self.digitalocean.get(
            "DigitalOcean",
            "DIGITALOCEAN_TOKEN and CLOUDLEASE_TAG_PREFIX",
        )
    }

    fn aws(&self) -> ProviderResult<&A> {
        self.aws.get(
            "AWS",
            "AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY and AWS_REGIONS",
        )
    }

    fn gcp(&self) -> ProviderResult<&G> {
        self.gcp
            .get("GCP", "GCP_SERVICE_ACCOUNT_KEY and GCP_PROJECT")
    }

    fn latitude(&self) -> ProviderResult<&L> {
        self.latitude
            .get("Latitude.sh", "LATITUDE_API_KEY and LATITUDE_PROJECT")
    }

    /// Creates the server in each site in turn until one has stock
    ///
    /// Like phoenixNAP's locations, only `SERVERS_OUT_OF_STOCK` moves on, since it means
    /// Latitude.sh created nothing.
    async fn create_latitude_server(
        &self,
        owner: &OwnerTags,
        placement: &LatPlacement,
    ) -> ProviderResult<ResourceId> {
        let latitude = self.latitude()?;
        let mut out_of_stock = Vec::new();
        for site in placement.sites.as_slice() {
            let spec = LatSpec::Server(latitude::ServerSpec {
                site: site.clone(),
                ..placement.server.clone()
            });
            match latitude.create(owner, &spec).await {
                Err(error) if error.code == ProviderErrorCode::NoCapacity => {
                    out_of_stock.push(site.as_str());
                }
                result => return result,
            }
        }

        Err(ProviderError::new(
            ProviderErrorCode::NoCapacity,
            false,
            format!(
                "Latitude.sh has no {} in stock at {}",
                placement.server.plan.as_str(),
                out_of_stock.join(", ")
            ),
        ))
    }

    fn phoenixnap(&self) -> ProviderResult<&P> {
        self.phoenixnap
            .get("phoenixNAP", "PNAP_CLIENT_ID and PNAP_CLIENT_SECRET")
    }

    /// Creates the server in each location in turn until one has stock
    ///
    /// Only a `NoCapacity` answer moves on: it means phoenixNAP created nothing. Any other
    /// failure may have created the server, so it ends the create for the lease's cleanup.
    async fn create_server(
        &self,
        owner: &OwnerTags,
        placement: &PnapPlacement,
    ) -> ProviderResult<ResourceId> {
        let phoenixnap = self.phoenixnap()?;
        let mut out_of_stock = Vec::new();
        for location in placement.locations.as_slice() {
            let spec = PnapSpec::Server(ServerSpec {
                location: location.clone(),
                ..placement.server.clone()
            });
            match phoenixnap.create(owner, &spec).await {
                Err(error) if error.code == ProviderErrorCode::NoCapacity => {
                    out_of_stock.push(location.as_str());
                }
                result => return result,
            }
        }

        Err(ProviderError::new(
            ProviderErrorCode::NoCapacity,
            false,
            format!(
                "phoenixNAP has no {} in stock at {}",
                placement.server.server_type.as_str(),
                out_of_stock.join(", ")
            ),
        ))
    }
}

/// The AWS calls a run object makes to learn what a Spot machine costs, beyond
/// [`CloudProvider`]
///
/// Each fails like any other AWS call when AWS is not configured.
pub trait SpotCalls {
    /// Launches an AWS machine as [`CloudProvider::create`] does, returning the pool EC2
    /// chose with the instance
    fn launch_aws(
        &self,
        owner: &OwnerTags,
        spec: &RegionalSpec,
    ) -> impl Future<Output = ProviderResult<LaunchedInstance>>;

    /// Reads one pool's Linux Spot price history in `region`, oldest first
    fn spot_price_history(
        &self,
        region: &AwsRegion,
        query: SpotPriceQuery,
    ) -> impl Future<Output = ProviderResult<Vec<SpotPricePoint>>>;

    /// Describes one AWS instance in `region`
    fn describe_aws_instance(
        &self,
        region: &AwsRegion,
        id: &ResourceId,
    ) -> impl Future<Output = ProviderResult<AwsInstance>>;
}

impl<D, P, L, A, G> SpotCalls for Providers<D, P, L, A, G>
where
    D: CloudProvider<Trust = Trusted, Kind = DoKind, Spec = DoSpec>,
    P: CloudProvider<Trust = Trusted, Kind = PnapKind, Spec = PnapSpec>,
    L: CloudProvider<Trust = Trusted, Kind = LatKind, Spec = LatSpec>,
    A: AwsSpotProvider,
    G: CloudProvider<Trust = Trusted, Kind = GcpKind, Spec = GcpInstanceSpec>,
{
    async fn launch_aws(
        &self,
        owner: &OwnerTags,
        spec: &RegionalSpec,
    ) -> ProviderResult<LaunchedInstance> {
        self.aws()?.launch(owner, spec).await
    }

    async fn spot_price_history(
        &self,
        region: &AwsRegion,
        query: SpotPriceQuery,
    ) -> ProviderResult<Vec<SpotPricePoint>> {
        self.aws()?.describe_spot_price_history(region, query).await
    }

    async fn describe_aws_instance(
        &self,
        region: &AwsRegion,
        id: &ResourceId,
    ) -> ProviderResult<AwsInstance> {
        self.aws()?.describe_instance(region, id).await
    }
}

/// The GCP call a run object makes to tell whether a VM is still starting, queued, or
/// running, beyond [`CloudProvider::presence`]
///
/// [`CloudProvider::presence`] counts a stopped or terminated VM as present because its disks
/// still bill until it is deleted; interruption checks need to know when Compute Engine
/// stopped the VM so the lease ends and deletes it right away instead of waiting out the
/// heartbeat.
pub trait GcpStatusProvider:
    CloudProvider<Trust = Trusted, Kind = GcpKind, Spec = GcpInstanceSpec>
{
    /// Reports whether the GCP instance is still starting, queued, or running
    fn is_instance_live(&self, id: &ResourceId) -> impl Future<Output = ProviderResult<bool>>;
}

impl<T, R> GcpStatusProvider for Gcp<T, R>
where
    T: HttpTransport,
    R: Runtime,
{
    async fn is_instance_live(&self, id: &ResourceId) -> ProviderResult<bool> {
        Ok(self
            .describe_instance(id)
            .await?
            .is_some_and(|instance| instance.is_live()))
    }
}

/// Reports whether a running machine is still live at its provider, for interruption checks
///
/// Differs from [`CloudProvider::presence`], which reports whether a billed resource still
/// exists so cleanup never returns a permit while stopped VMs or disks remain.
pub trait MachineLiveness {
    /// Reports whether the machine is still starting, queued, or running
    fn is_machine_live(
        &self,
        kind: MachineKind,
        id: &ResourceId,
    ) -> impl Future<Output = ProviderResult<bool>>;
}

impl<D, P, L, A, G> MachineLiveness for Providers<D, P, L, A, G>
where
    D: CloudProvider<Trust = Trusted, Kind = DoKind, Spec = DoSpec>,
    P: CloudProvider<Trust = Trusted, Kind = PnapKind, Spec = PnapSpec>,
    L: CloudProvider<Trust = Trusted, Kind = LatKind, Spec = LatSpec>,
    A: CloudProvider<Trust = Trusted, Kind = AwsKind, Spec = RegionalSpec>,
    G: GcpStatusProvider,
{
    async fn is_machine_live(&self, kind: MachineKind, id: &ResourceId) -> ProviderResult<bool> {
        match kind.into() {
            ProviderKind::Gcp(_) => self.gcp()?.is_instance_live(id).await,
            _ => Ok(matches!(self.presence(kind, id).await?, Presence::Present)),
        }
    }
}

/// One provider's own kind for a machine kind
enum ProviderKind {
    DigitalOcean(DoKind),
    PhoenixNap(PnapKind),
    Latitude(LatKind),
    Aws(AwsKind),
    Gcp(GcpKind),
}

impl From<MachineKind> for ProviderKind {
    fn from(kind: MachineKind) -> Self {
        match kind {
            MachineKind::Droplet => Self::DigitalOcean(DoKind::Droplet),
            MachineKind::PnapServer => Self::PhoenixNap(PnapKind::Server),
            MachineKind::LatServer => Self::Latitude(LatKind::Server),
            MachineKind::LatUserData => Self::Latitude(LatKind::UserData),
            MachineKind::AwsInstance => Self::Aws(AwsKind::Instance),
            MachineKind::GcpInstance => Self::Gcp(GcpKind::Instance),
        }
    }
}

/// Adds one provider's list to the inventory, or names the provider if its list failed
async fn add_optional<C>(
    into: &mut Inventory<MachineKind>,
    provider: ProviderName,
    adapter: &Optional<C>,
) where
    C: CloudProvider,
    C::Kind: Into<MachineKind>,
{
    let listed = match adapter {
        Optional::Configured(adapter) => adapter.inventory().await,
        Optional::Unset | Optional::Disabled => return,
        Optional::Broken(error) => Err(broken(provider.as_str(), error)),
    };

    add(into, provider, listed);
}

fn add<K: Into<MachineKind>>(
    into: &mut Inventory<MachineKind>,
    provider: ProviderName,
    listed: ProviderResult<Inventory<K>>,
) {
    let inventory = match listed {
        Ok(inventory) => inventory,
        Err(error) => {
            into.unlisted.push(Unlisted {
                provider: provider.as_str().to_owned(),
                error: error.to_string(),
            });
            return;
        }
    };

    into.managed
        .extend(inventory.managed.into_iter().map(|observed| Observed {
            id: observed.id,
            tags: ManagedTags {
                owner: observed.tags.owner,
                generation: observed.tags.generation,
                kind: observed.tags.kind.into(),
                ceiling: observed.tags.ceiling,
            },
        }));
    into.unrecognized.extend(inventory.unrecognized);
    into.unlisted.extend(inventory.unlisted);
}

impl<D, P, L, A, G> CloudProvider for Providers<D, P, L, A, G>
where
    D: CloudProvider<Trust = Trusted, Kind = DoKind, Spec = DoSpec>,
    P: CloudProvider<Trust = Trusted, Kind = PnapKind, Spec = PnapSpec>,
    L: CloudProvider<Trust = Trusted, Kind = LatKind, Spec = LatSpec>,
    A: CloudProvider<Trust = Trusted, Kind = AwsKind, Spec = RegionalSpec>,
    G: CloudProvider<Trust = Trusted, Kind = GcpKind, Spec = GcpInstanceSpec>,
{
    type Trust = Trusted;
    type Kind = MachineKind;
    type Spec = MachineSpec;

    async fn create(&self, owner: &OwnerTags, spec: &MachineSpec) -> ProviderResult<ResourceId> {
        match spec {
            MachineSpec::DigitalOcean(spec) => self.digitalocean()?.create(owner, spec).await,
            MachineSpec::PhoenixNap(placement) => self.create_server(owner, placement).await,
            MachineSpec::Latitude(LatitudeSpec::UserData(spec)) => {
                self.latitude()?
                    .create(owner, &LatSpec::UserData(spec.clone()))
                    .await
            }
            MachineSpec::Latitude(LatitudeSpec::Server(placement)) => {
                self.create_latitude_server(owner, placement).await
            }
            // one launch offers every pool, so there is nothing to fall through to here
            MachineSpec::Aws(spec) => self.aws()?.create(owner, spec).await,
            // the GCP adapter tries the spec's ordered zones in turn on stockout
            MachineSpec::Gcp(spec) => self.gcp()?.create(owner, spec).await,
        }
    }

    async fn delete(&self, kind: MachineKind, id: &ResourceId) -> ProviderResult<()> {
        match kind.into() {
            ProviderKind::DigitalOcean(kind) => self.digitalocean()?.delete(kind, id).await,
            ProviderKind::PhoenixNap(kind) => self.phoenixnap()?.delete(kind, id).await,
            ProviderKind::Latitude(kind) => self.latitude()?.delete(kind, id).await,
            ProviderKind::Aws(kind) => self.aws()?.delete(kind, id).await,
            ProviderKind::Gcp(kind) => self.gcp()?.delete(kind, id).await,
        }
    }

    async fn presence(&self, kind: MachineKind, id: &ResourceId) -> ProviderResult<Presence> {
        match kind.into() {
            ProviderKind::DigitalOcean(kind) => self.digitalocean()?.presence(kind, id).await,
            ProviderKind::PhoenixNap(kind) => self.phoenixnap()?.presence(kind, id).await,
            ProviderKind::Latitude(kind) => self.latitude()?.presence(kind, id).await,
            ProviderKind::Aws(kind) => self.aws()?.presence(kind, id).await,
            ProviderKind::Gcp(kind) => self.gcp()?.presence(kind, id).await,
        }
    }

    async fn find(
        &self,
        owner: &OwnerId,
        generation: Generation,
        kind: MachineKind,
    ) -> ProviderResult<Vec<ResourceId>> {
        match kind.into() {
            ProviderKind::DigitalOcean(kind) => {
                self.digitalocean()?.find(owner, generation, kind).await
            }
            ProviderKind::PhoenixNap(kind) => {
                self.phoenixnap()?.find(owner, generation, kind).await
            }
            ProviderKind::Latitude(kind) => self.latitude()?.find(owner, generation, kind).await,
            ProviderKind::Aws(kind) => self.aws()?.find(owner, generation, kind).await,
            ProviderKind::Gcp(kind) => self.gcp()?.find(owner, generation, kind).await,
        }
    }

    /// Lists every configured provider, naming each one whose list fails instead of failing
    ///
    /// A provider in the inventory's `unlisted` makes it incomplete: the sweep still deletes
    /// what the other providers listed, but returns no permit, since its resource may sit at
    /// the provider that failed. Each failing provider keeps its own alert streak, even when
    /// every list fails. Leases still end on their run objects' alarms meanwhile.
    async fn inventory(&self) -> ProviderResult<Inventory<MachineKind>> {
        let mut inventory = Inventory {
            managed: Vec::new(),
            unrecognized: Vec::new(),
            unlisted: Vec::new(),
        };
        add_optional(
            &mut inventory,
            ProviderName::DigitalOcean,
            &self.digitalocean,
        )
        .await;
        add_optional(&mut inventory, ProviderName::PhoenixNap, &self.phoenixnap).await;
        add_optional(&mut inventory, ProviderName::Latitude, &self.latitude).await;
        add_optional(&mut inventory, ProviderName::Aws, &self.aws).await;
        add_optional(&mut inventory, ProviderName::Gcp, &self.gcp).await;

        Ok(inventory)
    }
}

#[cfg(test)]
mod tests {
    use cloudlease_provider::phoenixnap::Location;

    use super::Locations;

    #[test]
    fn a_location_list_is_short_and_has_no_repeats() {
        let location = |code: &str| Location::parse(code).unwrap();

        assert!(Locations::new(vec![location("SEA"), location("NLD")]).is_ok());
        assert!(Locations::<Location>::new(Vec::new()).is_err());
        assert!(Locations::new(vec![location("SEA"), location("SEA")]).is_err());
        assert!(
            Locations::new(vec![
                location("SEA"),
                location("NLD"),
                location("PHX"),
                location("ASH")
            ])
            .is_err()
        );
    }
}
