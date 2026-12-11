output "project_id" {
  description = "GCP project ID that owns the machines Worker's resources"
  value       = var.project_id
}

output "network_self_link" {
  description = "Full self link of the dedicated cloudlease machines VPC network"
  value       = google_compute_network.machines.self_link
}

output "network_path" {
  description = "Partial GCE network path (global/networks/<name>) passed to instances.insert"
  value       = local.network_path
}

output "worker_service_account_email" {
  description = "Service account email for the machines Worker; create its JSON key outside Terraform with mint-key.sh"
  value       = google_service_account.worker.email
}

output "vm_service_account_email" {
  description = "Zero-privilege service account email attached to cloudlease-managed VMs"
  value       = google_service_account.vm.email
}

output "custom_role_id" {
  description = "Full resource name of the project-scoped custom IAM role bound to the Worker service account"
  value       = google_project_iam_custom_role.worker.name
}

output "class_fields" {
  description = "JSON-ready fields for gcp_launch in MACHINES_CONFIG"
  value = {
    project               = var.project_id
    service_account_email = google_service_account.worker.email
    network               = local.network_path
    vm_service_account    = google_service_account.vm.email
  }
}
