//! Compute Engine VMs on Google Cloud, pinned to one project and one service account
//!
//! [`Gcp`] manages one kind, [`GcpKind::Instance`]: a Spot, On-Demand or Flex-start VM
//! whose boot disk and local SSDs are deleted with it. It is a [`Trusted`] provider: the
//! project is one cloudlease controls, and only it and the VM can read the boot script.
//!
//! - Pinning: [`GcpClientOptions`] refuses a key from any project but the pinned one, or
//!   any account but the expected one, and every URL is built under
//!   `compute/v1/projects/{project}/`. A VM gets the service account the spec names, which
//!   must belong to the pinned project, or none at all, never the project's default
//!   Compute Engine account.
//! - Tags: Compute Engine labels are keys and values, so the adapter writes the scheme's
//!   [pairs](TagScheme::render_pairs), checked against label syntax, and reads them back with
//!   [`TagScheme::classify_pairs`], leaving out Google's own `goog-` labels. An owner ID
//!   with uppercase letters cannot be a label value, so its create is refused before any call.
//! - Names: the instance name is `{p}-` followed by 16 hex digits of a SHA-256 over the
//!   prefix, owner and generation, and the [`ResourceId`] is `{zone}__{name}`: zones and
//!   names hold single dashes only, so the double underscore splits them exactly.
//! - Create: the spec's zones are tried in order. Each `instances.insert` carries a
//!   `requestId` derived from the owner, generation and zone, so a retried insert returns
//!   its first operation. The adapter polls the operation within its create budget, so a
//!   stockout reported only by the operation still moves on to the next zone. A regional quota
//!   failure skips the remaining zones in that region and tries the next region; a global quota,
//!   permission or validation failure stops at once; a stockout in every zone is
//!   [`ProviderErrorCode::NoCapacity`]. A queued Flex-start request returns its instance
//!   once Compute Engine shows it, without waiting out the queue.
//! - Deadline: every model sets `instanceTerminationAction` to `DELETE` whenever Compute
//!   Engine allows it (Spot preemption and any lease ceiling's `maxRunDuration`), so Compute
//!   Engine deletes the VM at about the ceiling even if every sweep fails. The timer starts
//!   only once the VM runs, so a queued Flex-start request takes its whole queue window off
//!   the run duration. Host-maintenance `TERMINATE` with `automaticRestart` off stops the VM
//!   without deleting it and clears its termination timestamp; `presence` and `inventory`
//!   still report stopped VMs so the reaper and tag sweep delete them.
//! - Lists: inventory and find list every instance in the project, across zones and pages,
//!   and classify labels exactly rather than trusting a server-side filter. A list that
//!   reports an unreachable zone fails, so the sweep never takes a partial view as complete.
//!
//! - [`auth`]: service account keys and the RS256 JWT grant
//! - [`client`]: the pinned REST client
//! - [`spec`]: the typed create request

pub mod auth;
pub mod client;
pub mod spec;

use std::{collections::BTreeSet, time::Duration};

