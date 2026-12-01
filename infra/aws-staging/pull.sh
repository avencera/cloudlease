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
# The manifests and partial downloads live in <out-dir>/.pull. Needs bash, curl, openssl and
# b3sum (signing needs no b3sum). CloudFront checks the signature, so these pulls count against its
# always-free 1 TB a month rather than paid S3 egress
set -euo pipefail

readonly sums=BLAKE3SUMS
readonly assemble=ASSEMBLE
readonly state=.pull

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

# the bucket's contents are not trusted to name safe paths
valid_name() {
	[[ $1 =~ ^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$ && /$1/ != */./* && /$1/ != */../* &&
		$1 != "$state" && $1 != "$state"/* ]]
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

# streams the file instead of mapping it: STAGE_JOBS hashes of 24 GiB parts each mapped whole
# pushed a 59 GiB pull host into swap. b3sum hashes streamed input on one core, which still
# outruns the download, so memory stays flat however many hashes run at once
hash_of() {
	b3sum --no-mmap --no-names "$1"
}

# makes a file's directories one level at a time and refuses a symlink on the way or as the
# file itself, before anything reads, writes or replaces it, so nothing outside the output
# tree is touched
make_parent() {
	local rest=${1#"$out"/} dir=$out
	[[ $1 == "$out"/* ]] || die "$1 is outside $out"
	while [[ $rest == */* ]]; do
		dir=$dir/${rest%%/*} rest=${rest#*/}
		[[ ! -L $dir ]] || die "$dir is a symlink; refusing to follow it out of $out"
		# another download may make the same directory at the same moment
		mkdir "$dir" 2>/dev/null || true
		[[ -d $dir ]] || die "$dir is not a directory"
	done
	[[ ! -L $1 ]] || die "$1 is a symlink; refusing to follow it out of $out"
}

# refuses a state file under .pull that is a symlink, which a write or rename would follow out
# of the output tree
no_link() {
	[[ ! -L $1 ]] || die "$1 is a symlink; refusing to write through it"
}

# downloads one object into place once its BLAKE3 hash matches; the partial lives in .pull under
# the object's line number, so names that nest or share a prefix never collide mid-download.
# A file already there that does not match stays until its replacement checks out
fetch() {
	local index=$1 expected=$2 name=$3 dest=$4 partial
	partial=$out/$state/$index.partial
	no_link "$partial"
	make_parent "$dest"
	if [[ -f $dest ]]; then
		[[ $(hash_of "$dest") == "$expected" ]] && return 0
		echo "pull.sh: $dest does not match its blake3 hash; fetching it again" >&2
	fi
	curl -fsS --retry 8 --retry-all-errors --retry-delay 2 -C - -o "$partial" \
		"$origin/$prefix$run/$name?$query"
	if [[ $(hash_of "$partial") != "$expected" ]]; then
		rm -f "$partial"
		echo "pull.sh: $name does not match its blake3 hash; rerun to fetch it again" >&2
		return 1
	fi
	mv -T "$partial" "$dest"
	echo "pulled: $name"
}

