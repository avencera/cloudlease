#!/usr/bin/env bash
# Deploys the machines Worker from a deploy directory holding its wrangler.jsonc and build/,
# and checks that the version Cloudflare now serves carries that file's vars.
#
#   deploy.sh check <dir>             refuse a directory Wrangler would read another config from
#   deploy.sh deploy <dir> [--message <text>] [--tag <tag>]
#                                     check, deploy with that wrangler.jsonc, then verify
#   deploy.sh verify <dir> <version>  compare a deployed version's vars with the wrangler.jsonc
#
# Wrangler looks for wrangler.json before wrangler.jsonc, and follows a redirect in
# .wrangler/deploy/config.json, so a stray file silently replaces the config: on 2026-12-01
# `npx json5 -c wrangler.jsonc` wrote a wrangler.json beside it and three deploys shipped a
# stale config. This script passes the config with --config, which Wrangler reads as given,
# and refuses a directory holding any file that could shadow it for a bare `wrangler`
# command, such as `wrangler secret put` or `wrangler rollback`, and a shell that sets
# CLOUDFLARE_ENV or WRANGLER_CI_OVERRIDE_NAME, which redirect a deploy to another Worker, or
# whose .env or .env.local sets one, since Wrangler loads both from its working directory. It passes Wrangler only the
# version's message and tag, since most other deploy flags (--name, --env, --var,
# --keep-vars, --compatibility-date, a script path) change what is deployed or where.
#
# Environment: WRANGLER, the Wrangler command (default `npx wrangler`). Needs bash and node.
set -euo pipefail

die() {
	echo "deploy.sh: $*" >&2
	exit 1
}

read -ra wrangler <<<"${WRANGLER:-npx wrangler}"

# every file Wrangler 4 reads in place of, or before, wrangler.jsonc
readonly shadows=(wrangler.json wrangler.toml .wrangler/deploy/config.json)

# every variable Wrangler 4 reads to pick another environment or Worker name than the config's
readonly overrides=(CLOUDFLARE_ENV WRANGLER_CI_OVERRIDE_NAME)

# the dotenv files Wrangler 4 loads from its working directory into its own environment
readonly dotenvs=(.env .env.local)

check() {
	local dir=$1 shadow override dotenv
	for override in "${overrides[@]}"; do
		[[ -z ${!override:-} ]] || die "$override is set, so wrangler would deploy another environment or Worker than $dir/wrangler.jsonc names; unset it"
		for dotenv in "${dotenvs[@]}"; do
			if [[ -f $dotenv ]] && grep -Eq "^[[:space:]]*(export[[:space:]]+)?${override}[[:space:]]*=" "$dotenv"; then
				die "$PWD/$dotenv sets $override, which wrangler loads from there; remove it or run from another directory"
			fi
		done
	done
	[[ -f $dir/wrangler.jsonc ]] || die "$dir has no wrangler.jsonc"
	for shadow in "${shadows[@]}"; do
		if [[ -e $dir/$shadow ]]; then
			die "$dir/$shadow would replace wrangler.jsonc for any wrangler command run there; move it out of $dir (json5 -c writes a wrangler.json)"
		fi
	done
	vars "$dir" >/dev/null
}

# prints the config's name, compatibility date and vars as one JSON object, refusing a
# config that does not parse or names no vars
vars() {
	node - "$1/wrangler.jsonc" <<'NODE'
const fs = require("node:fs");
const path = process.argv[2];
const text = fs.readFileSync(path, "utf8");
// drops // and /* */ comments and trailing commas outside strings, all JSONC adds to JSON
let out = "", inString = false;
for (let i = 0; i < text.length; i++) {
  const c = text[i], next = text[i + 1];
  if (inString) {
    out += c;
    if (c === "\\") out += text[++i] ?? "";
    else if (c === '"') inString = false;
  } else if (c === '"') {
    inString = true;
    out += c;
  } else if (c === "/" && next === "/") {
    while (i < text.length && text[i] !== "\n") i++;
    out += "\n";
  } else if (c === "/" && next === "*") {
    i += 2;
    while (i < text.length && !(text[i - 1] === "*" && text[i] === "/")) i++;
  } else {
    out += c;
  }
}
let json = "";
inString = false;
for (let i = 0; i < out.length; i++) {
  const c = out[i];
  if (inString) {
    json += c;
    if (c === "\\") json += out[++i] ?? "";
    else if (c === '"') inString = false;
  } else if (c === '"') {
    inString = true;
    json += c;
  } else if (c !== "," || !/^\s*[}\]]/.test(out.slice(i + 1))) {
    json += c;
  }
}
let config;
try {
  config = JSON.parse(json);
} catch (error) {
  console.error(`deploy.sh: ${path} does not parse: ${error.message}`);
  process.exit(1);
}
if (typeof config.name !== "string" || !config.vars || typeof config.vars !== "object") {
  console.error(`deploy.sh: ${path} names no Worker or no vars`);
  process.exit(1);
}
console.log(JSON.stringify({ name: config.name, compatibility_date: config.compatibility_date, vars: config.vars }));
NODE
}

