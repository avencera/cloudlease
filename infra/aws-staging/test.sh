#!/usr/bin/env bash
# Mints a run's credentials with mint.sh against a fake STS, stages the run with stage.sh into
# a fake S3 (an `aws` stand-in over a directory), pulls it with pull.sh from a local HTTP server
# over that directory, and checks the round trip, the BLAKE3 metadata, manifest and ASSEMBLE,
# restaging, reruns, refusals, a missing b3sum and the URL signature. Needs bash, python3,
# openssl, curl and b3sum; touches no AWS account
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

command -v b3sum >/dev/null || fail "needs b3sum: sudo apt-get install b3sum, or cargo install b3sum --locked"
b3() { b3sum --no-names "$1"; }

mkdir -p "$work/bin" "$work/s3/bucket" "$work/meta" "$work/src/sub"

# the subset of AWS CLI v2 the scripts call, over $FAKE_S3/<bucket>/<key> with metadata beside
# it; a call without the minted session token is refused, as S3 would refuse it
cat >"$work/bin/aws" <<'FAKE'
#!/usr/bin/env bash
set -euo pipefail
args=()
policy=
while (($#)); do
	case $1 in
	--policy) policy=$2; shift 2 ;;
	--region | --endpoint-url | --expected-size | --output | --name | --duration-seconds | --query) shift 2 ;;
	--only-show-errors) shift ;;
	*) args+=("$1"); shift ;;
	esac
done
set -- "${args[@]}"
if [[ "$1 $2" == "sts get-federation-token" ]]; then
	printf '%s' "$policy" >"$FAKE_META/session-policy.json"
	printf 'ASIAFAKE\tfake-secret\tfake-token\t2026-12-01T06:00:00Z\n'
	exit 0
fi
[[ ${AWS_SESSION_TOKEN:-} == fake-token ]] || { echo "AccessDenied" >&2; exit 254; }
case "$1 $2" in
"s3 cp")
	src=$3 dest=${4#s3://} metadata=
	[[ ${5:-} == --metadata ]] && metadata=$6
	mkdir -p "$FAKE_S3/$(dirname "$dest")" "$FAKE_META/$(dirname "$dest")"
	if [[ $src == - ]]; then cat >"$FAKE_S3/$dest"; else cp "$src" "$FAKE_S3/$dest"; fi
	tr ',' '\n' <<<"$metadata" >"$FAKE_META/$dest"
	;;
"s3api head-object")
	object=$4/$6
	[[ -f $FAKE_S3/$object ]] || { echo "Not Found" >&2; exit 254; }
	field=$(sed -n 's/.*Metadata\.\"\([^"]*\)\".*/\1/p' <<<"$FAKE_QUERY")
	value=$(sed -n "s/^$field=//p" "$FAKE_META/$object")
	echo "${value:-None}"
	;;
"s3api list-objects-v2")
	[[ -z ${FAKE_FAIL_LIST:-} ]] || { echo "An error occurred (ServiceUnavailable) when calling the ListObjectsV2 operation" >&2; exit 254; }
	keys=$(cd "$FAKE_S3/$4" && find . -type f -path "./$6*" 2>/dev/null | sed 's|^\./||' | LC_ALL=C sort | paste -sd '\t')
	echo "${keys:-None}"
	;;
"s3api delete-object")
	# a machine stopped before it could clear an old shape
	[[ -z ${FAKE_FAIL_DELETE:-} ]] || { echo "fake aws: interrupted" >&2; exit 255; }
	rm -f "$FAKE_S3/$4/$6" "$FAKE_META/$4/$6"
	;;
*) echo "fake aws: unsupported: $*" >&2; exit 2 ;;
esac
FAKE
# head-object's query names the metadata field; the fake reads it from the raw arguments
cat >"$work/bin/aws-wrapper" <<'WRAP'
#!/usr/bin/env bash
query=
prev=
for arg in "$@"; do
	[[ $prev == --query ]] && query=$arg
	prev=$arg
done
FAKE_QUERY=$query exec "$(dirname "$0")/aws-fake" "$@"
WRAP
mv "$work/bin/aws" "$work/bin/aws-fake"
mv "$work/bin/aws-wrapper" "$work/bin/aws"
chmod +x "$work/bin/aws" "$work/bin/aws-fake"
export PATH=$work/bin:$PATH FAKE_S3=$work/s3 FAKE_META=$work/meta