use cloudlease_core::{
    ids::{Generation, OwnerId, ResourceId},
    sweep::{Inventory, Observed, Unrecognized},
    tags::{OwnerTags, ResourceKind, TagMatch, TagScheme, UnrecognizedReason},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub use auth::{
    ASSERTION_LIFETIME_SECS, COMPUTE_SCOPE, DEFAULT_TOKEN_ENDPOINT, GcpProjectId,
    GcpServiceAccountEmail, GcpServiceAccountKey,
};
pub use client::{
    GcpClient, GcpClientOptions, WireInstance, WireOperation, WireOperationError,
    WireOperationErrors, WireScheduling,
};
pub use spec::{
    BOOT_DISK_GIB, GcpAccelerator, GcpAcceleratorType, GcpBootDisk, GcpDiskType, GcpFlexQueue,
    GcpHyperdiskPerformance, GcpImageRef, GcpInstanceName, GcpInstanceSpec, GcpMachineType,
    GcpNetworkConfig, GcpNetworkName, GcpOperationName, GcpProvisioningModel, GcpRequestId,
    GcpStartupScript, GcpZone, GcpZones, MAX_FLEX_QUEUE, MAX_FLEX_RUN_DURATION, MAX_RUN_DURATION,
    MAX_STARTUP_SCRIPT_BYTES, MAX_ZONES, MIN_FLEX_QUEUE, MIN_FLEX_RUN_DURATION, MIN_RUN_DURATION,
};

use crate::{
    error::{ProviderError, ProviderErrorCode, ProviderResult},
    http::{HttpTransport, Runtime},
    provider::{CloudProvider, CreateSpec, Presence},
    rest::millis,
    trust::{Trusted, TrustedBoot},
};
use client::{safe_code, safe_message};

/// The longest one create spends across its zones and operation polls by default, kept
/// under [`CREATE_BUDGET`](cloudlease_core::holding::CREATE_BUDGET) so the adapter reports
/// its own outcome before the owner abandons the call
pub const DEFAULT_CREATE_BUDGET: Duration = Duration::from_secs(75);

/// How often a create polls its insert operation by default
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// How long a queued Flex-start create polls its operation by default before it returns
/// the instance that waits for capacity
pub const DEFAULT_QUEUED_SETTLE: Duration = Duration::from_secs(20);

/// The longest a zone's last instance read may take, kept back from the create budget
const FINAL_CHECK_RESERVE: Duration = Duration::from_secs(10);

/// The least budget left for a create to start on another zone
const MIN_ZONE_BUDGET: Duration = Duration::from_secs(15);

const NAME_HEX_DIGITS: usize = 16;

// Google sets labels with this prefix on resources its own products manage
const GOOGLE_LABEL_PREFIX: &str = "goog-";

const MAX_LABEL_BYTES: usize = 63;

/// A Compute Engine resource kind cloudlease manages
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum GcpKind {
    /// A VM with its boot disk and local SSDs
    Instance,
}

impl ResourceKind for GcpKind {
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

impl CreateSpec for GcpInstanceSpec {
    type Kind = GcpKind;
    type Boot = TrustedBoot;

    fn kind(&self) -> GcpKind {
        GcpKind::Instance
    }
}

/// The zone and name a [`ResourceId`] encodes as `{zone}__{name}`
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcpInstanceRef {
    /// The zone
    pub zone: GcpZone,
    /// The instance name
    pub name: GcpInstanceName,
}

impl GcpInstanceRef {
    /// Encodes the reference as a resource ID
    pub fn to_resource_id(&self) -> ProviderResult<ResourceId> {
        ResourceId::parse(format!("{}__{}", self.zone.as_str(), self.name.as_str()))
            .map_err(|_| ProviderError::validation("the GCP instance reference is too long"))
    }

    /// Decodes a resource ID, refusing any that [`Self::to_resource_id`] could not give
    pub fn from_resource_id(id: &ResourceId) -> ProviderResult<Self> {
        let invalid = || ProviderError::validation("the resource ID is not a GCP {zone}__{name}");
        let (zone, name) = id.as_str().split_once("__").ok_or_else(invalid)?;

        Ok(Self {
            zone: GcpZone::parse(zone).map_err(|_| invalid())?,
            name: GcpInstanceName::parse(name).map_err(|_| invalid())?,
        })
    }
}

/// An instance's lifecycle status
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GcpInstanceStatus {
    /// Waiting to acquire capacity, such as a queued Flex-start request
    Pending,
    /// Resources are being allocated
    Provisioning,
    /// Resources are acquired and the VM is preparing to boot
    Staging,
    /// Booting or running
    Running,
    /// Graceful shutdown is in progress before the VM enters `STOPPING`
    PendingStop,
    /// Being stopped, such as after a Spot preemption or at its run duration
    Stopping,
    /// Being suspended
    Suspending,
    /// Suspended
    Suspended,
    /// Being repaired after an internal error or host failure
    Repairing,
    /// Stopped; its disks still exist and bill until it is deleted
    Terminated,
    /// A status this adapter does not know, as Compute Engine spelled it
    Other(String),
}

impl GcpInstanceStatus {
    /// Parses a Compute Engine status
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "PENDING" => Self::Pending,
            "PROVISIONING" => Self::Provisioning,
            "STAGING" => Self::Staging,
            "RUNNING" => Self::Running,
            "PENDING_STOP" => Self::PendingStop,
            "STOPPING" => Self::Stopping,
            "SUSPENDING" => Self::Suspending,
            "SUSPENDED" => Self::Suspended,
            "REPAIRING" => Self::Repairing,
            "TERMINATED" => Self::Terminated,
            other => Self::Other(safe_code(other)),
        }
    }

    /// Reports whether the VM is starting or running, rather than stopped or on its way to
    /// stopping
    ///
    /// An unknown status counts as live, so a status Compute Engine adds later never reads
    /// as an interruption.
    #[must_use]
    pub const fn is_live(&self) -> bool {
        !matches!(
            self,
            Self::PendingStop
                | Self::Stopping
                | Self::Suspending
                | Self::Suspended
                | Self::Terminated
        )
    }
}