# compares the vars of a deployed version, as `wrangler versions view --json` prints it,
# with the config's; key order inside a JSON var does not count
compare() {
	node - "$1" "$2" <<'NODE'
const [intended, deployed] = process.argv.slice(2).map((text) => JSON.parse(text));
const canonical = (value) =>
  value && typeof value === "object" && !Array.isArray(value)
    ? `{${Object.keys(value).sort().map((key) => `${JSON.stringify(key)}:${canonical(value[key])}`).join(",")}}`
    : Array.isArray(value)
      ? `[${value.map(canonical).join(",")}]`
      : JSON.stringify(value);
const live = {};
for (const binding of deployed.resources?.bindings ?? []) {
  if (binding.type === "plain_text") live[binding.name] = binding.text;
  if (binding.type === "json") live[binding.name] = binding.json;
}
const problems = [];
for (const [name, value] of Object.entries(intended.vars)) {
  if (!(name in live)) problems.push(`${name} is missing`);
  else if (canonical(live[name]) !== canonical(value)) problems.push(`${name} differs`);
}
for (const name of Object.keys(live)) {
  if (!(name in intended.vars)) problems.push(`${name} is deployed but not in the config`);
}
const date = deployed.resources?.script_runtime?.compatibility_date;
if (intended.compatibility_date && date !== intended.compatibility_date) {
  problems.push(`compatibility_date is ${date}, not ${intended.compatibility_date}`);
}
if (problems.length > 0) {
  console.error(`deploy.sh: version ${deployed.id} does not match the config: ${problems.join("; ")}`);
  process.exit(1);
}
console.log(`deploy.sh: version ${deployed.id} carries the config's ${Object.keys(intended.vars).length} vars`);
NODE
}

verify() {
	local dir=$1 version=$2 intended name deployed
	intended=$(vars "$dir")
	name=$(node -e 'console.log(JSON.parse(process.argv[1]).name)' "$intended")
	deployed=$("${wrangler[@]}" versions view "$version" --name "$name" --json --config "$dir/wrangler.jsonc")
	compare "$intended" "$deployed"
}

# refuses every deploy argument but a version message and tag, so nothing on the command line
# can pick another Worker, environment or config, or change the vars verify compares
deploy_args() {
	while (($# > 0)); do
		case $1 in
		--message=* | --tag=*) shift ;;
		--message | --tag) (($# >= 2)) || die "$1 needs a value"; shift 2 ;;
		*) die "deploy passes wrangler only --message and --tag, not '$1'; set everything else in wrangler.jsonc" ;;
		esac
	done
}

deploy() {
	local dir=$1 output version
	shift
	deploy_args "$@"
	check "$dir"
	output=$("${wrangler[@]}" deploy --config "$dir/wrangler.jsonc" "$@" 2>&1 | tee /dev/stderr) ||
		die "wrangler deploy failed"
	version=$(sed -n 's/.*Current Version ID: \([0-9a-f-]\{36\}\).*/\1/p' <<<"$output" | tail -n 1)
	[[ -n $version ]] || die "wrangler deploy printed no version ID; check the deployed vars with 'deploy.sh verify $dir <version>'"
	verify "$dir" "$version" ||
		die "version $version is live but does not carry $dir/wrangler.jsonc; roll back with '${wrangler[*]} rollback <previous version> --config $dir/wrangler.jsonc'"
}

command -v node >/dev/null || die "needs node"
case ${1:-} in
check) (($# == 2)) || die "usage: deploy.sh check <dir>"; check "$2"; echo "deploy.sh: $2/wrangler.jsonc is the only config there" ;;
deploy) (($# >= 2)) || die "usage: deploy.sh deploy <dir> [--message <text>] [--tag <tag>]"; deploy "${@:2}" ;;
verify) (($# == 3)) || die "usage: deploy.sh verify <dir> <version>"; check "$2"; verify "$2" "$3" ;;
*) die "usage: deploy.sh check <dir> | deploy <dir> [--message <text>] [--tag <tag>] | verify <dir> <version>" ;;
esac