# mint: the session policy reaches one run's prefix, through the endpoint only
export STAGE_BUCKET=bucket STAGE_REGION=us-east-1 STAGE_PREFIX=staging/ STAGE_VPC_ENDPOINT=vpce-0123456789abcdef0
"$here/mint.sh" run-1 "$work/run-1.env" 2>/dev/null
[[ $(stat -c %a "$work/run-1.env") == 600 ]] || fail "the env file should be mode 600"
printf 'old\n' >"$work/loose.env"
chmod 644 "$work/loose.env"
"$here/mint.sh" run-1 "$work/loose.env" 2>/dev/null
[[ $(stat -c %a "$work/loose.env") == 600 ]] || fail "minting over a 644 file should leave it mode 600"
if ! grep -qx 'STAGE_RUN=run-1' "$work/run-1.env" || ! grep -qx 'AWS_SESSION_TOKEN=fake-token' "$work/run-1.env"; then
	fail "the env file should carry the run and its session token"
fi
python3 -I - "$work/meta/session-policy.json" <<'PY' || fail "the session policy should be scoped to the run and the endpoint"
import json, sys
policy = json.load(open(sys.argv[1]))
objects, listing = policy["Statement"]
assert objects["Resource"] == "arn:aws:s3:::bucket/staging/run-1/*", objects
assert "s3:DeleteBucket" not in objects["Action"] and "s3:*" not in objects["Action"], objects
assert objects["Condition"]["StringEquals"]["aws:SourceVpce"] == "vpce-0123456789abcdef0", objects
assert listing["Resource"] == "arn:aws:s3:::bucket", listing
assert listing["Condition"]["StringLike"]["s3:prefix"] == "staging/run-1/*", listing
assert listing["Condition"]["StringEquals"]["aws:SourceVpce"] == "vpce-0123456789abcdef0", listing
PY
! "$here/mint.sh" '../run' "$work/bad.env" 2>/dev/null || fail "mint should refuse a run name with a slash"

set -a
# shellcheck source=/dev/null
. "$work/run-1.env"
set +a
export STAGE_PART_BYTES=1000000

head -c 700 /dev/urandom >"$work/src/a.bin"
head -c 300 /dev/urandom >"$work/src/sub/b.bin"
head -c 2500000 /dev/urandom >"$work/src/big.bin"
head -c 1500000 /dev/urandom >"$work/src/c.bin"
ln -s a.bin "$work/src/link.bin"

stage=$here/stage.sh
staged=$work/s3/bucket/staging/run-1
"$stage" put "$work/src/a.bin" >/dev/null
"$stage" put "$work/src/sub/b.bin" sub/b.bin >/dev/null
"$stage" put "$work/src/big.bin" >/dev/null
[[ -f $staged/big.bin.part-0002 && ! -e $staged/big.bin.part-0003 && ! -e $staged/big.bin ]] ||
	fail "a 2.5 MB file with 1 MB parts should stage as three parts"
[[ $(stat -c %s "$staged/big.bin.part-0001") -eq 1000000 && $(stat -c %s "$staged/big.bin.part-0002") -eq 500000 ]] ||
	fail "each part should hold exactly its range"
# a symlink stages its target's bytes at its target's size, as one object
STAGE_RUN=run-8 "$stage" put "$work/src/link.bin" >/dev/null
cmp -s "$work/src/a.bin" "$work/s3/bucket/staging/run-8/link.bin" || fail "a symlink should stage its target's bytes"
[[ $(<"$work/meta/bucket/staging/run-8/link.bin") == "blake3=$(b3 "$work/src/a.bin")" ]] ||
	fail "a symlink should carry its target's hash"
[[ $("$stage" put "$work/src/a.bin") == "already staged: staging/run-1/a.bin" ]] ||
	fail "staging an unchanged file again should skip it"
"$stage" has sub/b.bin || fail "has should find a staged name"
"$stage" has big.bin || fail "has should find a file staged as parts"
! "$stage" has missing.bin || fail "has should not find an unstaged name"
! "$stage" put "$work/src/a.bin" ../escape 2>/dev/null || fail "a '..' name should be refused"
! "$stage" put "$work/src/a.bin" BLAKE3SUMS 2>/dev/null || fail "the seal's name should be refused"
! AWS_SESSION_TOKEN='' "$stage" put "$work/src/c.bin" 2>/dev/null || fail "a put without the run's credentials should fail"

