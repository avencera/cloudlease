variable "project_id" {
  description = "GCP project ID that owns the machines Worker's resources"
  type        = string

  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{4,28}[a-z0-9]$", var.project_id))
    error_message = "project_id must be a valid GCP project ID (6 to 30 lowercase letters, digits, or hyphens, starting with a letter and not ending with a hyphen)"
  }
}

variable "expected_account" {
  description = "Email of the only GCP human or automation account allowed to run plan/apply against this stack"
  type        = string

  validation {
    condition     = can(regex("^[^\\s@]+@[^\\s@]+\\.[^\\s@]+$", var.expected_account))
    error_message = "expected_account must be a valid email address with no whitespace"
  }
}

variable "expected_billing_account" {
  description = "Optional billing account that project_id must bill to (with or without the billingAccounts/ prefix); empty skips the billing check"
  type        = string
  default     = ""

  validation {
    condition = (
      var.expected_billing_account == "" ||
      can(regex("^(billingAccounts/)?[0-9A-Fa-f]{6}-[0-9A-Fa-f]{6}-[0-9A-Fa-f]{6}$", var.expected_billing_account))
    )
    error_message = "expected_billing_account must be empty or match [billingAccounts/]XXXXXX-XXXXXX-XXXXXX"
  }
}

variable "tag_prefix" {
  description = "The machines Worker's CLOUDLEASE_TAG_PREFIX (used for managed VM labels)"
  type        = string
  default     = "clm"

  validation {
    condition     = can(regex("^[a-z][a-z0-9]{0,15}$", var.tag_prefix))
    error_message = "tag_prefix must be 1 to 16 lowercase letters and digits, starting with a letter"
  }
}

variable "network_name" {
  description = "Dedicated auto-mode VPC network name for cloudlease machines"
  type        = string
  default     = "cloudlease-machines"

  # Leave headroom for the longest firewall suffix (-deny-all-ingress, 17 chars) within GCP's 63-char limit
  validation {
    condition     = can(regex("^[a-z]([-a-z0-9]{0,44}[a-z0-9])?$", var.network_name))
    error_message = "network_name must be 1 to 46 lowercase letters, digits, or hyphens, starting with a letter and not ending with a hyphen"
  }
}

variable "worker_service_account_id" {
  description = "Service account ID for the machines Worker (without @project.iam.gserviceaccount.com)"
  type        = string
  default     = "cloudlease-machines-worker"

  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{4,28}[a-z0-9]$", var.worker_service_account_id))
    error_message = "worker_service_account_id must be 6 to 30 lowercase letters, digits, or hyphens, starting with a letter and not ending with a hyphen"
  }
}

variable "vm_service_account_id" {
  description = "Zero-privilege runtime service account ID attached to cloudlease-managed VMs"
  type        = string
  default     = "cloudlease-machines-vm"

  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{4,28}[a-z0-9]$", var.vm_service_account_id))
    error_message = "vm_service_account_id must be 6 to 30 lowercase letters, digits, or hyphens, starting with a letter and not ending with a hyphen"
  }
}

variable "allow_iap_ssh" {
  description = "When true, add an ingress firewall rule allowing TCP/22 from Identity-Aware Proxy (35.235.240.0/20)"
  type        = bool
  default     = false
}

variable "enable_apis" {
  description = "When true, ensure compute, iam, and cloudresourcemanager APIs are enabled on project_id (never disabled on destroy)"
  type        = bool
  default     = true
}

variable "nat_regions" {
  description = "GCP regions where Cloud Router and Cloud NAT provide outbound internet for VMs launched with external_ip = false"
  type        = set(string)
  default     = ["us-central1", "us-east1", "us-west1"]

  validation {
    condition     = alltrue([for r in var.nat_regions : can(regex("^[a-z]+-[a-z]+[0-9]+$", r))])
    error_message = "nat_regions entries must be valid GCP region names (e.g., us-central1, us-east1, us-west1)"
  }
}
