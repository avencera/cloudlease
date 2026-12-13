#!/bin/sh
set +x
set -eu
lease=/etc/cloudlease/lease.json
field() { sed -n "s/.*\"$1\":\"\\([^\"]*\\)\".*/\\1/p" "$lease"; }
id=$(field lease_id)
token=$(field token)
base=$(field api_base)
url=$base/v1/leases/$id
post() {
    curl -fsS -m 15 -X POST -H "Authorization: Bearer $token" \
        -H 'Content-Type: application/json' -d "$2" "$url/$1" >/dev/null
}
release_lease() {
    if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || :; fi
    for i in 1 2 3 4 5; do
        post release '{"reason":"done"}' && return
        sleep 2
    done
}
pid=
trap release_lease EXIT
runner_pid=
stop() {
    if [ -n "$runner_pid" ]; then kill -TERM "$runner_pid" 2>/dev/null || :; fi
    exit 1
}
trap stop HUP INT TERM
ttl=$(sed -n 's/.*"heartbeat_ttl_secs":\([0-9]*\).*/\1/p' "$lease")
[ -n "$ttl" ] || ttl=180
interval=$((ttl/6))
[ "$interval" -ge 10 ] || interval=10
(while sleep "$interval"; do post renew '{}' || :; done) &
pid=$!

jit=/etc/cloudlease/github-jit.b64
JIT_CONFIG=$(cat "$jit")
rm -f "$jit"
test -n "$JIT_CONFIG"
id runner >/dev/null 2>&1 || useradd -m -s /bin/bash runner
sudoers=/etc/sudoers.d/cloudlease-runner
echo 'runner ALL=(ALL) NOPASSWD: ALL' >"$sudoers"
chmod 0440 "$sudoers"
case $(uname -m) in
    x86_64) arch=x64; sha=$2 ;;
    aarch64|arm64) arch=arm64; sha=$3 ;;
    *) exit 1 ;;
esac
test -n "$sha"
mkdir -p /opt/actions-runner
cd /opt/actions-runner
file=actions-runner-linux-$arch-$1.tar.gz
curl --proto '=https' --tlsv1.2 -fsSL --retry 5 -o "$file" \
    "https://github.com/actions/runner/releases/download/v$1/$file"
printf '%s  %s\n' "$sha" "$file" | sha256sum -c -
tar xzf "$file"
rm -f "$file"
for i in 1 2 3 4 5; do
    ./bin/installdependencies.sh && break
    [ "$i" -lt 5 ] || exit 1
    sleep 10
done
if [ -d /scratch ]; then
    install -d -o runner -g runner /scratch/actions-work
    ln -s /scratch/actions-work _work
else
    mkdir -p _work
fi
chown -R runner:runner .
runuser -u runner -- ./run.sh --jitconfig "$JIT_CONFIG" &
runner_pid=$!
wait "$runner_pid"
