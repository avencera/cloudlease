#!/usr/bin/env bash
# Stages a run's outputs in the cloudlease staging bucket from an AWS machine, for pull.sh to
# fetch through CloudFront.
#
#   stage.sh put <run> <file> [<name>]  upload one finished output as <name> (default: the
#                                       file's name), skipped when already staged unchanged
#   stage.sh has <run> <name>           exit 0 when <name> is staged with its BLAKE3 hash
#   stage.sh seal <run>                 write the run's BLAKE3SUMS and print its BLAKE3 hash
#   stage.sh watch [<flag>]             wait for a Spot interruption notice, then create
#                                       <flag> (default /run/cloudlease-interrupted) and exit
#
# Environment: STAGE_BUCKET (required), STAGE_REGION (us-east-1), STAGE_PREFIX (staging/),
# STAGE_CONCURRENCY (32 parallel part uploads).
#
# Requests are unsigned: the bucket takes them only through the machines VPC's S3 endpoint.
# Needs AWS CLI v2, and b3sum for put and seal. A file over 24 GiB is uploaded as <name>.part-0000, -0001, ... so no object
# reaches CloudFront's 30 GB limit, and pull.sh joins the parts again
set -euo pipefail

readonly max_part_bytes=$((24 * 1024 * 1024 * 1024))
readonly sums=BLAKE3SUMS
readonly assemble=ASSEMBLE

bucket=${STAGE_BUCKET:?STAGE_BUCKET is required}
region=${STAGE_REGION:-us-east-1}
prefix=${STAGE_PREFIX:-staging/}
# smaller parts only exercise the split in tests
part_bytes=${STAGE_PART_BYTES:-$max_part_bytes}

die() {
	echo "stage.sh: $*" >&2
	exit 1
}

if ((part_bytes < 1 || part_bytes > max_part_bytes)); then
	die "STAGE_PART_BYTES must be 1 to $max_part_bytes"
fi

# the transfer settings go in a config of their own so a machine's ~/.aws stays untouched
if [[ -z ${AWS_CONFIG_FILE:-} ]]; then
	AWS_CONFIG_FILE=$(mktemp)
	trap 'rm -f "$AWS_CONFIG_FILE"' EXIT
	printf '[default]\ns3 =\n  max_concurrent_requests = %s\n  multipart_chunksize = 128MB\n' \
		"${STAGE_CONCURRENCY:-32}" >"$AWS_CONFIG_FILE"
	export AWS_CONFIG_FILE
fi

# put and seal hash; has and watch work without b3sum
need_b3sum() {
	command -v b3sum >/dev/null ||
		die "needs b3sum to hash; install it with 'sudo apt-get install b3sum' (Ubuntu 22.04 or later) or 'cargo install b3sum'"
}

# prints the BLAKE3 hash of a file, or of standard input for -
b3() {
	b3sum --no-names "$1"
}

s3() {
	aws --region "$region" --endpoint-url "https://s3.$region.amazonaws.com" --no-sign-request "$@"
}

check_run() {
	[[ $1 =~ ^[A-Za-z0-9_-][A-Za-z0-9._-]*$ ]] || die "run must be letters, digits, '.', '_' and '-': $1"
}

