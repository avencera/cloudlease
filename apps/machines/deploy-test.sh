#!/usr/bin/env bash
# Runs deploy.sh against a fake Wrangler: it refuses every file that would shadow
# wrangler.jsonc and every variable that would redirect the deploy, deploys with that file
# named explicitly, and fails when the version Cloudflare serves does not carry the file's
# vars. Needs bash and node; touches no Cloudflare account
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
deploy=$here/deploy.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

fail() {
	echo "FAIL: $*" >&2
	exit 1
}

# answers deploy with a version ID and `versions view` with $FAKE_VERSION, logging each call
cat >"$work/wrangler" <<'FAKE'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$FAKE_LOG"
case $1 in
deploy) echo "Uploaded cloudlease-machines"; echo "Current Version ID: 3bba3163-0000-4000-8000-000000000001" ;;
versions) cat "$FAKE_VERSION" ;;
*) echo "fake wrangler: unsupported: $*" >&2; exit 2 ;;
esac
FAKE
chmod +x "$work/wrangler"
export WRANGLER=$work/wrangler FAKE_LOG=$work/calls FAKE_VERSION=$work/version.json

dir=$work/deploy
mkdir -p "$dir"
cat >"$dir/wrangler.jsonc" <<'JSONC'
{
  // the machines Worker
  "name": "cloudlease-machines",
  "compatibility_date": "2026-08-06",
  "vars": {
    "CLOUDLEASE_TAG_PREFIX": "clm", /* a block comment */
    "HOURLY_SPEND_CAP_CENTS": "550",
    "MACHINES_CONFIG": { "api_base": "https://machines.test", "max_run_hours": 3, "note": "// not a comment, }", },
  },
}
JSONC
version() {
	cat >"$FAKE_VERSION" <<JSON
{
  "id": "3bba3163-0000-4000-8000-000000000001",
  "resources": {
    "script_runtime": { "compatibility_date": "2026-08-06" },
    "bindings": [
      { "type": "plain_text", "name": "CLOUDLEASE_TAG_PREFIX", "text": "clm" },
      { "type": "plain_text", "name": "HOURLY_SPEND_CAP_CENTS", "text": "$1" },
      { "type": "secret_text", "name": "CLIENT_TOKENS" },
      { "type": "json", "name": "MACHINES_CONFIG", "json": { "note": "// not a comment, }", "max_run_hours": $2, "api_base": "https://machines.test" } }
    ]
  }
}
JSON
}

# the deployed version matches, whatever its key order and secrets
version 550 3
"$deploy" deploy "$dir" >/dev/null 2>"$work/err" || fail "a matching deploy should pass: $(<"$work/err")"
grep -qx "deploy --config $dir/wrangler.jsonc" "$work/calls" || fail "deploy should name wrangler.jsonc: $(<"$work/calls")"
grep -q "versions view 3bba3163-0000-4000-8000-000000000001 --name cloudlease-machines --json" "$work/calls" ||
	fail "deploy should read back the version it made: $(<"$work/calls")"

# a version message and tag reach wrangler; nothing else does
: >"$work/calls"
"$deploy" deploy "$dir" --message "afv rollout" --tag=r6 >/dev/null 2>"$work/err" || fail "a message and tag should pass: $(<"$work/err")"
grep -qx "deploy --config $dir/wrangler.jsonc --message afv rollout --tag=r6" "$work/calls" ||
	fail "deploy should pass the message and tag on: $(<"$work/calls")"
for args in "--name other" "--config=$dir/other.jsonc" "-c other.jsonc" "--env staging" "-e staging" \
	"--cwd /tmp" "--script build/index.js" "build/index.js" "--var MACHINES_CONFIG:{}" "--keep-vars" "--message"; do
	: >"$work/calls"
	# shellcheck disable=SC2086 # each case is several words
	"$deploy" deploy "$dir" $args >/dev/null 2>"$work/err" && fail "deploy should refuse '$args'"
	grep -q "deploy.sh:" "$work/err" || fail "the refusal of '$args' should say why: $(<"$work/err")"
	[[ ! -s $work/calls ]] || fail "nothing should reach wrangler with '$args': $(<"$work/calls")"