# restaging: a split file that shrinks drops its extra parts, and one staged whole after being
# split drops all of them
"$stage" put "$work/src/c.bin" >/dev/null
head -c 1500000 /dev/urandom >"$work/src/big.bin"
"$stage" put "$work/src/big.bin" >/dev/null
[[ -f $staged/big.bin.part-0001 && ! -e $staged/big.bin.part-0002 ]] || fail "a shrunk split file should drop its stale part"
head -c 900 /dev/urandom >"$work/src/c.bin"
"$stage" put "$work/src/c.bin" >/dev/null
[[ -f $staged/c.bin && ! -e $staged/c.bin.part-0000 ]] || fail "a file staged whole should drop its old parts"

# a machine stopped mid-restage never leaves a name has accepts and seal then rejects: here a
# three-part file shrinks to two parts, and the machine stops before it clears the third
head -c 2500000 /dev/urandom >"$work/src/shrink.bin"
STAGE_RUN=run-4 "$stage" put "$work/src/shrink.bin" >/dev/null
cp "$work/src/shrink.bin" "$work/shrink-staged.bin"
head -c 1500000 /dev/urandom >"$work/src/shrink.bin"
! STAGE_RUN=run-4 FAKE_FAIL_DELETE=1 "$stage" put "$work/src/shrink.bin" >/dev/null 2>&1 ||
	fail "a restage stopped mid-way should fail"
if STAGE_RUN=run-4 "$stage" has shrink.bin; then
	shrink_b3=$(STAGE_RUN=run-4 "$stage" seal 2>/dev/null) ||
		fail "seal should accept a name that has accepts after an interrupted restage"
else
	fail "an interrupted restage that cleared nothing should leave the old file whole"
fi
head -c 900 /dev/urandom >"$work/src/whole.bin"
STAGE_RUN=run-5 "$stage" put "$work/src/big.bin" whole.bin >/dev/null
! STAGE_RUN=run-5 FAKE_FAIL_DELETE=1 "$stage" put "$work/src/whole.bin" >/dev/null 2>&1 ||
	fail "a restage stopped mid-way should fail"
[[ ! -e $work/s3/bucket/staging/run-5/whole.bin ]] ||
	fail "a file staged whole after being split should go up only once its old parts are gone"
# a listing S3 refuses is not an empty one: the restage stops before it uploads, so the old
# parts stay the only shape, and seal stops rather than seal what it could not see
! STAGE_RUN=run-5 FAKE_FAIL_LIST=1 "$stage" put "$work/src/whole.bin" >/dev/null 2>&1 ||
	fail "a restage whose listing fails should fail"
[[ ! -e $work/s3/bucket/staging/run-5/whole.bin ]] ||
	fail "a restage whose listing fails should upload nothing"
! STAGE_RUN=run-5 FAKE_FAIL_LIST=1 "$stage" seal >/dev/null 2>&1 ||
	fail "a seal whose listing fails should fail"

# names pull.sh could never land are refused when staged or sealed: anything under its .pull,
# and a name that is also another's directory
! STAGE_RUN=run-9 "$stage" put "$work/src/a.bin" .pull/a.bin >/dev/null 2>&1 ||
	fail "a name under .pull should be refused"
! STAGE_RUN=run-9 "$stage" put "$work/src/a.bin" .pull >/dev/null 2>&1 ||
	fail "the name .pull should be refused"
# (split, since the fake S3 is a directory that cannot hold both nest and nest/a.bin)
STAGE_RUN=run-9 "$stage" put "$work/src/big.bin" nest >/dev/null
STAGE_RUN=run-9 "$stage" put "$work/src/a.bin" nest/a.bin >/dev/null
! STAGE_RUN=run-9 "$stage" seal >/dev/null 2>"$work/nest.err" ||
	fail "a seal with a name that is also a directory should fail"
grep -q "nest is both a file and a directory of nest/a.bin" "$work/nest.err" ||
	fail "a refused seal should name the clash: $(<"$work/nest.err")"
[[ ! -e $work/s3/bucket/staging/run-9/BLAKE3SUMS ]] || fail "a refused seal should seal nothing"

[[ $(<"$work/meta/bucket/staging/run-1/a.bin") == "blake3=$(b3 "$work/src/a.bin")" ]] ||
	fail "a staged file should carry its blake3 hash"
