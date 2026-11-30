#!/usr/bin/env bash
# Stages a run with stage.sh into a fake S3 (an `aws` stand-in over a directory), pulls it with
# pull.sh from a local HTTP server over that directory, and checks the files, the split and
# join, the rerun paths, the refusal of tampered objects and stale local files, a missing
# b3sum and the URL signature. Needs bash, python3, openssl, curl and b3sum; touches no AWS account
set -euo pipefail

# a caller that ignores SIGPIPE would hide a pipe closed early in stage.sh, which kills the
# script on a machine
if [[ -z ${STAGE_TEST_SIGPIPE:-} ]]; then
	exec env --default-signal=PIPE STAGE_TEST_SIGPIPE=1 "$0" "$@"
fi

here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
server=
cleanup() {
	[[ -n $server ]] && kill "$server" 2>/dev/null
	rm -rf "$work"
}
trap cleanup EXIT

fail() {
	echo "FAIL: $*" >&2
	exit 1
}

command -v b3sum >/dev/null || fail "needs b3sum: sudo apt-get install b3sum, or cargo install b3sum"
b3() { b3sum --no-names "$1"; }

mkdir -p "$work/bin" "$work/s3/bucket" "$work/meta" "$work/src/sub"

# the subset of AWS CLI v2 stage.sh calls, over $FAKE_S3/<bucket>/<key> with metadata beside it
cat >"$work/bin/aws" <<'FAKE'
#!/usr/bin/env bash
set -euo pipefail
args=()
while (($#)); do
	case $1 in
	--region | --endpoint-url | --expected-size | --output) shift 2 ;;
	--no-sign-request | --only-show-errors) shift ;;
	*) args+=("$1"); shift ;;
	esac
done
set -- "${args[@]}"
case "$1 $2" in
"s3 cp")
	src=$3 dest=${4#s3://} metadata=
	[[ ${5:-} == --metadata ]] && metadata=$6
	mkdir -p "$FAKE_S3/$(dirname "$dest")" "$FAKE_META/$(dirname "$dest")"
	if [[ $src == - ]]; then cat >"$FAKE_S3/$dest"; else cp "$src" "$FAKE_S3/$dest"; fi
	tr ',' '\n' <<<"$metadata" >"$FAKE_META/$dest"
	;;
"s3api head-object")
	object=$4/$6 field=${8#Metadata.}
	field=${field//\"/}
	[[ -f $FAKE_S3/$object ]] || { echo "Not Found" >&2; exit 254; }
	value=$(sed -n "s/^$field=//p" "$FAKE_META/$object")
	echo "${value:-None}"
	;;
"s3api list-objects-v2")
	keys=$(cd "$FAKE_S3/$4" && find "${6%/}" -type f 2>/dev/null | LC_ALL=C sort | paste -sd '\t')
	echo "${keys:-None}"
	;;
*) echo "fake aws: unsupported: $*" >&2; exit 2 ;;
esac
FAKE
chmod +x "$work/bin/aws"
export PATH=$work/bin:$PATH FAKE_S3=$work/s3 FAKE_META=$work/meta
# megabytes left after a part, more than a pipe buffers, so reading a range from a stream that
# ends early would fail
export STAGE_BUCKET=bucket STAGE_PART_BYTES=4000000

head -c 700 /dev/urandom >"$work/src/a.bin"
head -c 300 /dev/urandom >"$work/src/sub/b.bin"
head -c 10000000 /dev/urandom >"$work/src/big.bin"
ln -s a.bin "$work/src/link.bin"

stage=$here/stage.sh
"$stage" put run-1 "$work/src/a.bin" >/dev/null
"$stage" put run-1 "$work/src/sub/b.bin" sub/b.bin >/dev/null
"$stage" put run-1 "$work/src/big.bin" >/dev/null
"$stage" put run-1 "$work/src/link.bin" >/dev/null
[[ -f $work/s3/bucket/staging/run-1/big.bin.part-0002 && ! -e $work/s3/bucket/staging/run-1/big.bin.part-0003 ]] ||
	fail "a 10 MB file with 4 MB parts should stage as three parts"
cmp -s "$work/src/a.bin" "$work/s3/bucket/staging/run-1/link.bin" || fail "a symlink should stage its target's bytes"
[[ $("$stage" put run-1 "$work/src/a.bin") == "already staged: staging/run-1/a.bin" ]] ||
	fail "staging an unchanged file again should skip it"