done

# a shell variable that picks another environment or Worker name is refused before anything runs
for override in CLOUDFLARE_ENV=staging WRANGLER_CI_OVERRIDE_NAME=cloudlease-machines-staging; do
	: >"$work/calls"
	env "$override" "$deploy" deploy "$dir" >/dev/null 2>"$work/err" && fail "deploy should refuse $override"
	grep -q "${override%%=*} is set" "$work/err" || fail "the refusal of $override should name it: $(<"$work/err")"
	[[ ! -s $work/calls ]] || fail "nothing should reach wrangler with $override: $(<"$work/calls")"
done

# so is one set only in a dotenv file Wrangler would load from the working directory
for dotenv in .env .env.local; do
	: >"$work/calls"
	mkdir -p "$work/cwd"
	echo 'export WRANGLER_CI_OVERRIDE_NAME=cloudlease-machines-staging' >"$work/cwd/$dotenv"
	(cd "$work/cwd" && "$deploy" deploy "$dir") >/dev/null 2>"$work/err" && fail "deploy should refuse an override in $dotenv"
	grep -q "$dotenv sets WRANGLER_CI_OVERRIDE_NAME" "$work/err" || fail "the refusal should name $dotenv: $(<"$work/err")"
	[[ ! -s $work/calls ]] || fail "nothing should reach wrangler with an override in $dotenv: $(<"$work/calls")"
	rm "$work/cwd/$dotenv"
done
echo 'CLOUDFLARE_API_TOKEN=unrelated' >"$work/cwd/.env"
(cd "$work/cwd" && "$deploy" check "$dir") >/dev/null || fail "a .env without overrides should pass"
rm "$work/cwd/.env"

# a stale config is caught once live, as the shadowed deploys of 2026-12-01 shipped 2 hours
version 550 2
"$deploy" deploy "$dir" >/dev/null 2>"$work/err" && fail "a deployed config that differs should fail"
grep -q "MACHINES_CONFIG differs" "$work/err" || fail "the failure should name the var: $(<"$work/err")"
grep -q "rollback" "$work/err" || fail "the failure should say how to roll back: $(<"$work/err")"
version 96 3
"$deploy" verify "$dir" 3bba3163-0000-4000-8000-000000000001 2>"$work/err" && fail "verify should catch a changed cap"
grep -q "HOURLY_SPEND_CAP_CENTS differs" "$work/err" || fail "verify should name the var: $(<"$work/err")"

# every file Wrangler would read instead of wrangler.jsonc is refused before anything runs
for shadow in wrangler.json wrangler.toml .wrangler/deploy/config.json; do
	: >"$work/calls"
	mkdir -p "$(dirname "$dir/$shadow")"
	echo '{}' >"$dir/$shadow"
	"$deploy" deploy "$dir" >/dev/null 2>"$work/err" && fail "a $shadow beside wrangler.jsonc should be refused"
	grep -q "$shadow would replace wrangler.jsonc" "$work/err" || fail "the refusal should name $shadow: $(<"$work/err")"
	[[ ! -s $work/calls ]] || fail "nothing should reach wrangler with $shadow present: $(<"$work/calls")"
	"$deploy" check "$dir" 2>/dev/null && fail "check should refuse $shadow too"
	rm -f "$dir/$shadow"
done
"$deploy" check "$dir" >/dev/null || fail "check should pass once the shadows are gone"

# a config that does not parse never deploys
printf '{ "name": "cloudlease-machines", "vars": { ' >"$dir/wrangler.jsonc"
: >"$work/calls"
"$deploy" deploy "$dir" >/dev/null 2>&1 && fail "a config that does not parse should be refused"
[[ ! -s $work/calls ]] || fail "nothing should reach wrangler with a broken config"

echo "machines deploy guard: ok"
