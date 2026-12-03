output "mint_env" {
  description = "Environment cloudlease stage mint reads to make a run's staging credentials"
  value = {
    STAGE_BUCKET       = aws_s3_bucket.staging.id
    STAGE_REGION       = var.aws_region
    STAGE_PREFIX       = var.staging_prefix
    STAGE_VPC_ENDPOINT = aws_vpc_endpoint.s3.id
  }
}

output "pull_env" {
  description = "Environment cloudlease pull reads, besides STAGE_PRIVATE_KEY, the signer's private key file"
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
