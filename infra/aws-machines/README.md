# AWS for the cloudlease machines Worker

This Terraform configuration creates the network and the IAM user the machines Worker
(`apps/machines`) launches EC2 Spot instances with, in one region. It does not create an access
key: an `aws_iam_access_key` resource would keep the secret in Terraform state. Create the key
with the AWS CLI and put it straight into the Worker's secrets (the deploy runbook in
`private-workbench/ops/cloudlease/machines-deploy.md` has the commands).

The Worker never uses rembuild's IAM user, and rembuild never uses this one. The two policies
match disjoint tags (`clm-managed=true` here, `rb-managed` there), so neither key can launch,
terminate or cancel the other app's instances.

## What it creates

- one VPC, `10.66.0.0/16` by default
- one public `/24` subnet in each of `availability_zones`, with automatic public IPv4
- one internet gateway and a public IPv4 route
- one security group, `cloudlease-machines`, with all egress and no ingress: machines reach
  their coordinator outbound over iroh, so nothing connects in
- one launch template, `cloudlease-machines`: the security group (a fleet cannot override it),
  no network interface block (so the subnets' automatic public IPv4 applies), IMDSv2 required,
  the pinned x86_64 AMI and terminate on shutdown. Each launch overrides the type, subnet,
  zone, AMI, root volume, IMDSv2 and max price and brings its own user data, so one version
  serves every machine
- one IAM user, `cloudlease-machines`, with four managed policies, named with the region

The `class_fields` output holds the region, the AMI and root device of each architecture,
the launch template ID and version, and the zones with their subnet IDs that every AWS class
of the region launches with: without its `provider` and `region`, and with the region's
`exclude_types` added, it is the region's entry in `aws_launch` of `MACHINES_CONFIG`
(`terraform output -json class_fields | jq '{(.region): del(.provider, .region)}'`). The
`staging_network` output holds the VPC and route table `infra/aws-staging` attaches its S3
endpoint to. `aws_launch` pins the template version as a number, so a template change takes
effect only once it names the new `latest_version`.

**Applied 2026-11-25** with the default profile, after `infra/aws-operator` widened the boundary:
the launch template (`lt-010f6147c2e816163`, version 1), the `fleet` policy and its attachment,
and the launch policy's template grant. `aws_launch` in `MACHINES_CONFIG` names that template
and version.

**Fixed 2026-11-25** with the default profile, after the first live fleets were refused: the
`fleet` policy now pins only what the `CreateFleet` check carries, and the `launch` policy
lets a fleet's own `RunInstances` tag the root volume. A live fleet then launched a Spot
instance, and an AWS FIS interruption of it ran end to end.

## What the policies allow

- **inventory:** `DescribeInstances`, `DescribeSpotInstanceRequests` and
  `DescribeSpotPriceHistory` in the region. The sweep lists by the `clm-managed` tag key;
  describes cannot be scoped by tag. Cleanup reads an instance's Spot request before it
  terminates the instance. The run object reads a machine's pool price at launch and the
  pool's price history once the machine is gone, to report what it actually cost beside the
  price cap the spend caps hold it to. Without this action launches, releases and permits
  work as before, the Worker logs a warning naming it, and the reports show no actual cost.
- **fleet:** `CreateFleet`, which the Worker launches with
  - from this configuration's launch template, pinned AMIs and subnets, in the region
  - with the exact managed tag keys, `clm-managed=true` and `clm-kind=instance` on the
    instance, its root volume and the fleet, and `clm-owner`, `clm-gen`, `clm-until` and
    `Name` on the instance; `CreateTags` of the fleet, instance and volume only as part of
    that `CreateFleet`
- **launch:** `RunInstances` only. An instant fleet launches each attempt with a
  `RunInstances` made as the Worker's user, so these limits hold for fleets too (see below)
  - of the pinned AMIs (and their root snapshots) and the launch template (EC2's launch template
    permissions guide asks for `RunInstances` on a template to launch from it), into this
    configuration's subnets, VPC and security group, with a public IPv4 address
  - in the listed zones, of the allowed and not denied instance-type patterns, on the Spot
    market, with
    IMDSv2 required and default tenancy
  - with a root volume no larger than `max_root_volume_gib`, of type gp3, with at most
    `max_root_volume_iops` IOPS and `max_root_volume_throughput_mibps` MiB/s. EC2's sending of
    `ec2:VolumeType`, `ec2:VolumeIops` and `ec2:VolumeThroughput` on a fleet's `RunInstances`
    is unconfirmed, so those three conditions pass when the key is absent (`IfExists`)
    rather than refuse every launch; the size condition is enforced, as before
  - with the exact managed tag keys (`Name`, `clm-managed`, `clm-owner`, `clm-gen`,
    `clm-kind`, `clm-until`, and EC2's own `aws:ec2:fleet-id` on a fleet's instance),
    `clm-managed=true` and `clm-kind=instance` on the instance and its Spot request;
    `CreateTags` of the instance, its Spot request and its root volume only as part of that
    launch
- **cleanup:** `TerminateInstances` and `CancelSpotInstanceRequests` only on resources tagged
  `clm-managed=true` and `clm-kind=instance`

IAM has no condition keys for the Spot request type, interruption behavior or max price. The
adapter always sends a one-time request that terminates on interruption, with the class's max
price, and the Worker's tests check the request it sends.

### What EC2 checks on `CreateFleet`

The Service Authorization Reference lists more `CreateFleet` condition keys than EC2 sends.
On 2026-11-25 the Worker's own user sent the adapter's request with `DryRun`, while the fleet
policy held temporary statements that denied the call if a given key was absent. EC2 checked:

| Resource | Keys present | Keys absent |
| --- | --- | --- |
| `instance/*` | `ec2:Region`, `ec2:InstanceID` (`*`), `aws:RequestTag/*`, `aws:TagKeys` | `ec2:AvailabilityZone`, `ec2:InstanceType`, `ec2:Tenancy`, `ec2:RootDeviceType`, `ec2:EbsOptimized`, `ec2:PlacementGroup` |
| `fleet/*` | `ec2:Region`, `aws:RequestTag/*`, `aws:TagKeys` | `ec2:FleetID` |
| `volume/*` | `ec2:Region`, `ec2:VolumeID`, `aws:RequestTag/*`, `aws:TagKeys` | `ec2:VolumeSize`, `ec2:VolumeType`, `ec2:Encrypted`, `ec2:AvailabilityZone`, `ec2:ParentSnapshot`, `ec2:KmsKeyId` |
| each subnet | `ec2:Region`, `ec2:Vpc`, `ec2:AvailabilityZone`, `ec2:SubnetID` | |
| the image | `ec2:Region`, `ec2:ImageID`, `ec2:Owner`, `ec2:Public`, `ec2:RootDeviceType` | |
| the launch template | `ec2:Region`, `ec2:ResourceTag/*` | |

The security group, network interface, snapshot and Spot request are not checked at all. The
first fleet policy required `ec2:AvailabilityZone` and `ec2:InstanceType` on the instance, so
no request could match it and every launch failed with `UnauthorizedOperation`. A failure's
encoded message names only the first resource refused, and its decoded context leaves out
`ec2:Region` and the request tags even when EC2 sends them, so read it with that in mind; the
Worker logs it (never in the ntfy alert) for `aws sts decode-authorization-message`.

So the fleet policy pins only what the `CreateFleet` check carries. The launch itself is a
second check: the first live fleet (2026-11-25) showed in CloudTrail one `RunInstances` per
launch attempt, made as `cloudlease-machines` with `invokedBy: ec2fleet.amazonaws.com`. Each
carried the full launch: the template, the override's type, zone, subnet, image and root
volume, `marketType: spot` as a one-time request that terminates, `httpTokens: required`,
and the instance's and volume's tags plus EC2's `aws:ec2:fleet-id` on the instance. That
first fleet failed in every pool because the launch policy allowed `CreateTags` only on the
instance and Spot request, not the root volume. So the launch policy's statements bind every
fleet launch, and with them:

- **Zone and instance type:** the listed zones, and a type that matches an allowed
  instance-type pattern and no denied one (see Instance types).
- **Spot only, IMDSv2 and default tenancy:** `ec2:InstanceMarketType`,
  `ec2:MetadataHttpTokens` and `ec2:Tenancy` on the instance. The launch template also
  requires IMDSv2 and the adapter sends it on every override.
- **Root volume:** `max_root_volume_gib`, and gp3 with the IOPS and throughput caps when
  EC2 sends those keys.
- **Tags:** the exact managed tag keys on the instance, with `clm-managed=true`,
  `clm-kind=instance` and the owner, generation, deadline and name. A `CreateFleet` that
  leaves out the instance's tag specification passes the fleet check, but its launch is a
  `RunInstances` without the instance's tags, which the launch policy and the boundary
  refuse.
- **Public IPv4 and the security group:** the template, which has no network interface block
  and names the outbound-only group; a fleet cannot override the group, and the subnets assign
  a public IPv4 on launch.

The negative cases were checked with `RunInstances` DryRuns of the fleet's launch as the
Worker's user (an `t3.nano`, a 500 GiB volume, IMDSv1, On-Demand, and no instance tags, each
refused); a real fleet was tried only with the adapter's own request.