/// An instance as [`Gcp::describe_instance`] reports it
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcpInstance {
    /// The zone and name
    pub reference: GcpInstanceRef,
    /// The status
    pub status: GcpInstanceStatus,
    /// The machine type name, such as `g2-standard-4`
    pub machine_type: String,
    /// The provisioning model, such as `SPOT`, `STANDARD` or `FLEX_START`
    pub provisioning_model: Option<String>,
    /// How its labels relate to the adapter's tag scheme
    pub tags: TagMatch<GcpKind>,
}

impl GcpInstance {
    /// Reports whether the VM is starting or running; see [`GcpInstanceStatus::is_live`]
    #[must_use]
    pub const fn is_live(&self) -> bool {
        self.status.is_live()
    }
}

/// How an insert operation ended within the time a create gave it
enum Settled {
    Created,
    Failed(ProviderError),
    Pending,
}

/// The Compute Engine adapter for one pinned project and one app's tag scheme
pub struct Gcp<T, R> {
    client: GcpClient<T, R>,
    scheme: TagScheme,
    create_budget: Duration,
    poll_interval: Duration,
    queued_settle: Duration,
}

impl<T: HttpTransport, R: Runtime> Gcp<T, R> {
    /// Creates an adapter that manages instances with `scheme`'s labels in the client's
    /// pinned project
    pub const fn new(client: GcpClient<T, R>, scheme: TagScheme) -> Self {
        Self {
            client,
            scheme,
            create_budget: DEFAULT_CREATE_BUDGET,
            poll_interval: DEFAULT_POLL_INTERVAL,
            queued_settle: DEFAULT_QUEUED_SETTLE,
        }
    }

    /// Replaces how long one create may spend across zones and operation polls
    ///
    /// It must leave room for one zone and stay within
    /// [`CREATE_BUDGET`](cloudlease_core::holding::CREATE_BUDGET).
    pub fn with_create_budget(mut self, budget: Duration) -> ProviderResult<Self> {
        if budget < MIN_ZONE_BUDGET + FINAL_CHECK_RESERVE
            || budget > cloudlease_core::holding::CREATE_BUDGET
        {
            return Err(ProviderError::validation(
                "the GCP create budget must be from 25 seconds through the lease create budget",
            ));
        }
        self.create_budget = budget;
        Ok(self)
    }

    /// Replaces how often a create polls its insert operation, and how long a queued
    /// Flex-start create polls before it returns the waiting instance
    pub fn with_polling(
        mut self,
        interval: Duration,
        queued_settle: Duration,
    ) -> ProviderResult<Self> {
        if interval.is_zero() || queued_settle < interval {
            return Err(ProviderError::validation(
                "the GCP poll interval must be positive and no longer than the queued settle time",
            ));
        }
        self.poll_interval = interval;
        self.queued_settle = queued_settle;
        Ok(self)
    }

    /// Returns the REST client
    pub const fn client(&self) -> &GcpClient<T, R> {
        &self.client
    }

    /// Returns the tag scheme
    pub const fn scheme(&self) -> &TagScheme {
        &self.scheme
    }

    /// Returns the pinned project
    #[must_use]
    pub const fn project(&self) -> &GcpProjectId {
        self.client.project()
    }

    /// Returns the pinned service account the adapter authenticates as
    #[must_use]
    pub const fn service_account_email(&self) -> &GcpServiceAccountEmail {
        self.client.service_account_email()
    }

    /// Returns the instance name for one owner and generation
    pub fn instance_name(
        &self,
        owner: &OwnerId,
        generation: Generation,
    ) -> ProviderResult<GcpInstanceName> {
        let prefix = self.scheme.prefix();
        let digest = Sha256::new()
            .chain_update(prefix.as_str())
            .chain_update([0])
            .chain_update(owner.as_str())
            .chain_update([0])
            .chain_update(generation.to_string())
            .finalize();

        GcpInstanceName::parse(format!("{prefix}-{}", hex(&digest[..NAME_HEX_DIGITS / 2])))
    }

    /// Returns the `requestId` of one owner and generation's insert in `zone`
    pub fn request_id(&self, owner: &OwnerTags, zone: &GcpZone) -> ProviderResult<GcpRequestId> {
        let digest = Sha256::new()
            .chain_update(self.scheme.prefix().as_str())
            .chain_update([0])
            .chain_update(owner.owner.as_str())
            .chain_update([0])
            .chain_update(owner.generation.to_string())
            .chain_update([0])
            .chain_update(zone.as_str())
            .finalize();
        let mut bytes = [0_u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        // an RFC 9562 version 8 UUID: name-derived, with the variant bits set
        bytes[6] = (bytes[6] & 0x0f) | 0x80;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let hex = hex(&bytes);

        GcpRequestId::parse(format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        ))
    }

