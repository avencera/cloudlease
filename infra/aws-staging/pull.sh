#!/usr/bin/env bash
# Pulls a sealed run from the staging distribution into a local directory, checking every
# file's BLAKE3 hash and joining split files.
#
#   pull.sh <run> <out-dir>   download, check and join the run; safe to rerun after a failure
#   pull.sh sign <run>        print the signed query string that opens every object of the run
#
# Environment: STAGE_DOMAIN (the distribution's domain), STAGE_KEY_PAIR_ID (its public key ID)
# and STAGE_PRIVATE_KEY (the signer's private key file) are required. Optional:
# STAGE_SUMS_BLAKE3, the hash that `stage.sh seal` printed, so the run's BLAKE3SUMS itself is
# checked too; STAGE_PREFIX (staging/); STAGE_URL_HOURS (6), how long the signature works;
# STAGE_JOBS (8) parallel downloads.
#
# Needs bash, curl, openssl and b3sum (signing needs no b3sum). CloudFront checks the signature, so these pulls
# count against its always-free 1 TB a month rather than paid S3 egress
set -euo pipefail

readonly sums=BLAKE3SUMS
readonly assemble=ASSEMBLE

die() {
	echo "pull.sh: $*" >&2
	exit 1
}

domain=${STAGE_DOMAIN:?STAGE_DOMAIN is required}
key_pair_id=${STAGE_KEY_PAIR_ID:?STAGE_KEY_PAIR_ID is required}
private_key=${STAGE_PRIVATE_KEY:?STAGE_PRIVATE_KEY is required}
prefix=${STAGE_PREFIX:-staging/}
hours=${STAGE_URL_HOURS:-6}
jobs=${STAGE_JOBS:-8}
# another origin, such as a local mirror in tests; the signature still names STAGE_DOMAIN
origin=${STAGE_ORIGIN:-https://$domain}

[[ $hours =~ ^[1-9][0-9]*$ && $hours -le 168 ]] || die "STAGE_URL_HOURS must be 1 to 168"
[[ $jobs =~ ^[1-9][0-9]*$ ]] || die "STAGE_JOBS must be a positive number"
[[ -r $private_key ]] || die "cannot read $private_key"
sums_blake3=${STAGE_SUMS_BLAKE3:-}
[[ -z $sums_blake3 || $sums_blake3 =~ ^[0-9a-f]{64}$ ]] || die "STAGE_SUMS_BLAKE3 must be 64 lowercase hex digits"

check_run() {
	[[ $1 =~ ^[A-Za-z0-9_-][A-Za-z0-9._-]*$ ]] || die "run must be letters, digits, '.', '_' and '-': $1"
}

# CloudFront's URL-safe base64
url_base64() {
	base64 -w 0 | tr '+=/' '-_~'
}

# one custom policy covers every object of the run, so a single signature opens them all
sign() {
	local run=$1 expires policy
	expires=$(($(date +%s) + hours * 3600))
	policy=$(printf '{"Statement":[{"Resource":"https://%s/%s%s/*","Condition":{"DateLessThan":{"AWS:EpochTime":%d}}}]}' \
		"$domain" "$prefix" "$run" "$expires")
	printf 'Policy=%s&Signature=%s&Key-Pair-Id=%s&Hash-Algorithm=SHA256' \
		"$(printf '%s' "$policy" | url_base64)" \
		"$(printf '%s' "$policy" | openssl dgst -sha256 -sign "$private_key" | url_base64)" \
		"$key_pair_id"
}

# b3sum maps a file and hashes it on every core
b3() {
	b3sum --no-names "$1"
}

# downloads one object to <path>.partial, resuming a partial one, and moves it into place only
# once its BLAKE3 hash matches; a file already in place is kept only while it still matches
fetch() {
	local name=$1 expected=$2 path=$out/$1
	if [[ -f $path ]]; then
		[[ $(b3 "$path") == "$expected" ]] && return
		rm -f "$path"
		echo "pull.sh: $name was in place but did not match its blake3 hash; fetching it again" >&2
	fi
	# a joined file's parts are deleted once it checks out, and pull checked it again
	[[ $name =~ ^(.+)\.part-[0-9]{4}$ && -f $out/${BASH_REMATCH[1]} ]] && return
	mkdir -p "$(dirname "$path")"
	curl -fsS --retry 8 --retry-all-errors --retry-delay 2 -C - -o "$path.partial" \
		"$origin/$prefix$run/$name?$query"
	if [[ $(b3 "$path.partial") != "$expected" ]]; then
		rm -f "$path.partial"
		echo "pull.sh: $name does not match its blake3 hash; it was removed, rerun to fetch it again" >&2
		return 1
	fi
	mv "$path.partial" "$path"
	echo "pulled: $name"
}

pull() {
	run=$1 out=$2
	check_run "$run"
	command -v b3sum >/dev/null ||
		die "needs b3sum to check the run; install it with 'sudo apt-get install b3sum' (Ubuntu 22.04 or later) or 'cargo install b3sum'"
	mkdir -p "$out"
	query=$(sign "$run")

	# a run is sealed once BLAKE3SUMS exists, and only names in it are ever fetched
	curl -fsS --retry 8 --retry-all-errors --retry-delay 2 -o "$out/$sums.partial" \
		"$origin/$prefix$run/$sums?$query" ||
		die "no $sums for run $run: it is not sealed yet, or the run name is wrong"
	if [[ -n $sums_blake3 && $(b3 "$out/$sums.partial") != "$sums_blake3" ]]; then
		die "$sums does not match STAGE_SUMS_BLAKE3"
	fi
	mv "$out/$sums.partial" "$out/$sums"

	# the bucket's contents are not trusted to name safe paths
	local line name
	while IFS= read -r line; do
		[[ $line =~ ^[0-9a-f]{64}\ \ ([A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*)$ ]] || die "bad $sums line: $line"
		name=${BASH_REMATCH[1]}
		[[ /$name/ != */./* && /$name/ != */../* ]] || die "bad $sums name: $name"
	done <"$out/$sums"

	export -f fetch b3
	export out run query origin prefix

	# ASSEMBLE comes first, so a file joined by an earlier pull is checked before its parts are
	# skipped
	local assemble_hash whole base parts index path
	assemble_hash=$(awk -v name="$assemble" '$2 == name { print $1 }' "$out/$sums")
	if [[ -n $assemble_hash ]]; then
		fetch "$assemble" "$assemble_hash" || die "rerun to fetch $assemble again"
		while read -r whole base parts; do
			[[ $whole =~ ^[0-9a-f]{64}$ && $base =~ ^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$ &&
				/$base/ != */./* && /$base/ != */../* && $parts =~ ^[1-9][0-9]{0,3}$ ]] ||
				die "bad $assemble line: $whole $base $parts"
			path=$out/$base
			if [[ -f $path && $(b3 "$path") != "$whole" ]]; then
				rm -f "$path"
				echo "pull.sh: $base was in place but did not match its blake3 hash; joining it again" >&2
			fi
		done <"$out/$assemble"
	fi

	# shellcheck disable=SC2016 # expanded by the inner bash, from xargs' arguments
	awk '{ print $1, $2 }' "$out/$sums" |
		xargs -P "$jobs" -n 2 bash -c 'fetch "$2" "$1"' _ ||
		die "some downloads failed; rerun to resume them"

	if [[ -n $assemble_hash ]]; then
		while read -r whole base parts; do
			path=$out/$base
			[[ -f $path ]] && continue
			: >"$path.partial"
			for ((index = 0; index < parts; index++)); do
				cat "$(printf '%s.part-%04d' "$path" "$index")" >>"$path.partial"
			done
			[[ $(b3 "$path.partial") == "$whole" ]] ||
				die "$base does not match its blake3 hash once joined"
			mv "$path.partial" "$path"
			for ((index = 0; index < parts; index++)); do
				rm -f "$(printf '%s.part-%04d' "$path" "$index")"
			done
			echo "joined: $base"
		done <"$out/$assemble"
	fi

	echo "run $run pulled to $out"
}

case ${1:-} in
sign) (($# == 2)) || die "usage: pull.sh sign <run>"; check_run "$2"; sign "$2"; echo ;;
'' | -*) die "usage: pull.sh <run> <out-dir> | pull.sh sign <run>" ;;
*) (($# == 2)) || die "usage: pull.sh <run> <out-dir>"; pull "$1" "$2" ;;
esac
