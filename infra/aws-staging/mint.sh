#!/usr/bin/env bash
# Mints one run's staging credentials and writes them as the env file homebased hands a pool's
# machines (`homebased pool create --env-file`), for stage.sh.
#
#   mint.sh <run> <env-file>   write the file (mode 600); `-` writes to stdout, for ssh
#
# Environment: STAGE_BUCKET, STAGE_REGION, STAGE_PREFIX and STAGE_VPC_ENDPOINT, from
# `terraform output mint_env`; STAGE_HOURS (12), how long the credentials last, 1 to 36.
#
# Run it as an IAM user that may write the bucket, such as the Mac mini's default profile:
# GetFederationToken returns that user's permissions cut down to the session policy here,
# which reaches only <prefix><run>/ and only from the machines VPC's S3 endpoint. Nothing
# can list, read or write another run with them, and a copy taken off the machine is useless
# outside the VPC
set -euo pipefail

die() {
	echo "mint.sh: $*" >&2
	exit 1
}

(($# == 2)) || die "usage: mint.sh <run> <env-file>"
run=$1 out=$2
bucket=${STAGE_BUCKET:?STAGE_BUCKET is required}
region=${STAGE_REGION:?STAGE_REGION is required}
prefix=${STAGE_PREFIX:?STAGE_PREFIX is required}
endpoint=${STAGE_VPC_ENDPOINT:?STAGE_VPC_ENDPOINT is required}
hours=${STAGE_HOURS:-12}

[[ $run =~ ^[A-Za-z0-9_-][A-Za-z0-9._-]*$ ]] || die "run must be letters, digits, '.', '_' and '-': $run"
[[ $bucket =~ ^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$ ]] || die "STAGE_BUCKET is not a bucket name: $bucket"
[[ $prefix =~ ^[a-z0-9][a-z0-9-]*/$ ]] || die "STAGE_PREFIX must be one path segment ending in a slash: $prefix"
[[ $endpoint =~ ^vpce-[0-9a-f]{8,17}$ ]] || die "STAGE_VPC_ENDPOINT is not an endpoint ID: $endpoint"
[[ $hours =~ ^[1-9][0-9]*$ && $hours -le 36 ]] || die "STAGE_HOURS must be 1 to 36"

# DeleteObject lets stage.sh clear parts a file no longer has; the lifecycle rule does the rest
policy=$(printf '{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["s3:AbortMultipartUpload","s3:DeleteObject","s3:GetObject","s3:ListMultipartUploadParts","s3:PutObject"],"Resource":"arn:aws:s3:::%s/%s%s/*","Condition":{"StringEquals":{"aws:SourceVpce":"%s"}}},{"Effect":"Allow","Action":"s3:ListBucket","Resource":"arn:aws:s3:::%s","Condition":{"StringEquals":{"aws:SourceVpce":"%s"},"StringLike":{"s3:prefix":"%s%s/*"}}}]}' \
	"$bucket" "$prefix" "$run" "$endpoint" "$bucket" "$endpoint" "$prefix" "$run")

# the federated user's name shows in CloudTrail; STS allows 2 to 32 characters
name=stage-$run
name=${name:0:32}

umask 077
read -r key_id secret token expires < <(
	aws sts get-federation-token --name "$name" --duration-seconds $((hours * 3600)) --policy "$policy" \
		--query 'Credentials.[AccessKeyId,SecretAccessKey,SessionToken,Expiration]' --output text
)
[[ -n ${expires:-} ]] || die "GetFederationToken returned no credentials"

env=$(printf 'STAGE_BUCKET=%s\nSTAGE_REGION=%s\nSTAGE_PREFIX=%s\nSTAGE_RUN=%s\nAWS_ACCESS_KEY_ID=%s\nAWS_SECRET_ACCESS_KEY=%s\nAWS_SESSION_TOKEN=%s\n' \
	"$bucket" "$region" "$prefix" "$run" "$key_id" "$secret" "$token")
if [[ $out == - ]]; then
	printf '%s\n' "$env"
else
	# a new file, so an existing one's looser mode never carries over to the credentials
	tmp=$(mktemp "$out.XXXXXX")
	trap 'rm -f "$tmp"' EXIT
	printf '%s\n' "$env" >"$tmp"
	mv -f "$tmp" "$out"
fi
echo "mint.sh: credentials for run $run expire $expires" >&2