    /// Returns the exact labels an instance gets, refusing any Compute Engine would not
    /// accept or that start with Google's reserved `goog-` prefix
    pub fn labels(&self, owner: &OwnerTags) -> ProviderResult<Map<String, Value>> {
        let mut labels = Map::new();
        for (key, value) in self.scheme.render_pairs(owner, GcpKind::Instance) {
            if key.starts_with(GOOGLE_LABEL_PREFIX) {
                return Err(ProviderError::validation(format!(
                    "{key} uses Google's reserved {GOOGLE_LABEL_PREFIX} label prefix"
                )));
            }
            if !is_label_key(&key) || !is_label_value(&value) {
                return Err(ProviderError::validation(format!(
                    "{key}={value} is not a GCP label: keys and values take lowercase letters, digits, dashes and underscores, at most 63 each"
                )));
            }
            labels.insert(key, Value::String(value));
        }

        Ok(labels)
    }

    /// Classifies an instance's labels, leaving out Google's own `goog-` labels
    #[must_use]
    pub fn classify(&self, instance: &WireInstance) -> TagMatch<GcpKind> {
        let pairs: Vec<_> = instance
            .labels
            .iter()
            .filter(|(key, _)| !key.starts_with(GOOGLE_LABEL_PREFIX))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();

        self.scheme.classify_pairs(&pairs)
    }

    /// Renders the `instances.insert` body for one zone at `now_millis`
    ///
    /// The lease ceiling becomes `maxRunDuration`, counted from `now_millis` less any
    /// Flex-start queue window and capped at the model's maximum, so Compute Engine never
    /// runs the VM much past it even if it starts at the end of the queue window. A ceiling
    /// closer than the model's minimum is refused, and a Flex-start VM needs one.
    pub fn instance_body(
        &self,
        owner: &OwnerTags,
        spec: &GcpInstanceSpec,
        zone: &GcpZone,
        now_millis: u64,
    ) -> ProviderResult<Value> {
        let project = self.project().as_str();
        let name = self.instance_name(&owner.owner, owner.generation)?;
        let labels = self.labels(owner)?;
        if let Some(account) = &spec.vm_service_account
            && !account.belongs_to(self.project())
        {
            return Err(ProviderError::validation(format!(
                "the VM service account {} is not in the pinned project {project}",
                account.as_str()
            )));
        }

        let mut boot_params = json!({
            "sourceImage": spec.source_image.as_str(),
            "diskSizeGb": spec.boot_disk.size_gib().to_string(),
            "diskType": format!(
                "zones/{}/diskTypes/{}",
                zone.as_str(),
                spec.boot_disk.disk_type().api_name()
            ),
            "labels": labels.clone(),
        });
        if let GcpDiskType::HyperdiskBalanced(performance) = spec.boot_disk.disk_type() {
            if let Some(iops) = performance.provisioned_iops {
                boot_params["provisionedIops"] = Value::String(iops.to_string());
            }
            if let Some(throughput) = performance.provisioned_throughput_mibps {
                boot_params["provisionedThroughput"] = Value::String(throughput.to_string());
            }
        }
        let mut disks = vec![json!({
            "boot": true,
            "autoDelete": true,
            "type": "PERSISTENT",
            "initializeParams": boot_params,
        })];
        disks.extend((0..spec.local_ssd_count).map(|_| {
            json!({
                "type": "SCRATCH",
                "autoDelete": true,
                "interface": "NVME",
                "initializeParams": {
                    "diskType": format!("zones/{}/diskTypes/local-ssd", zone.as_str()),
                },
            })
        }));

        let mut interface = json!({
            "network": format!(
                "projects/{project}/global/networks/{}",
                spec.network.network.as_str()
            ),
        });
        if let Some(subnetwork) = &spec.network.subnetwork {
            interface["subnetwork"] = Value::String(format!(
                "projects/{project}/regions/{}/subnetworks/{}",
                zone.region(),
                subnetwork.as_str()
            ));
        }
        if spec.network.gvnic {
            interface["nicType"] = Value::String("GVNIC".to_owned());
        }
        if spec.network.assign_public_ip {
            interface["accessConfigs"] =
                json!([{ "type": "ONE_TO_ONE_NAT", "name": "External NAT" }]);
        }

        // no scopes: the VM can reach nothing through the metadata server's token unless
        // the account is granted roles and the guest asks for a scope it cannot get
        let service_accounts = spec.vm_service_account.as_ref().map_or_else(
            || json!([]),
            |account| json!([{ "email": account.as_str(), "scopes": [] }]),
        );

        let mut scheduling = json!({
            "provisioningModel": spec.provisioning.api_name(),
            "automaticRestart": false,
            "onHostMaintenance": "TERMINATE",
        });
        match run_duration(owner, spec.provisioning, now_millis)? {
            Some(seconds) => {
                scheduling["instanceTerminationAction"] = Value::String("DELETE".to_owned());
                scheduling["maxRunDuration"] = json!({ "seconds": seconds.to_string() });
            }
            // an On-Demand VM without a ceiling has no run duration, and Compute Engine
            // takes a termination action only with one
            None if spec.provisioning == GcpProvisioningModel::OnDemand => {}
            None => {
                scheduling["instanceTerminationAction"] = Value::String("DELETE".to_owned());
            }
        }

        let mut body = json!({
            "name": name.as_str(),
            "machineType": format!(
                "zones/{}/machineTypes/{}",
                zone.as_str(),
                spec.machine_type.as_str()
            ),
            "labels": labels,
            "disks": disks,
            "networkInterfaces": [interface],
            "serviceAccounts": service_accounts,
            "metadata": { "items": [
                { "key": "startup-script", "value": spec.startup_script.as_str() },
                { "key": "enable-oslogin", "value": "FALSE" },
                // disabling OS Login falls back to metadata SSH keys, so block project-wide ones
                { "key": "block-project-ssh-keys", "value": "TRUE" },
            ] },
            "scheduling": scheduling,
        });
        if !spec.accelerators.is_empty() {
            body["guestAccelerators"] = spec
                .accelerators
                .iter()
                .map(|accelerator| {
                    json!({
                        "acceleratorType": format!(
                            "zones/{}/acceleratorTypes/{}",
                            zone.as_str(),
                            accelerator.accelerator_type.as_str()
                        ),
                        "acceleratorCount": accelerator.count.get(),
                    })
                })
                .collect();
        }
        if let GcpProvisioningModel::FlexStart(queue) = spec.provisioning {
            // Flex-start capacity comes from the Dynamic Workload Scheduler, never a
            // reservation
            body["reservationAffinity"] = json!({ "consumeReservationType": "NO_RESERVATION" });
            // Compute Engine requires the wait on every standalone Flex-start request, and
            // zero asks for capacity only if it is free now
            body["params"] = json!({
                "requestValidForDuration": { "seconds": queue.as_secs().to_string() },
            });
        }

        Ok(body)
    }