pull() {
	run=$1 out=${2%/}
	check_run "$run"
	[[ -n $out ]] || die "the output directory must not be /"
	command -v b3sum >/dev/null ||
		die "needs b3sum to check the run; install it with 'sudo apt-get install b3sum' (Ubuntu 22.04 or later) or 'cargo install b3sum --locked'"
	mkdir -p "$out"
	make_parent "$out/$state/x"
	no_link "$out/$state/$sums.partial"
	query=$(sign "$run")

	# a run is sealed once BLAKE3SUMS exists, and only names in it are ever fetched
	curl -fsS --retry 8 --retry-all-errors --retry-delay 2 -o "$out/$state/$sums.partial" \
		"$origin/$prefix$run/$sums?$query" ||
		die "no $sums for run $run: it is not sealed yet, or the run name is wrong"
	if [[ -n $sums_blake3 && $(hash_of "$out/$state/$sums.partial") != "$sums_blake3" ]]; then
		die "$sums does not match STAGE_SUMS_BLAKE3"
	fi
	mv -T "$out/$state/$sums.partial" "$out/$state/$sums"

	local line hash name has_assemble=no line_number=0
	declare -A names=() lines=()
	while IFS= read -r line; do
		line_number=$((line_number + 1))
		[[ $line =~ ^([0-9a-f]{64})\ \ (.+)$ ]] || die "bad $sums line: $line"
		hash=${BASH_REMATCH[1]} name=${BASH_REMATCH[2]}
		if ! valid_name "$name" || [[ $name == "$sums" ]]; then
			die "bad $sums name: $name"
		fi
		[[ -z ${names[$name]:-} ]] || die "$name is listed twice in $sums"
		names[$name]=$hash
		lines[$name]=$line_number
		[[ $name == "$assemble" ]] && has_assemble=yes
	done <"$out/$state/$sums"

	# ASSEMBLE counts only when this run's BLAKE3SUMS lists it, and is checked against it
	declare -A wholes=() joined=()
	local whole base parts
	if [[ $has_assemble == yes ]]; then
		fetch "${lines[$assemble]}" "${names[$assemble]}" "$assemble" "$out/$state/$assemble" >/dev/null
		while read -r whole base parts; do
			if ! [[ $whole =~ ^[0-9a-f]{64}$ && $parts =~ ^[1-9][0-9]{0,3}$ ]] || ! valid_name "$base"; then
				die "bad $assemble line: $whole $base $parts"
			fi
			[[ -z ${names[$base]:-} && -z ${wholes[$base]:-} ]] || die "$base is both a file and a joined file"
			wholes[$base]="$whole $parts"
		done <"$out/$state/$assemble"
	fi

	# a name may not also be a directory of another, or one would land inside the other
	local path
	for path in "${!names[@]}" "${!wholes[@]}"; do
		while [[ $path == */* ]]; do
			path=${path%/*}
			[[ -z ${names[$path]:-} && -z ${wholes[$path]:-} ]] || die "$path is both a file and a directory"
		done
	done

	# a joined file that still checks out needs none of its parts
	for base in "${!wholes[@]}"; do
		make_parent "$out/$base"
		read -r whole parts <<<"${wholes[$base]}"
		if [[ -f $out/$base && $(hash_of "$out/$base") == "$whole" ]]; then
			joined[$base]=yes
		fi
	done

	export -f fetch hash_of make_parent no_link die
	export out run query origin prefix state
	# shellcheck disable=SC2016 # xargs' arguments are expanded by the inner bash
	for name in "${!names[@]}"; do
		[[ $name == "$assemble" ]] && continue
		if [[ $name =~ ^(.+)\.part-[0-9]{4}$ && -n ${joined[${BASH_REMATCH[1]}]:-} ]]; then
			continue
		fi
		printf '%s %s %s\n' "${lines[$name]}" "${names[$name]}" "$name"
	done |
		xargs -r -P "$jobs" -n 3 bash -c 'set -euo pipefail; fetch "$1" "$2" "$3" "$out/$3"' _ ||
		die "some downloads failed; rerun to resume them"

	local index_part partial
	for base in "${!wholes[@]}"; do
		[[ -n ${joined[$base]:-} ]] && continue
		read -r whole parts <<<"${wholes[$base]}"
		partial=$out/$state/join.partial
		no_link "$partial"
		: >"$partial"
		for ((index_part = 0; index_part < parts; index_part++)); do
			name=$(printf '%s.part-%04d' "$base" "$index_part")
			[[ -n ${names[$name]:-} ]] || die "$base lacks $name in $sums"
			cat "$out/$name" >>"$partial"
		done
		[[ $(hash_of "$partial") == "$whole" ]] || die "$base does not match its blake3 hash once joined"
		make_parent "$out/$base"
		mv -T "$partial" "$out/$base"
		for ((index_part = 0; index_part < parts; index_part++)); do
			rm -f "$(printf '%s.part-%04d' "$out/$base" "$index_part")"
		done
		echo "joined: $base"
	done

	echo "run $run pulled to $out"
}

case ${1:-} in
sign) (($# == 2)) || die "usage: pull.sh sign <run>"; check_run "$2"; sign "$2"; echo ;;
'' | -*) die "usage: pull.sh <run> <out-dir> | pull.sh sign <run>" ;;
*) (($# == 2)) || die "usage: pull.sh <run> <out-dir>"; pull "$1" "$2" ;;
esac
