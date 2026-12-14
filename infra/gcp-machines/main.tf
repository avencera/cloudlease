locals {
  # google_project.billing_account returns XXXXXX-XXXXXX-XXXXXX without the billingAccounts/ prefix
  expected_billing_id = upper(trimprefix(var.expected_billing_account, "billingAccounts/"))

  required_apis = toset([
    "cloudresourcemanager.googleapis.com",
    "compute.googleapis.com",
    "iam.googleapis.com",
  ])

  network_path = "global/networks/${google_compute_network.machines.name}"
}

data "google_client_openid_userinfo" "caller" {
  provider = google.caller_identity
}

data "google_client_config" "current" {}

# Verify caller identity and provider project before reading the target project, and verify the
# billing account on refresh as well as plan/apply (including destroy)
data "google_project" "target" {
  project_id = var.project_id

  lifecycle {
    precondition {
      condition     = data.google_client_openid_userinfo.caller.email != null && lower(data.google_client_openid_userinfo.caller.email) == lower(var.expected_account)
      error_message = "Authenticated GCP caller '${coalesce(data.google_client_openid_userinfo.caller.email, "<none>")}' does not match expected_account '${var.expected_account}'"
    }

    precondition {
      condition     = data.google_client_config.current.project != null && data.google_client_config.current.project == var.project_id
      error_message = "Provider project '${coalesce(data.google_client_config.current.project, "<none>")}' does not match project_id '${var.project_id}'"
    }

    postcondition {
      condition     = var.expected_billing_account == "" || (self.billing_account != null && upper(self.billing_account) == local.expected_billing_id)
      error_message = "Project '${var.project_id}' billing account '${coalesce(self.billing_account, "<none>")}' does not match expected_billing_account '${var.expected_billing_account}' (verify billing is linked and cloudbilling.googleapis.com is enabled)"
    }
  }
}

# Hard gate that every managed resource depends on so plan/apply aborts before touching GCP if
# credentials, project, billing account, or service account IDs are misconfigured
resource "terraform_data" "account_guard" {
  input = {
    project_id               = var.project_id
    expected_account         = lower(var.expected_account)
    expected_billing_account = local.expected_billing_id
  }

  lifecycle {
    precondition {
      condition     = data.google_client_openid_userinfo.caller.email != null && lower(data.google_client_openid_userinfo.caller.email) == lower(var.expected_account)
      error_message = "Authenticated GCP caller '${coalesce(data.google_client_openid_userinfo.caller.email, "<none>")}' does not match expected_account '${var.expected_account}'"
    }

    precondition {
      condition     = data.google_client_config.current.project != null && data.google_client_config.current.project == var.project_id
      error_message = "Provider project '${coalesce(data.google_client_config.current.project, "<none>")}' does not match project_id '${var.project_id}'"
    }

    precondition {
      condition     = var.expected_billing_account == "" || (data.google_project.target.billing_account != null && upper(data.google_project.target.billing_account) == local.expected_billing_id)
      error_message = "Project '${var.project_id}' billing account '${coalesce(data.google_project.target.billing_account, "<none>")}' does not match expected_billing_account '${var.expected_billing_account}' (verify billing is linked and cloudbilling.googleapis.com is enabled)"
    }

    precondition {
      condition     = var.worker_service_account_id != var.vm_service_account_id
      error_message = "worker_service_account_id and vm_service_account_id must be distinct so VMs never inherit Worker permissions"
    }

    precondition {
      condition     = alltrue([for r in var.nat_regions : length("${var.network_name}-nat-${r}") <= 63])
      error_message = "network_name plus '-nat-<region>' exceeds GCP's 63-character router/NAT name limit"
    }
  }
}

resource "google_project_service" "apis" {
  for_each = var.enable_apis ? local.required_apis : toset([])

  project                    = var.project_id
  service                    = each.value
  disable_dependent_services = false
  disable_on_destroy         = false

  depends_on = [terraform_data.account_guard]
}

# Dedicated auto-mode VPC so every GCP region/zone works without per-region subnet boilerplate and
# cloudlease machines never share firewall rules with other workloads in the project
resource "google_compute_network" "machines" {
  project                         = var.project_id
  name                            = var.network_name
  description                     = "cloudlease machines: dedicated auto-mode VPC"
  auto_create_subnetworks         = true
  delete_default_routes_on_create = false

  depends_on = [terraform_data.account_guard, google_project_service.apis]
}

# Machines reach their coordinator outbound over iroh, so nothing connects in by default
resource "google_compute_firewall" "deny_all_ingress" {
  project       = var.project_id
  name          = "${var.network_name}-deny-all-ingress"
  network       = google_compute_network.machines.self_link
  description   = "cloudlease machines: deny all inbound traffic by default"
  direction     = "INGRESS"
  priority      = 65534
  source_ranges = ["0.0.0.0/0"]

  deny {
    protocol = "all"
  }

  depends_on = [terraform_data.account_guard, google_project_service.apis]
}

resource "google_compute_firewall" "allow_all_egress" {
  project            = var.project_id
  name               = "${var.network_name}-allow-all-egress"
  network            = google_compute_network.machines.self_link
  description        = "cloudlease machines: outbound-only egress"
  direction          = "EGRESS"
  priority           = 65534
  destination_ranges = ["0.0.0.0/0"]

  allow {
    protocol = "all"
  }

  depends_on = [terraform_data.account_guard, google_project_service.apis]
}