    /// Describes one instance, or `None` when it does not exist
    pub async fn describe_instance(&self, id: &ResourceId) -> ProviderResult<Option<GcpInstance>> {
        let reference = GcpInstanceRef::from_resource_id(id)?;
        let Some(instance) = self
            .client
            .get_instance(&reference.zone, &reference.name, None)
            .await?
        else {
            return Ok(None);
        };

        Ok(Some(GcpInstance {
            tags: self.classify(&instance),
            status: GcpInstanceStatus::parse(&instance.status),
            machine_type: instance.machine_type_name().to_owned(),
            provisioning_model: instance.scheduling.provisioning_model.clone(),
            reference,
        }))
    }

    async fn create_instance(
        &self,
        owner: &OwnerTags,
        spec: &GcpInstanceSpec,
    ) -> ProviderResult<ResourceId> {
        let runtime = self.client.runtime();
        let deadline = runtime
            .now_millis()
            .saturating_add(millis(self.create_budget));
        let name = self.instance_name(&owner.owner, owner.generation)?;
        // refused before any call, so a spec that cannot work never reaches a zone
        self.instance_body(owner, spec, &spec.zones.as_slice()[0], runtime.now_millis())?;

        let mut stockouts: Vec<String> = Vec::new();
        let mut exhausted_regions: BTreeSet<&str> = BTreeSet::new();
        let mut last_quota: Option<ProviderError> = None;
        for (index, zone) in spec.zones.as_slice().iter().enumerate() {
            if exhausted_regions.contains(zone.region()) {
                continue;
            }
            let left = deadline.saturating_sub(runtime.now_millis());
            if left < millis(MIN_ZONE_BUDGET) {
                let untried: Vec<&str> = spec.zones.as_slice()[index..]
                    .iter()
                    .filter(|candidate| !exhausted_regions.contains(candidate.region()))
                    .map(GcpZone::as_str)
                    .collect();
                let tried = if stockouts.is_empty() {
                    String::new()
                } else {
                    format!(" after stockouts in {}", stockouts.join(", "))
                };
                return Err(ProviderError::new(
                    ProviderErrorCode::Timeout,
                    false,
                    safe_message(&format!(
                        "the create budget ran out before trying {}{tried}",
                        untried.join(", ")
                    )),
                ));
            }

            let reference = GcpInstanceRef {
                zone: zone.clone(),
                name: name.clone(),
            };
            let body = self.instance_body(owner, spec, zone, runtime.now_millis())?;
            let request_id = self.request_id(owner, zone)?;
            let operation = match self
                .client
                .insert_instance(zone, &request_id, &body, Some(deadline))
                .await
            {
                Ok(operation) => operation,
                Err(error) if error.code == ProviderErrorCode::NoCapacity => {
                    stockouts.push(format!("{} ({})", zone.as_str(), error.message()));
                    continue;
                }
                Err(error) if is_regional_quota(&error, zone.region()) => {
                    exhausted_regions.insert(zone.region());
                    last_quota = Some(error);
                    continue;
                }
                Err(error) if error.code == ProviderErrorCode::Conflict => {
                    return self.adopt(owner, &reference, error, deadline).await;
                }
                Err(error) => return Err(error),
            };

            match self
                .settle(zone, operation, spec.provisioning, deadline)
                .await
            {
                Settled::Created => return reference.to_resource_id(),
                Settled::Failed(error) if error.code == ProviderErrorCode::NoCapacity => {
                    stockouts.push(format!("{} ({})", zone.as_str(), error.message()));
                }
                Settled::Failed(error) if is_regional_quota(&error, zone.region()) => {
                    exhausted_regions.insert(zone.region());
                    last_quota = Some(error);
                }
                Settled::Failed(error) => return Err(error),
                Settled::Pending => return self.pending(&reference, deadline).await,
            }
        }

        if let Some(error) = last_quota {
            return Err(error);
        }
        Err(no_capacity(spec, &stockouts))
    }