An instant fleet needs no `AWSServiceRoleForEC2Fleet` (EC2 Fleet prerequisites guide), and the
account has none.

A fleet cannot tag the Spot request it opens, and on 2026-11-25 both live fleets' requests
carried no tags, so the adapter accepts an untagged one-time request as its instance's own.
On 2026-12-01 two such requests stayed `active`/`fulfilled` after their instances
terminated, so cleanup tries to cancel a one-time request that is still open, after the
terminate. The cleanup policy and the operator boundary allow a cancel only of a
`clm-managed=true` request, so EC2 refuses this one; cleanup lets that and any other cancel
failure go, since the request costs nothing and launches nothing, and never holds up the
instance's cleanup or its permit. IAM cannot scope a cancel of untagged requests to this
app: a condition on the missing `clm-managed` tag would also match every other app's
requests in the region, such as rembuild's. Closing them for good needs a dedicated account
or a separate cleanup that checks each request's instance first. `CreateFleet` keeps a
`ClientToken` for an unconfirmed time; the adapter
never replays a launch whose answer was lost, and finds its instance by tags instead.

An instant fleet has no fleet-count quota, and is deleted
by EC2 some time after its instance terminates, so nothing here or in the Worker cleans fleets
up.

As for rembuild's policy, AWS does not evaluate the Spot-request resource when a caller omits its
tag specification, so IAM cannot make an untagged Spot request impossible. The instance itself
must still pass every condition above, and a one-time request launches nothing once its
instance is gone.

