# GCP for the cloudlease machines Worker

This Terraform configuration creates the dedicated VPC, firewall rules, service accounts, and
least-privilege IAM role that the machines Worker (`apps/machines`) uses to launch Compute Engine
VMs (Spot, On-Demand, and Flex-start, CPU and GPU) inside a single GCP project. No GCP
Organization or Folder is required, and the stack can run inside a shared project alongside other
workloads (see [Permissions and shared-project isolation](#permissions-and-shared-project-isolation)
for the project-scoped IAM blast-radius trade-off).

It does not create a `google_service_account_key` resource: a Terraform-managed key would keep the
private key in Terraform state. Mint and rotate keys outside Terraform with `./mint-key.sh` and
upload them straight into the Worker's Cloudflare secrets.

## What it creates

- **APIs** (when `enable_apis = true`, default): enables `compute.googleapis.com`,
  `iam.googleapis.com`, and `cloudresourcemanager.googleapis.com` with `disable_on_destroy = false`
  so destroying this stack never breaks other workloads in the project.
- **One dedicated auto-mode VPC** (`cloudlease-machines` by default): `auto_create_subnetworks = true`
  and `delete_default_routes_on_create = false`, so every GCP region and zone works without
  per-region subnet boilerplate while keeping cloudlease firewall rules isolated from `default` or
  other networks in the project.
- **Outbound-only firewall rules** on that VPC:
  - explicit deny-all-ingress (`priority = 65534`, `0.0.0.0/0`, `protocol = "all"`)
  - explicit allow-all-egress (`priority = 65534`, `0.0.0.0/0`, `protocol = "all"`): machines reach
    their coordinator outbound over iroh, so nothing connects in
  - optional Identity-Aware Proxy SSH rule (`priority = 1000`, `35.235.240.0/20`, TCP/22) created
    only when `allow_iap_ssh = true`
- **Cloud Router and Cloud NAT per region** (`nat_regions`, defaulting to `us-central1`,
  `us-east1`, and `us-west1`): provides outbound internet via auto-allocated NAT IPs with dynamic
  port allocation so VMs can launch with `"external_ip": false` without consuming regional
  `IN_USE_ADDRESSES` quota.
- **Two distinct service accounts**:
  - `cloudlease-machines-worker`: the identity the Cloudflare Worker authenticates as
  - `cloudlease-machines-vm`: a zero-privilege runtime identity attached to launched VMs (no
    project IAM roles are granted to it)
- **One project-scoped custom IAM role** (`cloudleaseMachinesWorker`) bound only to
  `cloudlease-machines-worker` at the project level
- **One resource-level `roles/iam.serviceAccountUser` binding** on `cloudlease-machines-vm` only,
  granting `cloudlease-machines-worker` permission to attach that zero-privilege runtime identity
  and never impersonate any other service account in the project

The `class_fields` output returns the JSON-ready `gcp_launch` fields for `MACHINES_CONFIG`:

```json
{
  "project": "my-gcp-project",
  "service_account_email": "cloudlease-machines-worker@my-gcp-project.iam.gserviceaccount.com",
  "network": "global/networks/cloudlease-machines",
  "vm_service_account": "cloudlease-machines-vm@my-gcp-project.iam.gserviceaccount.com"
}
```

## Single-account, single-project, and billing guardrails

Machines running multiple `gcloud` accounts (personal, work, client) can easily apply Terraform to
the wrong project through ambient Application Default Credentials (ADC) or an active `gcloud`
configuration. Two independent layers block that here:

1. **Guarded CLI wrappers (`./tf.sh` and `./mint-key.sh`)**:
   - Scrub all ambient `GOOGLE_*`, `GCLOUD_*`, `CLOUDSDK_AUTH_*` (including
     `CLOUDSDK_AUTH_ACCESS_TOKEN`), `CLOUDSDK_CORE_*`, `CLOUDSDK_BILLING_*`,
     `CLOUDSDK_ACTIVE_CONFIG_NAME`, and `TF_CLI_ARGS*` environment variables.
   - Refuse persistent `gcloud` configuration overrides (`auth/impersonate_service_account`,
     `auth/credential_file_override`, `auth/access_token_file`) that would take precedence over
     `--account`.
   - Read `expected_account`, `project_id`, and optional `expected_billing_account` from
     `terraform.tfvars` without executing it, and refuse auto-loaded `terraform.tfvars.json` /
     `*.auto.tfvars*` files, saved plan files (`plan -out=...` / `apply <plan>`), conflicting CLI
     flags, conflicting `TF_VAR_*` overrides for the guarded inputs, or `-var` / `-var-file` /
     `-chdir` bypasses.
   - Verify `expected_account` is logged into `gcloud auth list`, verify `project_id` is `ACTIVE`
     via `gcloud --account=... --project=... projects describe`, and (when
     `expected_billing_account` is non-empty) verify `billingEnabled=True` and the exact
     `billingAccountName` via `gcloud --account=... --project=... billing projects describe`.
   - For Terraform, mint an explicit short-lived OAuth token via
     `gcloud --account=... --project=... auth print-access-token` into
     `GOOGLE_OAUTH_ACCESS_TOKEN` with `GOOGLE_PROJECT`, `GOOGLE_BILLING_PROJECT`, and
     `GOOGLE_USER_PROJECT_OVERRIDE=true`, pass the checked `project_id`, `expected_account`, and
     `expected_billing_account` as explicit `-var` arguments on variable-evaluating commands, and
     `exec terraform`.
2. **Terraform preconditions and postconditions (`main.tf` and `versions.tf`)**:
   - The `google` provider pins `project = var.project_id`, `user_project_override = true`, and
     `billing_project = var.project_id`.
   - `data.google_client_openid_userinfo.caller` uses an aliased provider (`google.caller_identity`)
     with `user_project_override = false` because `openidconnect.googleapis.com` rejects the
     `X-Goog-User-Project` header with HTTP 403.
   - `data.google_project.target` verifies `data.google_client_openid_userinfo.caller.email` and
     `data.google_client_config.current.project` in preconditions before reading the project, and
     verifies `billing_account` in a postcondition (which also runs on refresh and destroy).
   - `terraform_data.account_guard` enforces the same three checks plus distinct Worker/VM service
     account IDs, and every managed resource depends on it so `plan` and `apply` abort before
     touching GCP on any mismatch.

Note on `expected_billing_account` format: `gcloud billing projects describe` returns
`billingAccounts/XXXXXX-XXXXXX-XXXXXX`, while Terraform's `data.google_project.billing_account`
returns `XXXXXX-XXXXXX-XXXXXX` without the `billingAccounts/` prefix. Both Terraform and the shell
scripts accept either form and normalize it before comparing. On a fresh project, enable
`cloudresourcemanager.googleapis.com`, `serviceusage.googleapis.com`, and (when
`expected_billing_account` is non-empty) `cloudbilling.googleapis.com` before the first `plan`/`apply`.

## Permissions and shared-project isolation

The custom role `cloudleaseMachinesWorker` grants only the 15 Compute Engine permissions the Worker
needs:

| Permission | Why it is needed |
| --- | --- |
| `compute.instances.create` | Launch Spot (`SPOT`), On-Demand (`STANDARD`), and Flex-start (`FLEX_START`) VMs, including GPUs (`guestAccelerators`) and Local SSD scratch disks |
| `compute.instances.delete` | Delete leased VMs; Compute Engine deletes `autoDelete = true` boot disks automatically |
| `compute.instances.get` | Poll VM state and detect Spot/Flex-start preemption |
| `compute.instances.list` | Sweep across zones via `instances.list` and `instances.aggregatedList` |
| `compute.instances.setLabels` | Tag VMs with `<tag_prefix>-managed=true` and lease metadata labels |
| `compute.instances.setMetadata` | Attach startup scripts and boot metadata |
| `compute.instances.setServiceAccount` | Attach `cloudlease-machines-vm` at launch (gated by resource-level `serviceAccountUser`) |
| `compute.disks.create` | Provision boot disks (`initializeParams`) for Persistent Disk and Hyperdisk |
| `compute.disks.setLabels` | Label newly provisioned boot disks |
| `compute.images.useReadOnly` | Boot from public or pinned OS images |
| `compute.machineTypes.get` | Inspect machine types when needed |
| `compute.subnetworks.use` | Attach NICs to the VPC's auto-created regional subnetworks |
| `compute.subnetworks.useExternalIp` | Assign ephemeral public IPv4 addresses for outbound connectivity |
| `compute.zoneOperations.get` | Poll and wait on zonal operations (`zoneOperations.get` and `zoneOperations.wait`) |
| `compute.zones.get` | Validate zones when needed |

What is intentionally omitted:

- No `compute.disks.use` or `compute.disks.delete`: the Worker cannot attach or delete standalone
  disks owned by other workloads in the project.
- No project-wide `roles/iam.serviceAccountUser`: binding it only on `cloudlease-machines-vm`
  prevents the Worker from attaching the Compute Engine default service account or any privileged
  service account to a VM.
- No firewall, VPC, IAM, billing, or GCS permissions.

**IAM condition limit on Compute labels:** Unlike AWS (`ec2:ResourceTag/*`), GCP IAM Conditions
cannot filter `compute.instances.create`, `compute.instances.setMetadata`, or
`compute.instances.delete` by user-defined VM labels. Inside a shared project, the Worker's normal
code path isolates itself via this dedicated VPC, the zero-privilege VM service account, and exact
`<tag_prefix>-managed=true` label checks (default `clm-managed=true`) before deleting any VM.
However, a leaked Worker key has project-scoped `compute.instances.setMetadata` (which can add
instance-level SSH keys or startup scripts to co-resident VMs, reaching those VMs' attached
service accounts) and `compute.instances.delete` across all VMs in the project. Move the Worker
into a dedicated GCP project if hard blast-radius isolation from co-resident VMs is required.

## Apply

1. Create `terraform.tfvars` from the example (ignored by root `.gitignore`):

```sh
cd infra/gcp-machines
cp terraform.tfvars.example terraform.tfvars
# Edit project_id, expected_account, and expected_billing_account
```

On a brand-new project where `cloudresourcemanager.googleapis.com` (or
`cloudbilling.googleapis.com`, needed when `expected_billing_account` is set) has never been
enabled, enable them once before running `plan`:

```sh
gcloud --account=<expected_account> --project=<project_id> services enable \
  cloudresourcemanager.googleapis.com cloudbilling.googleapis.com
```

2. Initialize, plan, and apply through `./tf.sh` (never raw `terraform` with ambient ADC):

```sh
./tf.sh init
./tf.sh plan
./tf.sh apply
./tf.sh output -json class_fields
```

## Minting and rotating Worker keys

Private keys never enter Terraform state. Use `./mint-key.sh` after `apply`:

```sh
# Dry-run the account, project, and billing guard without creating a key
./mint-key.sh --check-only

# Mint a key into a mode-0600 temp file (or pass --out /path/to/key.json)
./mint-key.sh
```

`mint-key.sh` runs the same account/project/billing guard, creates the key under `umask 077`,
verifies `type`, `project_id`, `client_email`, and `private_key` inside the generated JSON, and
prints the exact `wrangler secret put` commands for `GCP_SERVICE_ACCOUNT_KEY`, `GCP_PROJECT`, and
`GCP_SERVICE_ACCOUNT_EMAIL`. Delete the local key file immediately after uploading. Local `*.json`
files in `infra/gcp-machines/` are also ignored by `infra/gcp-machines/.gitignore`.

To rotate a key:

1. Mint and upload a new key with `./mint-key.sh` and the printed `wrangler secret put` command.
2. Verify `GET /v1/health` reports GCP healthy.
3. List and delete the old user-managed key ID with `--account` and `--project` pinned:

```sh
gcloud --account=you@example.com --project=my-gcp-project \
  iam service-accounts keys list \
  --iam-account=cloudlease-machines-worker@my-gcp-project.iam.gserviceaccount.com

gcloud --account=you@example.com --project=my-gcp-project \
  iam service-accounts keys delete <OLD_KEY_ID> \
  --iam-account=cloudlease-machines-worker@my-gcp-project.iam.gserviceaccount.com
```

## Guard verification tests

Verify both helper scripts offline with stub `gcloud` and `terraform` binaries (makes zero live GCP
calls):

```sh
shellcheck infra/gcp-machines/*.sh
bash infra/gcp-machines/test-guards.sh
```

## Quota notes

GCP enforces quotas per project and per region/zone outside Terraform:

- **Spot VMs (`SPOT`)**: draw from preemptible/Spot CPU and GPU quotas (for example,
  `PREEMPTIBLE_CPUS` and `PREEMPTIBLE_NVIDIA_*_GPUS`), which are separate from On-Demand quotas and
  often default to 0 for GPUs until requested.
- **On-Demand (`STANDARD`)**: draw from regional CPU (`CPUS`, `N2_CPUS`, `C3_CPUS`, etc.) and
  accelerator quotas (`NVIDIA_*_GPUS`).
- **Flex-start (`FLEX_START`)**: Dynamic Workload Scheduler provisioning for GPU and accelerator
  machine types uses DWS/Flex-start quotas and requires a bounded `maxRunDuration` and
  `instanceTerminationAction = DELETE` on launch; check regional GPU family availability before
  adding zones to a class.
- **Disks**: Hyperdisk (`hyperdisk-balanced`, etc.) and Local SSD (`LOCAL_SSD_TOTAL_GB_PER_VM_FAMILY`)
  carry separate regional storage and IOPS/throughput quotas in addition to boot disk size limits.