    /// Polls an insert operation until it ends or the create's time for it runs out
    async fn settle(
        &self,
        zone: &GcpZone,
        mut operation: WireOperation,
        provisioning: GcpProvisioningModel,
        deadline: u64,
    ) -> Settled {
        let runtime = self.client.runtime();
        let mut poll_until = deadline.saturating_sub(millis(FINAL_CHECK_RESERVE));
        if provisioning.queue().is_some() {
            // a queued request's operation runs until capacity comes or the window ends,
            // so the create returns its waiting instance rather than the outcome
            poll_until = poll_until.min(
                runtime
                    .now_millis()
                    .saturating_add(millis(self.queued_settle)),
            );
        }

        loop {
            if operation.is_done() {
                return operation
                    .failure("insert instance")
                    .map_or(Settled::Created, Settled::Failed);
            }
            if runtime
                .now_millis()
                .saturating_add(millis(self.poll_interval))
                > poll_until
            {
                return Settled::Pending;
            }
            runtime.sleep(self.poll_interval).await;

            let Ok(name) = GcpOperationName::parse(&operation.name) else {
                return Settled::Failed(ProviderError::invalid_response(
                    "Compute Engine returned an invalid operation name",
                ));
            };
            match self
                .client
                .get_operation(zone, &name, Some(poll_until.max(runtime.now_millis() + 1)))
                .await
            {
                Ok(next) => operation = next,
                // the insert was accepted, so whether the instance exists decides
                Err(_) => return Settled::Pending,
            }
        }
    }

    /// Returns an instance whose insert had not ended, if Compute Engine shows it
    ///
    /// A visible `PENDING` or `PROVISIONING` instance (such as a queued Flex-start VM or a
    /// slow insert) may still fail provisioning asynchronously, in which case later reads
    /// report it absent or not live; returning its ID lets the owner track and delete it
    /// directly. An instance that does not show yet may still appear, and the lease's
    /// cleanup finds it by its labels, so the create reports a timeout rather than a
    /// stockout.
    async fn pending(
        &self,
        reference: &GcpInstanceRef,
        deadline: u64,
    ) -> ProviderResult<ResourceId> {
        let deadline = deadline.max(self.client.runtime().now_millis() + 1);
        match self
            .client
            .get_instance(&reference.zone, &reference.name, Some(deadline))
            .await?
        {
            Some(_) => reference.to_resource_id(),
            None => Err(ProviderError::new(
                ProviderErrorCode::Timeout,
                false,
                format!(
                    "the insert of {} in {} did not finish within the create budget",
                    reference.name.as_str(),
                    reference.zone.as_str()
                ),
            )),
        }
    }

