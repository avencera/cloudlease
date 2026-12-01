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
  the pinned AMI and terminate on shutdown. Each launch overrides the type, subnet, zone, AMI,
  root volume, IMDSv2 and max price and brings its own user data, so one version serves every
  machine
- one IAM user, `cloudlease-machines`, with four managed policies, named with the region

The `class_fields` output holds the region, AMI, root device, launch template ID and version,
and zones with their subnet IDs that an AWS class in `MACHINES_CONFIG` names. The
`staging_network` output holds the VPC and route table `infra/aws-staging` attaches its S3
endpoint to. A class pins the
template version as a number, so a template change takes effect only once the classes name its
new `latest_version`.

**Applied 2026-11-25** with the default profile, after `infra/aws-operator` widened the boundary:
the launch template (`lt-010f6147c2e816163`, version 1), the `fleet` policy and its attachment,
and the launch policy's template grant. The AWS classes of `MACHINES_CONFIG` name that template
and version.

**Fixed 2026-11-25** with the default profile, after the first live fleets were refused: the
`fleet` policy now pins only what the `CreateFleet` check carries, and the `launch` policy
lets a fleet's own `RunInstances` tag the root volume. A live fleet then launched a Spot
instance, and an AWS FIS interruption of it ran end to end.

## What the policies allow

- **inventory:** `DescribeInstances` and `DescribeSpotInstanceRequests` in the region. The
  sweep lists by the `clm-managed` tag key; describes cannot be scoped by tag. Cleanup reads
  an instance's Spot request before it terminates the instance.
- **fleet:** `CreateFleet`, which the Worker launches with
  - from this configuration's launch template, pinned AMI and subnets, in the region
  - with the exact managed tag keys, `clm-managed=true` and `clm-kind=instance` on the
    instance, its root volume and the fleet, and `clm-owner`, `clm-gen`, `clm-until` and
    `Name` on the instance; `CreateTags` of the fleet, instance and volume only as part of
    that `CreateFleet`
- **launch:** `RunInstances` only. An instant fleet launches each attempt with a
  `RunInstances` made as the Worker's user, so these limits hold for fleets too (see below)
  - of the pinned AMI (and its root snapshot) and the launch template (EC2's launch template
    permissions guide asks for `RunInstances` on a template to launch from it), into this
    configuration's subnets, VPC and security group, with a public IPv4 address
  - in the listed zones, of the allowed instance-type patterns, on the Spot market, with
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

- **Zone and instance type:** the listed zones and the allowed instance-type patterns.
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
types of either kind, since `cloudlease scratch` handles both:

- **Local NVMe instance store** (`c6id`, `m6id`, `i4i`, in `allowed_instance_type_patterns` by
  default): EC2 attaches every NVMe instance-store disk of the type at launch without any block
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

`cloudlease scratch` mounts the scratch disk from a machine's boot commands, as root: it
stripes every instance-store disk into RAID 0 (`mdadm`, installed if missing; one disk is used
as is), formats it ext4 without discard and mounts it at `/scratch` with `noatime`. On a type
without instance store it makes `/scratch` a directory on the root volume instead. The binary
is too large for boot data (32 KiB at most as JSON), so a client's first boot command
downloads a pinned release and checks its sha256 before anything runs it, and the next one
mounts scratch:

```json
{
  "run": [
    ["/bin/sh", "-c", "set -e; d=$(mktemp -d); trap 'rm -rf \"$d\"' EXIT; curl -fsSL --retry 5 -o \"$d/cloudlease\" https://github.com/avencera/cloudlease/releases/download/cli-v0.1.0/cloudlease-x86_64-unknown-linux-musl; echo \"<64-hex-sha256>  $d/cloudlease\" | sha256sum -c -; install -m 0755 \"$d/cloudlease\" /usr/local/bin/cloudlease"],
    ["/usr/local/bin/cloudlease", "scratch", "/scratch"],
    ["..."]
  ]
}
```

`<64-hex-sha256>` is the 64-character hex digest on the binary's line of that release's
`SHA256SUMS`, without the file name; Graviton types take the `aarch64-unknown-linux-musl`
binary and its own digest. The download lands in a private `mktemp -d` directory, removed
when the command ends. Keeping the hash in the boot data means
a moved tag cannot swap the binary, and the boot stops at the first command that fails. Jobs
on the machine use the same `/usr/local/bin/cloudlease` for `cloudlease stage`
(`infra/aws-staging/README.md`).

The largest types need the Spot vCPU quota for them: one `c8a.48xlarge` is 192 vCPUs and one
`c6id.32xlarge` is 128, against a quota of 256 in us-east-1 on 2026-11-24, so one such machine
fits and two do not.

## AMI

The AMI is pinned, so the policy names one image. Read Canonical's current Ubuntu 24.04 image
from the SSM public parameter:

```sh
aws ssm get-parameter --region us-east-1 \
  --name /aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id \
  --query Parameter.Value --output text
```

To move to a newer image, set `ami_id`, apply, and put the same ID in the AWS classes of
`MACHINES_CONFIG` before deploying the Worker. A launch of an image the policy does not name is
refused with `UnauthorizedOperation`, which ends the create as `create_failed`.

## Apply

```sh
cp terraform.tfvars.example terraform.tfvars   # fill in the account, zones and AMI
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
