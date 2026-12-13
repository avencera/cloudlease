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
watchdog=
release_lease() {
  if [ -n "$watchdog" ]; then kill "$watchdog" 2>/dev/null || :; fi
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
guard=cloudlease-job-guard.sh
{
  echo '#!/bin/sh'
  printf "/usr/bin/python3 -I - '%s' <<'PY'\n" "$4"
  cat <<'HOOK'
import base64,fnmatch,json,os,sys
repos,actors,label,events,refs=json.loads(base64.b64decode(sys.argv[1]))
e=os.environ
repo=e['GITHUB_REPOSITORY'].lower()
event=e['GITHUB_EVENT_NAME']
def require(ok):
    if not ok: sys.exit('Cloudlease rejected job by runner policy')
require(repo in repos and event in events and event!='pull_request_target')
if event=='push': require(any(fnmatch.fnmatchcase(e.get('GITHUB_REF',''),r) for r in refs))
for key in ('GITHUB_ACTOR','GITHUB_TRIGGERING_ACTOR'):
    require(e[key].lower() in actors)
if event=='pull_request':
    with open(e['GITHUB_EVENT_PATH']) as f: pr=json.load(f)['pull_request']
    require(pr['head']['repo']['full_name'].lower()==repo)
    require(pr['user']['login'].lower() in actors)
    require(not label or any(x['name'].lower()==label.lower() for x in pr['labels']))
open('/tmp/cloudlease-job-started','w').close()
PY
status=$?
if [ "$status" -ne 0 ]; then
  /usr/bin/pkill -KILL -u runner -x 'Runner.Listener|Runner.Worker' || :
  exit "$status"
fi
HOOK
} >"$guard"
chmod 0755 "$guard"
echo "ACTIONS_RUNNER_HOOK_JOB_STARTED=$PWD/$guard" >>.env
rm -f /tmp/cloudlease-job-started
runuser -u runner -- ./run.sh --jitconfig "$JIT_CONFIG" &
runner_pid=$!
(
  sleep "${CLOUDLEASE_IDLE_TIMEOUT_SECS:-600}" &
  timer=$!
  trap 'kill "$timer" 2>/dev/null || :; exit' TERM
  wait "$timer"
  [ -f /tmp/cloudlease-job-started ] || kill -TERM "$runner_pid" 2>/dev/null || :
) &
watchdog=$!
wait "$runner_pid"
