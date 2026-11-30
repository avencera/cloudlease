#!/usr/bin/env bash
# Stages a run with stage.sh into a fake S3 (an `aws` stand-in over a directory), pulls it with
# pull.sh from a local HTTP server over that directory, and checks the files, the split and
# join, the rerun paths, the refusal of tampered objects and the URL signature. Needs bash,
# python3, openssl and curl; touches no AWS account
set -euo pipefail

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
export STAGE_BUCKET=bucket STAGE_PART_BYTES=1000

head -c 700 /dev/urandom >"$work/src/a.bin"
head -c 300 /dev/urandom >"$work/src/sub/b.bin"
head -c 2500 /dev/urandom >"$work/src/big.bin"

stage=$here/stage.sh
"$stage" put run-1 "$work/src/a.bin" >/dev/null
"$stage" put run-1 "$work/src/sub/b.bin" sub/b.bin >/dev/null
"$stage" put run-1 "$work/src/big.bin" >/dev/null
[[ -f $work/s3/bucket/staging/run-1/big.bin.part-0002 && ! -e $work/s3/bucket/staging/run-1/big.bin.part-0003 ]] ||
	fail "a 2500 byte file with 1000 byte parts should stage as three parts"
[[ $("$stage" put run-1 "$work/src/a.bin") == "already staged: staging/run-1/a.bin" ]] ||
	fail "staging an unchanged file again should skip it"
"$stage" has run-1 sub/b.bin || fail "has should find a staged name"
! "$stage" has run-1 missing.bin || fail "has should not find an unstaged name"
! "$stage" put run-1 "$work/src/a.bin" ../escape 2>/dev/null || fail "a '..' name should be refused"
! "$stage" put run-1 "$work/src/a.bin" SHA256SUMS 2>/dev/null || fail "the seal's name should be refused"

sums_sha=$("$stage" seal run-1)
[[ $sums_sha == "$(sha256sum "$work/s3/bucket/staging/run-1/SHA256SUMS" | cut -d ' ' -f 1)" ]] ||
	fail "seal should print the sha256 of the SHA256SUMS it staged"
[[ $(wc -l <"$work/s3/bucket/staging/run-1/SHA256SUMS") -eq 6 ]] ||
	fail "SHA256SUMS should list a.bin, sub/b.bin, three parts and ASSEMBLE"

port=$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
python3 -I -m http.server "$port" --bind 127.0.0.1 --directory "$work/s3/bucket" >/dev/null 2>&1 &
server=$!
for _ in $(seq 50); do curl -fs "http://127.0.0.1:$port/" >/dev/null && break; sleep 0.1; done

openssl genrsa -out "$work/signer.key" 2048 2>/dev/null
openssl rsa -pubout -in "$work/signer.key" -out "$work/signer.pub.pem" 2>/dev/null
export STAGE_DOMAIN=d111111abcdef8.cloudfront.net STAGE_KEY_PAIR_ID=K2JCJMDEHXQW5F
export STAGE_PRIVATE_KEY=$work/signer.key STAGE_ORIGIN=http://127.0.0.1:$port
pull=$here/pull.sh

STAGE_SUMS_SHA256=$sums_sha "$pull" run-1 "$work/out" >/dev/null
for name in a.bin sub/b.bin big.bin; do
	cmp -s "$work/src/$name" "$work/out/$name" || fail "$name should arrive byte for byte"
done
[[ ! -e $work/out/big.bin.part-0000 ]] || fail "parts should be removed once joined"
STAGE_SUMS_SHA256=$sums_sha "$pull" run-1 "$work/out" >/dev/null || fail "a rerun should succeed"
[[ ! -e $work/out/big.bin.part-0000 ]] || fail "a rerun should not fetch a joined file's parts again"

! STAGE_SUMS_SHA256=$(printf '0%.0s' {1..64}) "$pull" run-1 "$work/wrong-sums" 2>/dev/null ||
	fail "a SHA256SUMS other than the sealed one should be refused"
printf 'tampered' >>"$work/s3/bucket/staging/run-1/sub/b.bin"
! "$pull" run-1 "$work/tampered" >/dev/null 2>&1 || fail "a changed object should be refused"
[[ ! -e $work/tampered/sub/b.bin && -f $work/tampered/a.bin ]] ||
	fail "only the changed object should be missing after a refused pull"
! "$pull" run-2 "$work/unsealed" 2>/dev/null || fail "a run without SHA256SUMS should be refused"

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