# names become URL paths and local paths on the puller, so only plain segments are allowed
check_name() {
	[[ $1 =~ ^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$ ]] || die "name must be '/'-separated segments of letters, digits, '.', '_' and '-': $1"
	[[ /$1/ != */./* && /$1/ != */../* ]] || die "name must not have a '.' or '..' segment: $1"
	[[ $1 != "$sums" && $1 != "$assemble" ]] || die "$1 is reserved for the seal"
	[[ ! $1 =~ \.part-[0-9]{4}$ ]] || die "names ending in .part-NNNN are reserved for split files: $1"
}

key() {
	printf '%s%s/%s' "$prefix" "$1" "$2"
}

# prints a staged object's metadata field, or nothing when the object or field is absent
meta() {
	local value
	value=$(s3 s3api head-object --bucket "$bucket" --key "$1" --query "Metadata.\"$2\"" --output text 2>/dev/null) || return 0
	[[ $value == None ]] || printf '%s' "$value"
}

# prints bytes [offset, offset+length) of a file; tail | head would kill tail with SIGPIPE
# before the end of the file, which pipefail turns into a failure
read_range() {
	dd if="$1" iflag=skip_bytes,count_bytes skip="$2" count="$3" bs=8M status=none
}

# prints a file's size, following a symlink as b3sum and dd do
file_size() {
	stat -L -c %s "$1"
}

# a whole file is hashed in place, where b3sum maps it and uses every core; a range is streamed
hash_range() {
	if (($2 == 0 && $3 == $(file_size "$1"))); then
		b3 "$1"
	else
		read_range "$1" "$2" "$3" | b3 -
	fi
}

# uploads bytes [offset, offset+length) of a file unless the object already holds them; a part
# of a split file also names its whole file's hash and part count, and is uploaded again when
# either differs, since a rebuilt file can share a part's bytes with the one staged before
upload_range() {
	local file=$1 offset=$2 length=$3 object=$4 whole=${5:-} parts=${6:-} hash metadata
	hash=$(hash_range "$file" "$offset" "$length")
	metadata=blake3=$hash
	[[ -z $whole ]] || metadata+=,whole-blake3=$whole,whole-parts=$parts
	if [[ $(meta "$object" blake3) == "$hash" ]] &&
		[[ -z $whole || ($(meta "$object" whole-blake3) == "$whole" && $(meta "$object" whole-parts) == "$parts") ]]; then
		echo "already staged: $object"
		return
	fi
	read_range "$file" "$offset" "$length" |
		s3 s3 cp - "s3://$bucket/$object" --expected-size "$length" \
			--metadata "$metadata" --only-show-errors
	echo "staged: $object"
}

put() {
	local run=$1 file=$2 name=${3:-$(basename "$2")}
	check_run "$run"
	check_name "$name"
	[[ -f $file ]] || die "not a file: $file"
	need_b3sum

	local size
	size=$(file_size "$file")
	if ((size <= part_bytes)); then
		upload_range "$file" 0 "$size" "$(key "$run" "$name")"
		return
	fi

	local parts=$(((size + part_bytes - 1) / part_bytes)) whole index offset
	((parts <= 9999)) || die "$file needs more than 9999 parts"
	whole=$(b3 "$file")
	for ((index = 0; index < parts; index++)); do
		offset=$((index * part_bytes))
		upload_range "$file" "$offset" $((size - offset < part_bytes ? size - offset : part_bytes)) \
			"$(key "$run" "$(printf '%s.part-%04d' "$name" "$index")")" "$whole" "$parts"
	done
}

has() {
	check_run "$1"
	check_name "$2"
	[[ $(meta "$(key "$1" "$2")" blake3) =~ ^[0-9a-f]{64}$ ]]
}

seal() {
	local run=$1
	check_run "$run"
	need_b3sum
	local root
	root=$(key "$run" "")

	local keys
	keys=$(s3 s3api list-objects-v2 --bucket "$bucket" --prefix "$root" --query 'Contents[].Key' --output text)
	[[ -n $keys && $keys != None ]] || die "nothing staged under $root"

	local work
	work=$(mktemp -d)
	local object name hash whole parts base
	: >"$work/sums"
	: >"$work/wholes"
	for object in $keys; do
		name=${object#"$root"}
		[[ $name == "$sums" || $name == "$assemble" ]] && continue
		hash=$(meta "$object" blake3)
		[[ $hash =~ ^[0-9a-f]{64}$ ]] || die "$object has no blake3 hash; stage it with stage.sh put"
		printf '%s  %s\n' "$hash" "$name" >>"$work/sums"
		if [[ $name =~ ^(.+)\.part-[0-9]{4}$ ]]; then
			base=${BASH_REMATCH[1]}
			whole=$(meta "$object" whole-blake3)
			parts=$(meta "$object" whole-parts)
			[[ $whole =~ ^[0-9a-f]{64}$ && $parts =~ ^[1-9][0-9]*$ ]] ||
				die "$object is a part without its file's blake3 hash; stage it with stage.sh put"
			printf '%s  %s  %s\n' "$whole" "$base" "$parts" >>"$work/wholes"
		fi
	done

	# every part of a split file must come from the same file, and all of them must be there
	sort -u "$work/wholes" >"$work/assemble"
	# shellcheck disable=SC2094 # the loop and awk both only read it
	while read -r whole base parts; do
		[[ $(awk -v b="$base" '$2 == b' "$work/assemble" | wc -l) -eq 1 ]] ||
			die "$base was staged from different files; stage it again"
		[[ $(grep -cE "  ${base//./\\.}\.part-[0-9]{4}$" "$work/sums") -eq $parts ]] ||
			die "$base has missing parts; stage it again"
	done <"$work/assemble"

	if [[ -s $work/assemble ]]; then
		hash=$(b3 "$work/assemble")
		s3 s3 cp "$work/assemble" "s3://$bucket/$root$assemble" --metadata "blake3=$hash" --only-show-errors
		printf '%s  %s\n' "$hash" "$assemble" >>"$work/sums"
	fi
	LC_ALL=C sort -k 2 "$work/sums" -o "$work/sums"
	hash=$(b3 "$work/sums")
	# written last: pull.sh treats a run without BLAKE3SUMS as still running
	s3 s3 cp "$work/sums" "s3://$bucket/$root$sums" --metadata "blake3=$hash" --only-show-errors
	rm -rf "$work"
	echo "$hash"
}

# EC2 posts spot/instance-action about two minutes before it takes the instance back
watch() {
	local flag=${1:-/run/cloudlease-interrupted} imds=http://169.254.169.254/latest token=
	while :; do
		if [[ -z $token ]]; then
			token=$(curl -sf -X PUT "$imds/api/token" -H 'X-aws-ec2-metadata-token-ttl-seconds: 21600') || token=
		fi
		case $(curl -s -o /dev/null -w '%{http_code}' -H "X-aws-ec2-metadata-token: $token" "$imds/meta-data/spot/instance-action") in
		200)
			touch "$flag"
			echo "Spot interruption notice: $flag created"
			return
			;;
		401) token= ;;
		esac
		sleep 5
	done
}

case ${1:-} in
put) (($# == 3 || $# == 4)) || die "usage: stage.sh put <run> <file> [<name>]"; put "$2" "$3" "${4:-}" ;;
has) (($# == 3)) || die "usage: stage.sh has <run> <name>"; has "$2" "$3" ;;
seal) (($# == 2)) || die "usage: stage.sh seal <run>"; seal "$2" ;;
watch) (($# <= 2)) || die "usage: stage.sh watch [<flag>]"; watch "${2:-}" ;;
*) die "usage: stage.sh put|has|seal|watch ..." ;;
esac