[[ $(<"$work/meta/bucket/staging/run-1/big.bin.part-0001") == "blake3=$(dd if="$work/src/big.bin" bs=1000000 skip=1 count=1 status=none | b3 -)
whole-blake3=$(b3 "$work/src/big.bin")
whole-parts=2" ]] || fail "a part should carry its own hash, its file's and the part count"

sums_b3=$("$stage" seal)
[[ $sums_b3 == "$(b3 "$staged/BLAKE3SUMS")" ]] ||
	fail "seal should print the blake3 hash of the BLAKE3SUMS it staged"
[[ $(wc -l <"$staged/BLAKE3SUMS") -eq 6 ]] ||
	fail "BLAKE3SUMS should list a.bin, sub/b.bin, c.bin, two parts and ASSEMBLE"
[[ $(<"$staged/ASSEMBLE") == "$(b3 "$work/src/big.bin")  big.bin  2" ]] ||
	fail "ASSEMBLE should hold big.bin's whole blake3 hash and part count"
[[ $(<"$staged/BLAKE3SUMS") == "$(LC_ALL=C sort -k 2 "$staged/BLAKE3SUMS")" ]] ||
	fail "BLAKE3SUMS should be sorted by name"

port=$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
python3 -I -m http.server "$port" --bind 127.0.0.1 --directory "$work/s3/bucket" >/dev/null 2>&1 &
server=$!
for _ in $(seq 50); do curl -fs "http://127.0.0.1:$port/" >/dev/null && break; sleep 0.1; done

openssl genrsa -out "$work/signer.key" 2048 2>/dev/null
openssl rsa -pubout -in "$work/signer.key" -out "$work/signer.pub.pem" 2>/dev/null
export STAGE_DOMAIN=d111111abcdef8.cloudfront.net STAGE_KEY_PAIR_ID=K2JCJMDEHXQW5F
export STAGE_PRIVATE_KEY=$work/signer.key STAGE_ORIGIN=http://127.0.0.1:$port
pull=$here/pull.sh
out=$work/out

same() {
	for name in a.bin sub/b.bin big.bin c.bin; do
		cmp -s "$work/src/$name" "$out/$name" || fail "$name should arrive byte for byte ($1)"
	done
}

# a b3sum that records its arguments, to check that pull never maps a file
real_b3sum=$(command -v b3sum)
mkdir -p "$work/b3log-bin"
cat >"$work/b3log-bin/b3sum" <<B3LOG
#!/usr/bin/env bash
printf '%s\n' "\$*" >>"$work/b3sum.args"
exec "$real_b3sum" "\$@"
B3LOG
chmod +x "$work/b3log-bin/b3sum"
PATH=$work/b3log-bin:$PATH STAGE_SUMS_BLAKE3=$sums_b3 "$pull" run-1 "$out" >/dev/null
same "first pull"
[[ -s $work/b3sum.args ]] || fail "pull should hash with b3sum"
! grep -v -- '--no-mmap' "$work/b3sum.args" >/dev/null ||
	fail "pull should stream every hash so parallel jobs never map multi-GiB files: $(grep -v -- --no-mmap "$work/b3sum.args")"
[[ ! -e $out/big.bin.part-0000 && ! -e $out/ASSEMBLE && ! -e $out/BLAKE3SUMS ]] ||
	fail "only the run's files should be left in the output"

# reruns check what is already there: a damaged file and a damaged joined file come back
printf 'x' >>"$out/a.bin"
printf 'x' >>"$out/big.bin"
STAGE_SUMS_BLAKE3=$sums_b3 "$pull" run-1 "$out" >/dev/null 2>&1 || fail "a rerun should repair damaged files"
same "rerun over damaged files"
[[ ! -e $out/big.bin.part-0000 ]] || fail "a rerun should remove the parts it joined"

# a symlink inside the output is never followed: the file it leads to stays as it was
mkdir -p "$work/linked" "$work/outside"
printf 'keep' >"$work/outside/b.bin"
ln -s "$work/outside" "$work/linked/sub"
! STAGE_SUMS_BLAKE3=$sums_b3 "$pull" run-1 "$work/linked" >/dev/null 2>&1 ||
	fail "a pull through a symlinked directory should fail"
[[ $(cat "$work/outside/b.bin") == keep ]] || fail "a pull should never touch a file outside its output"

# a symlink planted at a state file under .pull is never written through
for planted in BLAKE3SUMS.partial join.partial; do
	mkdir -p "$work/planted-$planted/.pull"
	printf 'keep' >"$work/outside/$planted"
	ln -s "$work/outside/$planted" "$work/planted-$planted/.pull/$planted"
	! STAGE_SUMS_BLAKE3=$shrink_b3 "$pull" run-4 "$work/planted-$planted" >/dev/null 2>&1 ||
		fail "a pull with a symlinked .pull/$planted should fail"
	[[ $(cat "$work/outside/$planted") == keep ]] || fail "a pull should never write through .pull/$planted"
done

# a destination that cannot be replaced fails the pull rather than going missing
mkdir -p "$work/blocked/a.bin/inside"
! STAGE_SUMS_BLAKE3=$sums_b3 "$pull" run-1 "$work/blocked" >/dev/null 2>&1 ||
	fail "a pull whose file cannot land should fail"

# a run whose only file is split pulls again with nothing left to fetch
STAGE_SUMS_BLAKE3=$shrink_b3 "$pull" run-4 "$work/only-split" >/dev/null
cmp -s "$work/shrink-staged.bin" "$work/only-split/shrink.bin" || fail "the split file should arrive whole"
STAGE_SUMS_BLAKE3=$shrink_b3 "$pull" run-4 "$work/only-split" >/dev/null ||
	fail "a second pull of an already joined run should succeed"

! STAGE_SUMS_BLAKE3=$(printf '0%.0s' {1..64}) "$pull" run-1 "$work/wrong-sums" 2>/dev/null ||
	fail "a BLAKE3SUMS other than the sealed one should be refused"
! "$pull" run-2 "$work/unsealed" 2>/dev/null || fail "a run without BLAKE3SUMS should be refused"

# an ASSEMBLE naming another whole hash, listed consistently in an unpinned BLAKE3SUMS, still
# fails once the parts are joined
rejoin=$work/s3/bucket/staging/run-6
cp -r "$staged" "$rejoin"
printf '%s  big.bin  2\n' "$(printf '0%.0s' {1..64})" >"$rejoin/ASSEMBLE"
sed -i "s/^[0-9a-f]\{64\}  ASSEMBLE$/$(b3 "$rejoin/ASSEMBLE")  ASSEMBLE/" "$rejoin/BLAKE3SUMS"
"$pull" run-6 "$work/rejoined" >/dev/null 2>"$work/rejoined.err" && fail "a joined file with the wrong hash should be refused"
grep -q "big.bin does not match its blake3 hash once joined" "$work/rejoined.err" ||
	fail "a refused join should say which file: $(<"$work/rejoined.err")"
[[ ! -e $work/rejoined/big.bin ]] || fail "a refused join should leave no file in place"

# a name that is also another's directory is refused before anything lands
nested=$work/s3/bucket/staging/run-3
mkdir -p "$nested/x"
printf 'file' >"$nested/x"/y
printf 'other' >"$work/x-file"
{
	printf '%s  x\n' "$(b3 "$work/x-file")"
	printf '%s  x/y\n' "$(b3 "$nested/x/y")"
} >"$nested/BLAKE3SUMS"
! "$pull" run-3 "$work/nested" 2>/dev/null || fail "a name that is also a directory should be refused"
[[ ! -e $work/nested/x ]] || fail "nothing should land when names collide"

printf 'tampered' >>"$staged/sub/b.bin"
! "$pull" run-1 "$work/tampered" >/dev/null 2>&1 || fail "a changed object should be refused"
[[ ! -e $work/tampered/sub/b.bin && -f $work/tampered/a.bin ]] ||
	fail "only the changed object should be missing after a refused pull"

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
PATH=$no_b3sum STAGE_RUN=run-7 "$stage" put "$work/src/a.bin" 2>"$work/no-b3sum.err" && fail "put should refuse to run without b3sum"
grep -q "needs b3sum" "$work/no-b3sum.err" || fail "put without b3sum should say so: $(<"$work/no-b3sum.err")"
[[ ! -e $work/s3/bucket/staging/run-7 ]] || fail "put without b3sum should stage nothing"
PATH=$no_b3sum "$stage" seal 2>"$work/no-b3sum.err" && fail "seal should refuse to run without b3sum"
grep -q "needs b3sum" "$work/no-b3sum.err" || fail "seal without b3sum should say so: $(<"$work/no-b3sum.err")"
PATH=$no_b3sum "$pull" run-1 "$work/no-b3sum" 2>"$work/no-b3sum.err" && fail "pull should refuse to run without b3sum"
grep -q "needs b3sum" "$work/no-b3sum.err" || fail "pull without b3sum should say so: $(<"$work/no-b3sum.err")"
PATH=$no_b3sum "$stage" has a.bin || fail "has should work without b3sum"
PATH=$no_b3sum "$pull" sign run-1 >/dev/null || fail "sign should work without b3sum"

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