    /// Returns the instance an insert conflicted with, if it carries exactly the owner's
    /// labels
    async fn adopt(
        &self,
        owner: &OwnerTags,
        reference: &GcpInstanceRef,
        conflict: ProviderError,
        deadline: u64,
    ) -> ProviderResult<ResourceId> {
        let Some(instance) = self
            .client
            .get_instance(&reference.zone, &reference.name, Some(deadline))
            .await?
        else {
            return Err(conflict);
        };

        match self.classify(&instance) {
            TagMatch::Managed(tags) if tags == owner.with_kind(GcpKind::Instance) => {
                reference.to_resource_id()
            }
            _ => Err(ProviderError::new(
                ProviderErrorCode::InvariantViolation,
                false,
                format!(
                    "instance {} in {} exists without this owner and generation's labels",
                    reference.name.as_str(),
                    reference.zone.as_str()
                ),
            )),
        }
    }

    /// Lists and classifies every instance in the project
    async fn classified(&self) -> ProviderResult<Vec<Result<Observed<GcpKind>, Unrecognized>>> {
        let instances = self.client.list_all_instances().await?;

        Ok(instances
            .into_iter()
            .filter_map(|instance| self.classify_instance(instance))
            .collect())
    }

    fn classify_instance(
        &self,
        instance: WireInstance,
    ) -> Option<Result<Observed<GcpKind>, Unrecognized>> {
        let reason = match self.classify(&instance) {
            TagMatch::Foreign => return None,
            TagMatch::Managed(tags) => {
                let id = GcpZone::parse(instance.zone_name())
                    .ok()
                    .zip(GcpInstanceName::parse(&instance.name).ok())
                    .and_then(|(zone, name)| GcpInstanceRef { zone, name }.to_resource_id().ok());
                match id {
                    Some(id) => return Some(Ok(Observed { id, tags })),
                    None => UnrecognizedReason::InvalidValue,
                }
            }
            TagMatch::Unrecognized(reason) => reason,
        };

        Some(Err(Unrecognized {
            provider_kind: GcpKind::Instance.tag_name().to_owned(),
            id: format!("{}__{}", instance.zone_name(), instance.name),
            name: instance.name.clone(),
            reason,
            tags: instance
                .labels
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect(),
        }))
    }
}

impl<T: HttpTransport, R: Runtime> CloudProvider for Gcp<T, R> {
    type Trust = Trusted;
    type Kind = GcpKind;
    type Spec = GcpInstanceSpec;

    async fn create(
        &self,
        owner: &OwnerTags,
        spec: &GcpInstanceSpec,
    ) -> ProviderResult<ResourceId> {
        self.create_instance(owner, spec).await
    }

    async fn delete(&self, kind: GcpKind, id: &ResourceId) -> ProviderResult<()> {
        let GcpKind::Instance = kind;
        let reference = GcpInstanceRef::from_resource_id(id)?;

        self.client
            .delete_instance(&reference.zone, &reference.name)
            .await
    }

    async fn presence(&self, kind: GcpKind, id: &ResourceId) -> ProviderResult<Presence> {
        let GcpKind::Instance = kind;
        let reference = GcpInstanceRef::from_resource_id(id)?;
        // a stopped VM's disks still bill, so any status counts as present until the
        // instance is gone; Compute Engine reads are consistent, so not found is absent
        match self
            .client
            .get_instance(&reference.zone, &reference.name, None)
            .await?
        {
            Some(_) => Ok(Presence::Present),
            None => Ok(Presence::Absent),
        }
    }

    async fn find(
        &self,
        owner: &OwnerId,
        generation: Generation,
        kind: GcpKind,
    ) -> ProviderResult<Vec<ResourceId>> {
        let GcpKind::Instance = kind;

        Ok(self
            .classified()
            .await?
            .into_iter()
            .filter_map(Result::ok)
            .filter(|observed| {
                observed.tags.owner == *owner && observed.tags.generation == generation
            })
            .map(|observed| observed.id)
            .collect())
    }

    async fn inventory(&self) -> ProviderResult<Inventory<GcpKind>> {
        let mut inventory = Inventory {
            managed: Vec::new(),
            unrecognized: Vec::new(),
            // a zone that fails to list fails the whole inventory, so none is ever unlisted
            unlisted: Vec::new(),
        };
        for entry in self.classified().await? {
            match entry {
                Ok(observed) => inventory.managed.push(observed),
                Err(unrecognized) => inventory.unrecognized.push(unrecognized),
            }
        }

        Ok(inventory)
    }
}

