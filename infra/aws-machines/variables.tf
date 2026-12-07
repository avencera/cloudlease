variable "aws_account_id" {
  description = "AWS account that owns the machines Worker's resources"
  type        = string

  validation {
    condition     = can(regex("^[0-9]{12}$", var.aws_account_id))
    error_message = "aws_account_id must contain 12 digits"
  }
}

variable "aws_region" {
  description = "Region the machines Worker launches Spot instances in; one state per account, since the IAM user is account-wide"
  type        = string

  validation {
    condition     = can(regex("^[a-z]{2}(-gov)?-[a-z]+-[0-9]$", var.aws_region))
    error_message = "aws_region must be an AWS region such as us-east-1"
  }
}

variable "availability_zones" {
  description = "Zones that get a public subnet, in the order AWS classes should try them"
  type        = list(string)

  validation {
    condition = (
      length(var.availability_zones) >= 1 &&
      length(var.availability_zones) <= 3 &&
      length(distinct(var.availability_zones)) == length(var.availability_zones) &&
      alltrue([
        for zone in var.availability_zones : (
          startswith(zone, var.aws_region) && length(zone) == length(var.aws_region) + 1
        )
      ])
    )
    error_message = "availability_zones must be 1 to 3 distinct lettered zones in aws_region"
  }
}

variable "ami_ids" {
  description = "Canonical Ubuntu 24.04 AMI of each architecture AWS classes run on, from the SSM public parameters: x86_64 (amd64) and, for Graviton types, arm64"
  type        = map(string)

  validation {
    condition = (
      contains(keys(var.ami_ids), "x86_64") &&
      alltrue([for architecture in keys(var.ami_ids) : contains(["x86_64", "arm64"], architecture)]) &&
      alltrue([for image_id in values(var.ami_ids) : can(regex("^ami-(?:[0-9a-f]{8}|[0-9a-f]{17})$", image_id))])
    )
    error_message = "ami_ids must map x86_64, and optionally arm64, to AWS AMI IDs"
  }
}

variable "allowed_instance_type_patterns" {
  description = "EC2 instance-type patterns the machines Worker may launch, directly or through a fleet's RunInstances, less denied_instance_type_patterns"
  type        = set(string)
  # every family of the account's Standard Spot quota that a class can match: D and H hold
  # only HDD instance store, and of the burstable T families only t3, t3a and t4g, whose
  # surplus credit rates the Worker prices in (t*.* would also cover Trainium). The quota,
  # each class's max price and the Worker's spend caps bound the cost rather than a list of
  # types
  default = ["a*.*", "c*.*", "i*.*", "m*.*", "r*.*", "z*.*", "t3.*", "t3a.*", "t4g.*"]

  validation {
    condition = (
      length(var.allowed_instance_type_patterns) > 0 &&
      alltrue([
        for pattern in var.allowed_instance_type_patterns : (
          length(pattern) <= 63 &&
          can(regex("^[a-z0-9*?][a-z0-9*?-]*\\.[a-z0-9*?-]+$", pattern))
        )
      ])
    )
    error_message = "allowed_instance_type_patterns must contain valid EC2 instance-type patterns"
  }
}

variable "denied_instance_type_patterns" {
  description = "EC2 instance-type patterns the machines Worker may never launch, even when an allowed pattern matches"
  type        = set(string)
  # what the allowed patterns would otherwise cover: Inferentia (i*) and Mac hosts (m*)
  default = ["inf*.*", "mac*.*"]

  validation {
    condition = (
      length(var.denied_instance_type_patterns) > 0 &&
      alltrue([
        for pattern in var.denied_instance_type_patterns : (
          length(pattern) <= 63 &&
          can(regex("^[a-z0-9*?][a-z0-9*?-]*\\.[a-z0-9*?-]+$", pattern))
        )
      ])
    )
    error_message = "denied_instance_type_patterns must contain valid EC2 instance-type patterns"
  }
}

variable "max_root_volume_gib" {
  description = "Largest root volume a launch may create, directly or through a fleet's RunInstances"
  type        = number
  default     = 200

  # gp3 allows 1 GiB to 64 TiB
  validation {
    condition = (
      floor(var.max_root_volume_gib) == var.max_root_volume_gib &&
      var.max_root_volume_gib >= 8 &&
      var.max_root_volume_gib <= 65536
    )
    error_message = "max_root_volume_gib must be an integer from 8 through 65536"
  }
}

variable "max_root_volume_iops" {
  description = "Most provisioned IOPS a launch's gp3 root volume may have; 3000 is gp3's included baseline"
  type        = number
  default     = 3000

  validation {
    condition = (
      floor(var.max_root_volume_iops) == var.max_root_volume_iops &&
      var.max_root_volume_iops >= 3000 &&
      var.max_root_volume_iops <= 80000
    )
    error_message = "max_root_volume_iops must be an integer from 3000 through 80000, gp3's range"
  }
}

variable "max_root_volume_throughput_mibps" {
  description = "Most provisioned throughput, in MiB/s, a launch's gp3 root volume may have; 125 is gp3's included baseline"
  type        = number
  default     = 125

  validation {
    condition = (
      floor(var.max_root_volume_throughput_mibps) == var.max_root_volume_throughput_mibps &&
      var.max_root_volume_throughput_mibps >= 125 &&
      var.max_root_volume_throughput_mibps <= 2000
    )
    error_message = "max_root_volume_throughput_mibps must be an integer from 125 through 2000, gp3's range"
  }
}

variable "tag_prefix" {
  description = "The machines Worker's CLOUDLEASE_TAG_PREFIX"
  type        = string
  default     = "clm"

  validation {
    condition     = can(regex("^[a-z][a-z0-9]{0,15}$", var.tag_prefix))
    error_message = "tag_prefix must be 1 to 16 lowercase letters and digits, starting with a letter"
  }
}

variable "iam_user_name" {
  description = "Dedicated IAM user for the machines Worker"
  type        = string
  default     = "cloudlease-machines"

  validation {
    condition = (
      length(var.iam_user_name) >= 1 &&
      length(var.iam_user_name) <= 48 &&
      can(regex("^[A-Za-z0-9+=,.@_-]+$", var.iam_user_name))
    )
    error_message = "iam_user_name must be 1 through 48 valid IAM user-name characters"
  }
}

variable "iam_path" {
  description = "IAM path for the user and managed policies"
  type        = string
  default     = "/service-accounts/"

  validation {
    condition     = startswith(var.iam_path, "/") && endswith(var.iam_path, "/")
    error_message = "iam_path must start and end with a slash"
  }
}

variable "vpc_cidr" {
  description = "CIDR of the dedicated VPC; each zone gets the next /24 in it"
  type        = string
  default     = "10.66.0.0/16"

  validation {
    condition     = can(cidrsubnet(var.vpc_cidr, 8, 0))
    error_message = "vpc_cidr must be an IPv4 CIDR of /16 or larger"
  }
}

variable "permissions_boundary_arn" {
  description = "The user's permissions boundary, the cloudlease-machines entry of infra/aws-operator's boundary_arns output"
  type        = string

  validation {
    condition     = can(regex("^arn:aws(-[a-z]+)*:iam::[0-9]{12}:policy/.+$", var.permissions_boundary_arn))
    error_message = "permissions_boundary_arn must be an IAM policy ARN"
  }
}
