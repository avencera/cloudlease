output "machine_env" {
  description = "Environment stage.sh reads on a machine"
  value = {
    STAGE_BUCKET = aws_s3_bucket.staging.id
    STAGE_REGION = var.aws_region
    STAGE_PREFIX = var.staging_prefix
  }
}

output "pull_env" {
  description = "Environment pull.sh reads, besides STAGE_PRIVATE_KEY, the signer's private key file"
  value = {
    STAGE_DOMAIN      = aws_cloudfront_distribution.staging.domain_name
    STAGE_KEY_PAIR_ID = aws_cloudfront_public_key.signer.id
    STAGE_PREFIX      = var.staging_prefix
  }
}

output "distribution_id" {
  description = "The CloudFront distribution, for checking that it has no flat-rate pricing plan"
  value       = aws_cloudfront_distribution.staging.id
}

output "vpc_endpoint_id" {
  description = "The S3 gateway endpoint the bucket policy names"
  value       = aws_vpc_endpoint.s3.id
}
