#!/usr/bin/env bash
# Stages one run's outputs in the cloudlease staging bucket from an AWS machine, for pull.sh to
# fetch through CloudFront.
#
#   stage.sh put <file> [<name>]  upload one finished output as <name> (default: the file's
#                                 name), skipped when it is already staged unchanged
#   stage.sh has <name>           exit 0 when <name> is staged in full
#   stage.sh seal                 write the run's BLAKE3SUMS and print its BLAKE3 hash
#   stage.sh watch [<flag>]       wait for a Spot interruption notice, then create <flag>
#                                 (default /run/cloudlease-interrupted) and exit
#
# Environment: the lines mint.sh writes, which homebased hands a pool's machines with
# --env-file: STAGE_BUCKET, STAGE_REGION, STAGE_PREFIX, STAGE_RUN and the run's temporary
# AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY and AWS_SESSION_TOKEN, which reach only
# <prefix><run>/ and only through the machines VPC's S3 endpoint. Optional:
# STAGE_CONCURRENCY (32 parallel part uploads).
#
# Needs AWS CLI v2, and b3sum for put and seal. A file over 24 GiB is uploaded as <name>.part-0000, -0001, ... so pulls
# resume part by part and no object comes near CloudFront's 50 GB response limit; pull.sh
# joins the parts again
set -euo pipefail

readonly max_part_bytes=$((24 * 1024 * 1024 * 1024))
readonly sums=BLAKE3SUMS
readonly assemble=ASSEMBLE

die() {
	echo "stage.sh: $*" >&2
	exit 1
}

bucket=${STAGE_BUCKET:?STAGE_BUCKET is required}
region=${STAGE_REGION:-us-east-1}
prefix=${STAGE_PREFIX:-staging/}
run=${STAGE_RUN:?STAGE_RUN is required}
# smaller parts only exercise the split in tests
part_bytes=${STAGE_PART_BYTES:-$max_part_bytes}

((part_bytes >= 1 && part_bytes <= max_part_bytes)) || die "STAGE_PART_BYTES must be 1 to $max_part_bytes"
[[ $run =~ ^[A-Za-z0-9_-][A-Za-z0-9._-]*$ ]] || die "STAGE_RUN must be letters, digits, '.', '_' and '-': $run"
readonly root=$prefix$run/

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
		die "needs b3sum to hash; install it with 'sudo apt-get install b3sum' (Ubuntu 22.04 or later) or 'cargo install b3sum --locked'"
}

# prints the BLAKE3 hash of a file, or of standard input for -
b3() {
	b3sum --no-names "$1"
}

# the regional endpoint resolves to the addresses the gateway endpoint routes
s3() {
	aws --region "$region" --endpoint-url "https://s3.$region.amazonaws.com" "$@"
}