# Optional break-glass SSH exclusively through Google Identity-Aware Proxy TCP forwarding
resource "google_compute_firewall" "allow_iap_ssh" {
  count = var.allow_iap_ssh ? 1 : 0

  project       = var.project_id
  name          = "${var.network_name}-allow-iap-ssh"
  network       = google_compute_network.machines.self_link
  description   = "cloudlease machines: optional SSH via Identity-Aware Proxy"
  direction     = "INGRESS"
  priority      = 1000
  source_ranges = ["35.235.240.0/20"]

  allow {
    protocol = "tcp"
    ports    = ["22"]
  }

  depends_on = [terraform_data.account_guard, google_project_service.apis]
}

# Cloud Router + Cloud NAT per region so ephemeral VMs need no external IPv4 addresses and
# never exhaust regional IN_USE_ADDRESSES quotas during parallel bursts
resource "google_compute_router" "nat" {
  for_each = var.nat_regions

  project     = var.project_id
  name        = "${var.network_name}-nat-${each.value}"
  region      = each.value
  network     = google_compute_network.machines.self_link
  description = "cloudlease machines: Cloud Router for outbound NAT in ${each.value}"

  depends_on = [terraform_data.account_guard, google_project_service.apis]
}

resource "google_compute_router_nat" "nat" {
  for_each = var.nat_regions

  project                            = var.project_id
  name                               = "${var.network_name}-nat-${each.value}"
  router                             = google_compute_router.nat[each.value].name
  region                             = each.value
  nat_ip_allocate_option             = "AUTO_ONLY"
  source_subnetwork_ip_ranges_to_nat = "ALL_SUBNETWORKS_ALL_IP_RANGES"
  enable_dynamic_port_allocation     = true
  min_ports_per_vm                   = 64
  max_ports_per_vm                   = 4096

  depends_on = [terraform_data.account_guard, google_project_service.apis]
}

# Worker service account; keys are minted outside Terraform with mint-key.sh so private keys stay
# out of Terraform state
resource "google_service_account" "worker" {
  project      = var.project_id
  account_id   = var.worker_service_account_id
  display_name = "cloudlease machines Worker"
  description  = "Least-privilege service account for the cloudlease machines Worker (${var.tag_prefix}-managed=true)"

  depends_on = [terraform_data.account_guard, google_project_service.apis]
}

# Zero-privilege runtime identity attached to launched VMs; no project IAM roles are bound to it
resource "google_service_account" "vm" {
  project      = var.project_id
  account_id   = var.vm_service_account_id
  display_name = "cloudlease machines VM runtime"
  description  = "Zero-privilege runtime service account attached to cloudlease-managed GCE VMs"

  depends_on = [terraform_data.account_guard, google_project_service.apis]
}

# Minimal Compute Engine role for launching Spot, On-Demand, and Flex-start VMs (CPU/GPU, Hyperdisk,
# Local SSD, external IP, startup-script metadata, labels), polling zone operations, sweeping via
# aggregatedList, and deleting VMs (autoDelete boot disks are removed by Compute Engine without
# granting standalone compute.disks.delete)
resource "google_project_iam_custom_role" "worker" {
  project     = var.project_id
  role_id     = "cloudleaseMachinesWorker"
  title       = "cloudlease machines Worker"
  description = "Compute Engine permissions for the cloudlease machines Worker (label prefix ${var.tag_prefix})"
  stage       = "GA"

  permissions = [
    "compute.disks.create",
    "compute.disks.setLabels",
    "compute.images.useReadOnly",
    "compute.instances.create",
    "compute.instances.delete",
    "compute.instances.get",
    "compute.instances.list",
    "compute.instances.setLabels",
    "compute.instances.setMetadata",
    "compute.instances.setServiceAccount",
    "compute.machineTypes.get",
    "compute.subnetworks.use",
    "compute.subnetworks.useExternalIp",
    "compute.zoneOperations.get",
    "compute.zones.get",
  ]

  depends_on = [terraform_data.account_guard, google_project_service.apis]
}

# GCP IAM Conditions cannot filter Compute Engine instance operations by user-defined labels, so
# the custom role is project-scoped while the Worker enforces exact <tag_prefix>-managed=true label
# checks before deleting any VM and launches only into this dedicated VPC. Because
# compute.instances.setMetadata and compute.instances.delete are project-scoped, a leaked Worker
# key could modify metadata (including metadata SSH keys on non-OS-Login VMs) or delete co-resident
# VMs in the same project; use a dedicated GCP project if hard blast-radius isolation is required
resource "google_project_iam_member" "worker_compute" {
  project = var.project_id
  role    = google_project_iam_custom_role.worker.name
  member  = "serviceAccount:${google_service_account.worker.email}"

  depends_on = [terraform_data.account_guard, google_project_service.apis]
}

# Resource-level binding (never project-wide) so the Worker can only attach the zero-privilege VM
# service account and can never impersonate any other service account in the project
resource "google_service_account_iam_member" "worker_act_as_vm" {
  service_account_id = google_service_account.vm.name
  role               = "roles/iam.serviceAccountUser"
  member             = "serviceAccount:${google_service_account.worker.email}"

  depends_on = [terraform_data.account_guard, google_project_service.apis]
}