"$stage" has run-1 sub/b.bin || fail "has should find a staged name"
! "$stage" has run-1 missing.bin || fail "has should not find an unstaged name"
! "$stage" put run-1 "$work/src/a.bin" ../escape 2>/dev/null || fail "a '..' name should be refused"
! "$stage" put run-1 "$work/src/a.bin" BLAKE3SUMS 2>/dev/null || fail "the seal's name should be refused"
[[ $(<"$work/meta/bucket/staging/run-1/a.bin") == "blake3=$(b3 "$work/src/a.bin")" ]] ||
	fail "a staged file should carry its blake3 hash"
[[ $(<"$work/meta/bucket/staging/run-1/big.bin.part-0001") == "blake3=$(dd if="$work/src/big.bin" bs=4000000 skip=1 count=1 status=none | b3 -)
whole-blake3=$(b3 "$work/src/big.bin")
whole-parts=3" ]] || fail "a part should carry its own hash, its file's and the part count"

sums_b3=$("$stage" seal run-1)
[[ $sums_b3 == "$(b3 "$work/s3/bucket/staging/run-1/BLAKE3SUMS")" ]] ||
	fail "seal should print the blake3 hash of the BLAKE3SUMS it staged"
[[ $(wc -l <"$work/s3/bucket/staging/run-1/BLAKE3SUMS") -eq 7 ]] ||
	fail "BLAKE3SUMS should list a.bin, link.bin, sub/b.bin, three parts and ASSEMBLE"
[[ $(<"$work/s3/bucket/staging/run-1/ASSEMBLE") == "$(b3 "$work/src/big.bin")  big.bin  3" ]] ||
	fail "ASSEMBLE should hold big.bin's whole blake3 hash and part count"

# a rebuilt file whose first part is unchanged must still restage that part, which names the
# old whole hash
cp "$work/src/big.bin" "$work/rebuilt.bin"
"$stage" put run-5 "$work/rebuilt.bin" big.bin >/dev/null
printf 'x' | dd of="$work/rebuilt.bin" bs=1 seek=9999999 conv=notrunc status=none
"$stage" put run-5 "$work/rebuilt.bin" big.bin >/dev/null
"$stage" seal run-5 >/dev/null || fail "a rebuilt split file should seal"
[[ $(<"$work/s3/bucket/staging/run-5/ASSEMBLE") == "$(b3 "$work/rebuilt.bin")  big.bin  3" ]] ||
	fail "a rebuilt split file should assemble to its new hash"

port=$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
python3 -I -m http.server "$port" --bind 127.0.0.1 --directory "$work/s3/bucket" >/dev/null 2>&1 &
server=$!
for _ in $(seq 50); do curl -fs "http://127.0.0.1:$port/" >/dev/null && break; sleep 0.1; done

openssl genrsa -out "$work/signer.key" 2048 2>/dev/null
openssl rsa -pubout -in "$work/signer.key" -out "$work/signer.pub.pem" 2>/dev/null
export STAGE_DOMAIN=d111111abcdef8.cloudfront.net STAGE_KEY_PAIR_ID=K2JCJMDEHXQW5F
export STAGE_PRIVATE_KEY=$work/signer.key STAGE_ORIGIN=http://127.0.0.1:$port
pull=$here/pull.sh

STAGE_SUMS_BLAKE3=$sums_b3 "$pull" run-1 "$work/out" >/dev/null
check_out() {
	for name in a.bin link.bin sub/b.bin big.bin; do
		cmp -s "$work/src/$name" "$work/out/$name" || fail "$name should arrive byte for byte $1"
	done
}
check_out ""
[[ ! -e $work/out/big.bin.part-0000 ]] || fail "parts should be removed once joined"
STAGE_SUMS_BLAKE3=$sums_b3 "$pull" run-1 "$work/out" >/dev/null || fail "a rerun should succeed"
[[ ! -e $work/out/big.bin.part-0000 ]] || fail "a rerun should not fetch a joined file's parts again"
printf 'stale' >>"$work/out/a.bin"
printf 'x' | dd of="$work/out/big.bin" bs=1 seek=10 conv=notrunc status=none
STAGE_SUMS_BLAKE3=$sums_b3 "$pull" run-1 "$work/out" >/dev/null 2>&1 || fail "a rerun over changed files should succeed"
check_out "after a rerun over changed local files"

! STAGE_SUMS_BLAKE3=$(printf '0%.0s' {1..64}) "$pull" run-1 "$work/wrong-sums" 2>/dev/null ||
	fail "a BLAKE3SUMS other than the sealed one should be refused"
printf 'tampered' >>"$work/s3/bucket/staging/run-1/sub/b.bin"
! "$pull" run-1 "$work/tampered" >/dev/null 2>&1 || fail "a changed object should be refused"
[[ ! -e $work/tampered/sub/b.bin && -f $work/tampered/a.bin ]] ||
	fail "only the changed object should be missing after a refused pull"
! "$pull" run-2 "$work/unsealed" 2>/dev/null || fail "a run without BLAKE3SUMS should be refused"

# an ASSEMBLE naming another whole hash, listed consistently in an unpinned BLAKE3SUMS, still
# fails once the parts are joined
run3=$work/s3/bucket/staging/run-3
cp -r "$work/s3/bucket/staging/run-1" "$run3"
printf '%s  big.bin  3\n' "$(printf '0%.0s' {1..64})" >"$run3/ASSEMBLE"
sed -i "s/^[0-9a-f]\{64\}  ASSEMBLE$/$(b3 "$run3/ASSEMBLE")  ASSEMBLE/" "$run3/BLAKE3SUMS"
cp "$work/src/sub/b.bin" "$run3/sub/b.bin"
"$pull" run-3 "$work/rejoined" >/dev/null 2>"$work/rejoined.err" && fail "a joined file with the wrong hash should be refused"
grep -q "big.bin does not match its blake3 hash once joined" "$work/rejoined.err" ||
	fail "a refused join should say which file: $(<"$work/rejoined.err")"
[[ ! -e $work/rejoined/big.bin ]] || fail "a refused join should leave no file in place"

# a PATH with every tool but b3sum
no_b3sum=
IFS=: read -ra dirs <<<"$PATH"
for dir in "${dirs[@]}"; do
	if [[ -x $dir/b3sum ]]; then
		shadow=$(mktemp -d "$work/no-b3sum.XXXX")
		for tool in "$dir"/*; do [[ ${tool##*/} == b3sum ]] || ln -s "$tool" "$shadow/"; done
		dir=$shadow
	fi
	no_b3sum+=${no_b3sum:+:}$dir
