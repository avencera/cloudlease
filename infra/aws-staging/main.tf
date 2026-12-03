data "aws_partition" "current" {}

locals {
  bucket_name = "cloudlease-staging-${var.aws_account_id}-${var.aws_region}"
  bucket_arn  = "arn:${data.aws_partition.current.partition}:s3:::${local.bucket_name}"
  staged_arn  = "${local.bucket_arn}/${var.staging_prefix}*"

  common_tags = {
    ManagedBy = "Terraform"
    Service   = "cloudlease-staging"
  }
}

resource "aws_s3_bucket" "staging" {
  bucket = local.bucket_name

  # a destroy with staged objects fails rather than deleting a run's outputs
  force_destroy = false

  tags = local.common_tags
}

# the policy below is the only grant: no ACL, no public policy, every object the bucket's own
resource "aws_s3_bucket_public_access_block" "staging" {
  bucket = aws_s3_bucket.staging.id

  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

resource "aws_s3_bucket_ownership_controls" "staging" {
  bucket = aws_s3_bucket.staging.id

  rule {
    object_ownership = "BucketOwnerEnforced"
  }
}

resource "aws_s3_bucket_server_side_encryption_configuration" "staging" {
  bucket = aws_s3_bucket.staging.id

  rule {
    apply_server_side_encryption_by_default {
      sse_algorithm = "AES256"
    }
  }
}

# versioning stays off, so an expired or overwritten object is gone rather than kept as a
# billed noncurrent version
resource "aws_s3_bucket_lifecycle_configuration" "staging" {
  bucket = aws_s3_bucket.staging.id

  rule {
    id     = "expire-staged-outputs"
    status = "Enabled"

    filter {}

    expiration {
      days = var.expiration_days
    }

    # parts of an upload a lost machine never finished bill like objects until aborted
    abort_incomplete_multipart_upload {
      days_after_initiation = 1
    }
  }
}

# Routes the machines' S3 traffic over the VPC instead of their public addresses, and is what
# cloudlease stage mint's session policies name: a run's credentials work only on requests
# through it, so from an instance in the machines VPC. EC2 to same-region S3 is free either
# way. The endpoint policy stays AWS's default full access, since a machine already reaches
# every bucket over its internet route and a narrower one would only break reads such as the
# us-east-1 open-data buckets
resource "aws_vpc_endpoint" "s3" {
  vpc_id            = var.vpc_id
  service_name      = "com.amazonaws.${var.aws_region}.s3"
  vpc_endpoint_type = "Gateway"
  route_table_ids   = [var.route_table_id]

  tags = merge(local.common_tags, { Name = "cloudlease-staging-s3" })
}

# Machines stage with temporary credentials cloudlease stage mint makes per run, whose session
# policy holds their scope (one run's prefix, through the endpoint above only), so this policy
# grants nothing to them and nothing to any other principal but the distribution
data "aws_iam_policy_document" "staging" {
  statement {
    sid       = "DistributionReadsStaging"
    effect    = "Allow"
    actions   = ["s3:GetObject"]
    resources = [local.staged_arn]

    principals {
      type        = "Service"
      identifiers = ["cloudfront.amazonaws.com"]
    }

    condition {
      test     = "StringEquals"
      variable = "AWS:SourceArn"
      values   = [aws_cloudfront_distribution.staging.arn]
    }
  }

  statement {
    sid       = "TlsOnly"
    effect    = "Deny"
    actions   = ["s3:*"]
    resources = [local.bucket_arn, "${local.bucket_arn}/*"]

    principals {
      type        = "*"
      identifiers = ["*"]
    }

    condition {
      test     = "Bool"
      variable = "aws:SecureTransport"
      values   = ["false"]
    }
  }
}

resource "aws_s3_bucket_policy" "staging" {
  bucket = aws_s3_bucket.staging.id
  policy = data.aws_iam_policy_document.staging.json

  # S3 checks the policy against the block before accepting it
  depends_on = [aws_s3_bucket_public_access_block.staging]
}

resource "aws_cloudfront_origin_access_control" "staging" {
  name                              = local.bucket_name
  description                       = "cloudlease staging: signed reads of the private bucket"
  origin_access_control_origin_type = "s3"
  signing_behavior                  = "always"
  signing_protocol                  = "sigv4"
}

# a new key replaces the old one only after the key group trusts it, so a rotation never leaves
# the distribution without a signer
resource "aws_cloudfront_public_key" "signer" {
  name_prefix = "cloudlease-staging-"
  comment     = "cloudlease staging pull signer"
  encoded_key = file(pathexpand(var.signer_public_key_file))

  lifecycle {
    create_before_destroy = true
  }
}

resource "aws_cloudfront_key_group" "signers" {
  name    = "cloudlease-staging"
  comment = "Keys whose signed URLs may pull staged outputs"
  items   = [aws_cloudfront_public_key.signer.id]
}

# each pull fetches an object once, so caching buys nothing and would hold copies at the edge;
# without it CloudFront passes range requests straight to S3
data "aws_cloudfront_cache_policy" "disabled" {
  name = "Managed-CachingDisabled"
}

# A distribution with no flat-rate pricing plan bills pay-as-you-go, which includes the
# always-free 1 TB a month out; the flat-rate free plan caps at 100 GB
resource "aws_cloudfront_distribution" "staging" {
  enabled         = true
  comment         = "cloudlease staging: signed pulls of staged outputs"
  price_class     = var.price_class
  http_version    = "http2and3"
  is_ipv6_enabled = true

  origin {
    origin_id                = "staging"
    domain_name              = aws_s3_bucket.staging.bucket_regional_domain_name
    origin_access_control_id = aws_cloudfront_origin_access_control.staging.id
  }

  default_cache_behavior {
    target_origin_id       = "staging"
    viewer_protocol_policy = "https-only"
    allowed_methods        = ["GET", "HEAD"]
    cached_methods         = ["GET", "HEAD"]
    cache_policy_id        = data.aws_cloudfront_cache_policy.disabled.id
    compress               = false
    trusted_key_groups     = [aws_cloudfront_key_group.signers.id]
  }

  restrictions {
    geo_restriction {
      restriction_type = "none"
    }
  }

  viewer_certificate {
    cloudfront_default_certificate = true
  }

  tags = local.common_tags
}
