terraform {
  required_version = ">= 1.9.0"

  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 6.0"
    }
  }
}

# CloudFront is global; its resources are managed through any region's provider
provider "aws" {
  region              = var.aws_region
  allowed_account_ids = [var.aws_account_id]
}