/// Returns the `maxRunDuration` in seconds for a lease ceiling at `now_millis`
fn run_duration(
    owner: &OwnerTags,
    provisioning: GcpProvisioningModel,
    now_millis: u64,
) -> ProviderResult<Option<u64>> {
    let Some(ceiling) = owner.ceiling else {
        return match provisioning {
            GcpProvisioningModel::FlexStart(_) => Err(ProviderError::validation(
                "a Flex-start VM needs a lease ceiling for its run duration",
            )),
            GcpProvisioningModel::Spot | GcpProvisioningModel::OnDemand => Ok(None),
        };
    };
    let (minimum, maximum) = provisioning.run_duration_bounds();
    // whole seconds, rounded down, so Compute Engine stops the VM no later than the ceiling
    let left = ceiling
        .as_unix_seconds()
        .saturating_sub(now_millis.div_ceil(1_000));
    // the timer starts when the VM runs, which a queued Flex-start VM may do only at the
    // end of its queue window
    let queue = provisioning
        .queue()
        .map_or(0, |queue| u64::from(queue.as_secs()));
    let run = left.saturating_sub(queue);
    if run < minimum.as_secs() {
        let after_queue = if queue > 0 {
            format!(", {run} after its {queue}-second queue window")
        } else {
            String::new()
        };
        return Err(ProviderError::validation(format!(
            "the lease ceiling is {left} seconds away{after_queue}; a {} VM needs at least {} seconds",
            provisioning.api_name(),
            minimum.as_secs()
        )));
    }

    Ok(Some(run.min(maximum.as_secs())))
}

fn no_capacity(spec: &GcpInstanceSpec, stockouts: &[String]) -> ProviderError {
    let mut message = format!(
        "GCP has no {} capacity for {}",
        spec.provisioning.api_name(),
        spec.machine_type.as_str()
    );
    if !stockouts.is_empty() {
        message.push_str(&format!(" in {}", stockouts.join(", ")));
    }

    ProviderError::new(ProviderErrorCode::NoCapacity, false, safe_message(&message))
}

fn is_regional_quota(error: &ProviderError, region: &str) -> bool {
    if error.code != ProviderErrorCode::QuotaExceeded {
        return false;
    }
    let needle = format!("in region {region}");
    error.message().match_indices(&needle).any(|(start, _)| {
        error.message()[start + needle.len()..]
            .chars()
            .next()
            .is_none_or(|ch| !(ch.is_ascii_alphanumeric() || ch == '-'))
    })
}

fn is_label_key(key: &str) -> bool {
    key.starts_with(|character: char| character.is_ascii_lowercase()) && is_label_value(key)
}

fn is_label_value(value: &str) -> bool {
    value.len() <= MAX_LABEL_BYTES
        && value.chars().all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || character == '-'
                || character == '_'
        })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use cloudlease_core::ids::ResourceId;

    use super::{GcpInstanceRef, GcpInstanceStatus, is_label_key, is_label_value};

    #[test]
    fn resource_ids_round_trip_zone_and_name_exactly() {
        let id = ResourceId::parse("us-central1-a__cl-0123456789abcdef").unwrap();
        let reference = GcpInstanceRef::from_resource_id(&id).unwrap();
        assert_eq!(reference.zone.as_str(), "us-central1-a");
        assert_eq!(reference.name.as_str(), "cl-0123456789abcdef");
        assert_eq!(reference.to_resource_id().unwrap(), id);

        for invalid in [
            "us-central1-a",
            "us-central1-a__",
            "__cl-1",
            "us-central1-a__cl_1",
            "us-central1-a__cl-1__x",
            "us-central1__cl-1",
            "US-central1-a__cl-1",
            "i-0123456789abcdef0",
        ] {
            let id = ResourceId::parse(invalid).unwrap();
            assert!(GcpInstanceRef::from_resource_id(&id).is_err(), "{invalid}");
        }
    }

    #[test]
    fn statuses_that_stop_the_vm_are_not_live() {
        assert_eq!(
            GcpInstanceStatus::parse("PENDING"),
            GcpInstanceStatus::Pending
        );
        assert_eq!(
            GcpInstanceStatus::parse("PENDING_STOP"),
            GcpInstanceStatus::PendingStop
        );
        for status in [
            "PENDING",
            "PROVISIONING",
            "STAGING",
            "RUNNING",
            "REPAIRING",
            "FUTURE_STATUS",
        ] {
            assert!(GcpInstanceStatus::parse(status).is_live(), "{status}");
        }
        for status in [
            "PENDING_STOP",
            "STOPPING",
            "SUSPENDING",
            "SUSPENDED",
            "TERMINATED",
        ] {
            assert!(!GcpInstanceStatus::parse(status).is_live(), "{status}");
        }
    }

    #[test]
    fn labels_follow_gcp_syntax() {
        assert!(is_label_key("cl-owner"));
        assert!(!is_label_key("1cl"));
        assert!(!is_label_key("Cl-owner"));
        assert!(is_label_value(""));
        assert!(is_label_value("job_1-x"));
        assert!(!is_label_value("Job_1"));
        assert!(!is_label_value(&"a".repeat(64)));
    }
}