## Large scratch

A build that writes hundreds of GB of scratch has two choices of disk, and a class may offer
types of either kind, since the scratch helper handles both:

- **Local NVMe instance store** (a class's `local_storage: {min_total_gb}`): EC2 attaches every NVMe instance-store disk of the type at launch without any block
  device mapping, so the launch, the policies and the Worker are unchanged and the EBS root
  stays a small baseline gp3 volume. `c6id.32xlarge` and `m6id.32xlarge` have 128 vCPUs and
  4 × 1,900 GB; `c6id.24xlarge` has 96 vCPUs and 4 × 1,425 GB; `i4i.32xlarge` has 128 vCPUs and
  8 × 3,750 GB. The disks are blank and erased when the instance ends.
- **A large provisioned gp3 root** for types without instance store, such as `c8a`: a class
  sets `root_volume_gib` with `root_volume_iops` and `root_volume_throughput_mibps`
  (`apps/machines/README.md`, AWS). gp3's baseline of 125 MiB/s would take over an hour to
  write 500 GB, so a scratch root needs the throughput too. The launch policy caps all three;
  raise `max_root_volume_gib`, `max_root_volume_iops` and `max_root_volume_throughput_mibps`
  to the largest class (`terraform.tfvars.example` has 1,500 GiB, 16,000 IOPS and
  1,000 MiB/s) and apply before deploying that class.

Raising those caps raises what a leaked Worker key can leave behind. The Worker always asks
for `DeleteOnTermination=true`, but no IAM condition key covers that flag, so the launch
policy cannot require it: a key used outside the Worker could launch with it off, and the root
volume would outlive its instance. At the example caps one such volume costs about $220 a
month in us-east-1 ($120 for 1,500 GiB, $65 for the IOPS and $35 for the throughput over the
baseline) until someone deletes it. The same key could run instances, which costs far more, so
this adds little to that risk; look for `available` volumes tagged by cloudlease after
revoking a leaked key.

`crates/cloudlease-machines/boot/scratch.sh` mounts the scratch disk as root when a machine's
boot asks for it with `"prepare": {"scratch": true}` (`apps/machines/README.md`, "Boot"): it
stripes every instance-store disk into RAID 0 (`mdadm`, installed if missing; one disk is used
as is), formats it ext4 without discard and mounts it at `/scratch` with `noatime`. On a type
without instance store it makes `/scratch` a directory on the root volume instead. The Worker
installs it as `/usr/local/sbin/cloudlease-scratch` and runs it before the client's files and
commands, so a client no longer ships the script itself.

`cloudlease scratch [<mount>]` does the same from a job on a machine that already has the
`cloudlease` binary, such as one whose boot did not ask for scratch. A job installs that
binary from a pinned release, checking its sha256 before anything runs it
(`crates/cloudlease-cli/README.md`, "On a machine"), and uses it for `cloudlease stage` too
(`infra/aws-staging/README.md`).

The largest types need the Spot vCPU quota for them: one `c8a.48xlarge` is 192 vCPUs and one
`c6id.32xlarge` is 128, against a quota of 256 in us-east-1 on 2026-11-24: two 128 vCPU
machines just fit, but two 192 vCPU machines, or one of each, do not.

## Instance types

An AWS class names requirements, and the Worker expands them to every matching type of the
committed catalog, so the launch policy allows families rather than types:
`allowed_instance_type_patterns` defaults to `a*.*`, `c*.*`, `i*.*`, `m*.*`, `r*.*`,
`z*.*`, `t3.*`, `t3a.*` and `t4g.*`, and `denied_instance_type_patterns` to `inf*.*`
(Inferentia) and `mac*.*`, which a `StringNotLike` condition on `ec2:InstanceType` refuses
even though an allowed pattern matches them. These are the families of the account's
Standard Spot quota that a class can match; D and H hold only HDD instance store, and of the
burstable T families only t3, t3a and t4g are granted, the ones whose surplus credit rate
the Worker counts in a class's price (`t*.*` would also cover Trainium). In unlimited mode
with every vCPU busy, a T3 type costs under $0.10 per vCPU-hour On-Demand with its surplus
credits ($0.0416 for the instance and at most $0.05 in credits), below the dearest type
below. X types have no Spot quota in the account (0 vCPUs on 2026-12-01), and G, P, F,
VT, Inf, Trn and DL none either, so the Worker's `aws_launch` excludes `x*`.

The cost of the Worker's own launches is bounded by the class's max price, which every
override carries, plus a burstable type's surplus credits, and the Worker's hourly and
per-run spend caps, which count the class's price, itself at least both; neither depends on
the type list. What the patterns bound is a leaked key used outside
the Worker, which can set no max price and pay up to the On-Demand price. The Standard Spot
quota of 256 vCPUs caps that either way: at the On-Demand price of the dearest type per vCPU
in us-east-1 on 2026-12-01, a full quota costs about $37 an hour with these patterns
(`is4gen`, $0.144 per vCPU-hour), against $33 with the 2026-12-01 applied list (`i7ie`,
$0.130) and $22 with the earlier seven-family default (`i4i`, $0.086). A narrower list
would mean editing the policy each time a class should take a new family, which is the
churn requirement-based classes remove. The quota, not the list, is the control to lower
if that risk is too high.

`crates/cloudlease-machines/tests/wrangler_config.rs` checks every type of every committed
class against the patterns in `terraform.tfvars.example`, so keep those equal to the applied
values. That check cannot see the live policy: an existing `terraform.tfvars` that sets
`allowed_instance_type_patterns` overrides the new default, so carry a new pattern into it
and apply before deploying a Worker whose classes need it, or EC2 rejects those types.

## AMIs

The AMIs are pinned, one per architecture, so the policy names two images: `ami_ids` maps
`x86_64` (required, and the launch template's placeholder image) and `arm64` (for Graviton
types) to Canonical's Ubuntu 24.04 images. Read the current ones from the SSM public
parameters:

```sh
for arch in amd64 arm64; do
  aws ssm get-parameter --region us-east-1 \
    --name /aws/service/canonical/ubuntu/server/24.04/stable/current/$arch/hvm/ebs-gp3/ami-id \
    --query Parameter.Value --output text
done
```

To move to newer images, set `ami_ids`, apply, and put the same IDs under `images` in the
region's `aws_launch` entry of `MACHINES_CONFIG` before deploying the Worker. Each launch
gives every pool the image of its type's architecture, as an instant fleet's override may
name its own `ImageId`. A launch of an image the policy does not name is
refused with `UnauthorizedOperation`, which ends the create as `create_failed`.

## Apply

```sh
cp terraform.tfvars.example terraform.tfvars   # fill in the account, zones and AMIs
terraform init
terraform plan
terraform apply
terraform output -json class_fields
```

Apply it once per account, for one region. The IAM user is account-wide, so a second state for
another region fails on the existing user, and a second user would reach only its own region
while the Worker signs every region in `AWS_REGIONS` with one key. A second region needs this
configuration extended (its network, and that region in the policies' `ec2:Region`
conditions) rather than applied again; until then `AWS_REGIONS` lists only this region.

Account-wide prerequisites this does not manage:

- the Spot service-linked role `AWSServiceRoleForEC2Spot`, which the account already has
  because rembuild runs Spot builders
- the "All Standard (A, C, D, H, I, M, R, T, Z) Spot Instance Requests" vCPU quota in the
  region (quota code `L-34B43A08`), which must cover the largest pool: 16 machines of 16 vCPUs
  need 256, which was us-east-1's quota on 2026-11-24, with no headroom; one 192 vCPU
  `c8a.48xlarge` needs 192 of it

The apply needs an identity that may create IAM users, policies and access keys under
`/service-accounts/`. The first apply, on 2026-11-24, made the IAM half and the access key with
the account's admin profile, because the Mac mini's default `local-automation` user could then
manage only rembuild's IAM user. `infra/aws-operator` now grants `local-automation` exactly the
IAM writes this configuration and the access key need, so it applies the whole configuration
and rotates the key on its own.

The user carries the permissions boundary `policy/boundaries/cloudlease-machines` from
`infra/aws-operator`, passed in as `permissions_boundary_arn`. It caps the user at the EC2
calls above, in this region, on `clm-managed=true` resources, whatever its policies say. The
operator may change the user and attach policies only while that boundary is attached, and may
not remove it, so a plan without `permissions_boundary_arn` fails rather than dropping it. A
policy change that needs more than the boundary allows (another service, another region) needs
the boundary widened in `infra/aws-operator` first, with administrator credentials.

Applied on 2026-11-24 in us-east-1, with zones `us-east-1f`, `us-east-1b` and `us-east-1d` and
AMI `ami-0a951420c495183dc`: 18 resources. The state and `terraform.tfvars` live on the Mac mini
in `~/code/cloudlease/infra/aws-machines`, and git ignores both. The state holds no access key.
