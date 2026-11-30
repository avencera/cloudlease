variable "aws_account_id" {
  description = "AWS account that owns the staging bucket and distribution"
  type        = string

  validation {
    condition     = can(regex("^[0-9]{12}$", var.aws_account_id))
    error_message = "aws_account_id must contain 12 digits"
  }
}

variable "aws_region" {
  description = "Region of the bucket; must be the machines' region, so uploads never leave it"
  type        = string

  validation {
    condition     = can(regex("^[a-z]{2}(-gov)?-[a-z]+-[0-9]$", var.aws_region))
    error_message = "aws_region must be an AWS region such as us-east-1"
  }
}

variable "vpc_id" {
  description = "The machines VPC, vpc_id of infra/aws-machines' staging_network output"
  type        = string

  validation {
    condition     = can(regex("^vpc-[0-9a-f]{8,17}$", var.vpc_id))
    error_message = "vpc_id must be a VPC ID"
  }
}

variable "route_table_id" {
  description = "The machines' route table, route_table_id of infra/aws-machines' staging_network output"
  type        = string

  validation {
    condition     = can(regex("^rtb-[0-9a-f]{8,17}$", var.route_table_id))
    error_message = "route_table_id must be a route table ID"
  }
}

variable "bucket_name" {
  description = "Staging bucket name; null names it cloudlease-staging-<account>-<region>"
  type        = string
  default     = null

  validation {
    condition = var.bucket_name == null || (
      can(regex("^[a-z0-9][a-z0-9-]{1,61}[a-z0-9]$", var.bucket_name)) &&
      !strcontains(var.bucket_name, "--")
    )
    error_message = "bucket_name must be 3 to 63 lowercase letters, digits and single hyphens"
  }
}

variable "staging_prefix" {
  description = "Key prefix machines may write under and the distribution may read; runs live below it"
  type        = string
  default     = "staging/"

  validation {
    condition     = can(regex("^[a-z0-9][a-z0-9-]*/$", var.staging_prefix))
    error_message = "staging_prefix must be one lowercase path segment ending in a slash"
  }
}

variable "expiration_days" {
  description = "Days after which S3 deletes every staged object, pulled or not"
  type        = number
  default     = 7

  validation {
    condition     = floor(var.expiration_days) == var.expiration_days && var.expiration_days >= 1 && var.expiration_days <= 30
    error_message = "expiration_days must be an integer from 1 through 30"
  }
}

variable "signer_public_key_file" {
  description = "PEM file of the RSA public key whose private half signs pull URLs; the private key never enters Terraform"
  type        = string

  validation {
    condition     = endswith(var.signer_public_key_file, ".pem")
    error_message = "signer_public_key_file must be a .pem file"
  }
}

variable "price_class" {
  description = "CloudFront price class; the always-free 1 TB applies in every class, and PriceClass_100 is the cheapest past it"
  type        = string
  default     = "PriceClass_100"

  validation {
    condition     = contains(["PriceClass_100", "PriceClass_200", "PriceClass_All"], var.price_class)
    error_message = "price_class must be PriceClass_100, PriceClass_200 or PriceClass_All"
  }
}
