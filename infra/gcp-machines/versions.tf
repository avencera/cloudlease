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