done
PATH=$no_b3sum "$stage" put run-4 "$work/src/a.bin" 2>"$work/no-b3sum.err" && fail "put should refuse to run without b3sum"
grep -q "needs b3sum" "$work/no-b3sum.err" || fail "put without b3sum should say so: $(<"$work/no-b3sum.err")"
[[ ! -e $work/s3/bucket/staging/run-4 ]] || fail "put without b3sum should stage nothing"
PATH=$no_b3sum "$pull" run-1 "$work/no-b3sum" 2>"$work/no-b3sum.err" && fail "pull should refuse to run without b3sum"
grep -q "needs b3sum" "$work/no-b3sum.err" || fail "pull without b3sum should say so: $(<"$work/no-b3sum.err")"
PATH=$no_b3sum "$stage" has run-1 a.bin || fail "has should work without b3sum"

# the signature must verify against the public key over the exact policy it carries
query=$("$pull" sign run-1)
field() { sed -E "s/.*(^|&)$1=([^&]*).*/\\2/" <<<"$query" | tr -- '-_~' '+=/'; }
field Policy | base64 -d >"$work/policy.json"
field Signature | base64 -d >"$work/signature"
openssl dgst -sha256 -verify "$work/signer.pub.pem" -signature "$work/signature" "$work/policy.json" >/dev/null ||
	fail "the signature should verify with the public key"
grep -q '"Resource":"https://d111111abcdef8.cloudfront.net/staging/run-1/\*"' "$work/policy.json" ||
	fail "the policy should cover exactly the run's objects"
[[ $query == *"&Key-Pair-Id=K2JCJMDEHXQW5F&Hash-Algorithm=SHA256" ]] || fail "the query should name the key and SHA256"

echo "staging round trip: ok"