# names become URL paths and local paths on the puller, so only plain segments are allowed
check_name() {
	[[ $1 =~ ^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$ ]] || die "name must be '/'-separated segments of letters, digits, '.', '_' and '-': $1"
	[[ /$1/ != */./* && /$1/ != */../* ]] || die "name must not have a '.' or '..' segment: $1"
	[[ $1 != "$sums" && $1 != "$assemble" ]] || die "$1 is reserved for the seal"
	# pull.sh keeps its manifests and partial downloads there, and refuses names under it
	[[ $1 != .pull && $1 != .pull/* ]] || die "names under .pull are reserved for pull.sh: $1"
	[[ ! $1 =~ \.part-[0-9]{4}$ ]] || die "names ending in .part-NNNN are reserved for split files: $1"
}

# prints a staged object's metadata field, or nothing when the object or field is absent
meta() {
	local value
	value=$(s3 s3api head-object --bucket "$bucket" --key "$1" --query "Metadata.\"$2\"" --output text 2>/dev/null) || return 0
	[[ $value == None ]] || printf '%s' "$value"
}

# prints the keys under a prefix, one per line, and fails when S3 does; a caller captures
# the list before reading it, since a failed listing read straight from a process
# substitution would look like an empty one
keys() {
	local listed
	listed=$(s3 s3api list-objects-v2 --bucket "$bucket" --prefix "$1" --query 'Contents[].Key' --output text) || return
	[[ $listed == None ]] || tr '\t' '\n' <<<"$listed" | sed '/^$/d'
}

# bytes [offset, offset+length) of a file; dd reads exactly that many, where tail | head
# could die of SIGPIPE once head has its share
range() {
	dd if="$1" iflag=skip_bytes,count_bytes skip="$2" count="$3" bs=4M status=none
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
		range "$1" "$2" "$3" | b3 -
	fi
}

part_key() {
	printf '%s%s.part-%04d' "$root" "$1" "$2"
}

# uploads a range unless the object already holds the same bytes with the same metadata
upload_range() {
	local file=$1 offset=$2 length=$3 object=$4 whole=${5:-} parts=${6:-} hash metadata
	hash=$(hash_range "$file" "$offset" "$length")
	if [[ $(meta "$object" blake3) == "$hash" && $(meta "$object" whole-blake3) == "$whole" &&
		$(meta "$object" whole-parts) == "$parts" ]]; then
		echo "already staged: $object"
		return
	fi
	metadata=blake3=$hash
	[[ -z $whole ]] || metadata+=,whole-blake3=$whole,whole-parts=$parts
	range "$file" "$offset" "$length" |
		s3 s3 cp - "s3://$bucket/$object" --expected-size "$length" --metadata "$metadata" --only-show-errors
	echo "staged: $object"
}

# removes the shape a name was staged in before, so a file staged whole and then split, or
# split into more parts than now, leaves nothing stale for seal to trip on
remove_stale() {
	local name=$1 keep_whole=$2 parts=$3 object index listed
	# before anything is deleted or uploaded, so a failed listing leaves the old shape whole
	listed=$(keys "$root$name.part-") || die "could not list the parts of $name staged before"
	if [[ $keep_whole == no && -n $(meta "$root$name" blake3) ]]; then
		s3 s3api delete-object --bucket "$bucket" --key "$root$name" >/dev/null
	fi
	while IFS= read -r object; do
		[[ $object =~ \.part-([0-9]{4})$ ]] || continue
		index=$((10#${BASH_REMATCH[1]}))
		if ((index >= parts)); then
			s3 s3api delete-object --bucket "$bucket" --key "$object" >/dev/null
		fi
	done <<<"$listed"
}

put() {
	local file=$1 name=${2:-$(basename "$1")}
	check_name "$name"
	[[ -f $file ]] || die "not a file: $file"
	need_b3sum

	local size
	size=$(file_size "$file")
	# the old shape goes first, so a machine stopped partway leaves a name has refuses, never
	# one has accepts and seal rejects
	if ((size <= part_bytes)); then
		remove_stale "$name" yes 0
		upload_range "$file" 0 "$size" "$root$name"
		return
	fi

	local parts=$(((size + part_bytes - 1) / part_bytes)) whole index offset
	((parts <= 9999)) || die "$file needs more than 9999 parts"
	whole=$(b3 "$file")
	remove_stale "$name" no "$parts"
	for ((index = 0; index < parts; index++)); do
		offset=$((index * part_bytes))
		upload_range "$file" "$offset" $((size - offset < part_bytes ? size - offset : part_bytes)) \
			"$(part_key "$name" "$index")" "$whole" "$parts"
	done
}

# a name is staged whole, or as every part of one file
has() {
	local name=$1 whole parts index
	check_name "$name"
	[[ $(meta "$root$name" blake3) =~ ^[0-9a-f]{64}$ ]] && return 0
	whole=$(meta "$(part_key "$name" 0)" whole-blake3)
	parts=$(meta "$(part_key "$name" 0)" whole-parts)
	[[ $whole =~ ^[0-9a-f]{64}$ && $parts =~ ^[1-9][0-9]*$ ]] || return 1
	for ((index = 1; index < parts; index++)); do
		[[ $(meta "$(part_key "$name" "$index")" whole-blake3) == "$whole" ]] || return 1
	done
}

seal() {
	local work object name hash whole parts base listed
	need_b3sum
	work=$(mktemp -d)
	: >"$work/sums"
	: >"$work/wholes"
	listed=$(keys "$root") || die "could not list $root"
	while IFS= read -r object; do
		[[ -n $object ]] || continue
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
	done <<<"$listed"
	[[ -s $work/sums ]] || die "nothing staged under $root"

	# every part of a split file must come from the same file, and all of them must be there
	sort -u "$work/wholes" >"$work/assemble"
	# shellcheck disable=SC2094 # the loop and awk both only read it
	while read -r whole base parts; do
		[[ $(awk -v b="$base" '$2 == b' "$work/assemble" | wc -l) -eq 1 ]] ||
			die "$base was staged from different files; stage it again"
		[[ $(awk -v b="$base" '$2 == b' "$work/sums" | wc -l) -eq 0 ]] ||
			die "$base is staged both whole and as parts; stage it again"
		[[ $(awk -v b="$base" 'index($2, b ".part-") == 1 && length($2) == length(b) + 10' "$work/sums" | wc -l) -eq $parts ]] ||
			die "$base has missing parts; stage it again"
	done <"$work/assemble"

	# pull.sh refuses a run where one name is also another's directory, so seal does too,
	# before it seals a run that could never be pulled
	declare -A taken=()
	while read -r _ name; do taken[$name]=1; done <"$work/sums"
	while read -r _ base _; do taken[$base]=1; done <"$work/assemble"
	local path
	for name in "${!taken[@]}"; do
		path=$name
		while [[ $path == */* ]]; do
			path=${path%/*}
			[[ -z ${taken[$path]:-} ]] || die "$path is both a file and a directory of $name; stage one of them under another name"
		done
	done

	if [[ -s $work/assemble ]]; then
		hash=$(b3 "$work/assemble")
		s3 s3 cp "$work/assemble" "s3://$bucket/$root$assemble" --metadata "blake3=$hash" --only-show-errors
		printf '%s  %s\n' "$hash" "$assemble" >>"$work/sums"
	fi
	LC_ALL=C sort -k 2 "$work/sums" -o "$work/sums"
	hash=$(b3 "$work/sums")
	# written last: pull.sh takes a run without BLAKE3SUMS as unfinished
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
put) (($# == 2 || $# == 3)) || die "usage: stage.sh put <file> [<name>]"; put "$2" "${3:-}" ;;
has) (($# == 2)) || die "usage: stage.sh has <name>"; has "$2" ;;
seal) (($# == 1)) || die "usage: stage.sh seal"; seal ;;
watch) (($# <= 2)) || die "usage: stage.sh watch [<flag>]"; watch "${2:-}" ;;
*) die "usage: stage.sh put|has|seal|watch ..." ;;
esac
