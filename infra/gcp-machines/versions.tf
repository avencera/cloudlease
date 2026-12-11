terraform {
  required_version = ">= 1.6.0"

  required_providers {
    google = {
      source  = "hashicorp/google"
      version = "~> 6.0"
    }
  }
}

# Pin the target project and bill API quota to it so ambient ADC quota projects never leak in
provider "google" {
  project               = var.project_id
  user_project_override = true
  billing_project       = var.project_id
}

# openidconnect.googleapis.com rejects X-Goog-User-Project with 403 PERMISSION_DENIED, so
# caller identity checks use the same credentials without a user-project header
provider "google" {
  alias                 = "caller_identity"
  project               = var.project_id
  user_project_override = false
}
