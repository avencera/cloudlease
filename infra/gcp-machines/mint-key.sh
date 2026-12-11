#!/usr/bin/env bash
# Account-, project-, and billing-guarded helper to mint a JSON key for the cloudlease machines
# Worker service account outside Terraform state.
#
# Runs the same single-account/project/billing guard as tf.sh (including refusing persistent
# gcloud auth overrides), creates the key under umask 077, validates project_id and client_email
# inside the generated JSON, and prints the exact `wrangler secret put` commands for apps/machines.
#
# Usage:
#   ./mint-key.sh [--tfvars PATH] [--account EMAIL] [--project ID] [--billing ID]
#                 [--sa-id ID] [--out PATH] [--dry-run | --check-only]
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

usage() {
  cat <<'EOF'
Usage:
  mint-key.sh [options]

Options:
  --tfvars PATH    Path to tfvars file (default: infra/gcp-machines/terraform.tfvars)
  --account EMAIL  Expected authenticated gcloud account email
  --project ID     Expected GCP project ID
  --billing ID     Expected billing account ([billingAccounts/]XXXXXX-XXXXXX-XXXXXX)
  --sa-id ID       Worker service account ID (default: worker_service_account_id in tfvars,
                   or cloudlease-machines-worker)
  --out PATH       Write the key JSON to PATH (mode 0600; refuses to overwrite existing files)
  --dry-run        Run the account/project/billing guard and print planned commands without
                   creating a key
  --check-only     Alias for --dry-run
  -h, --help       Show this help text

Environment overrides (checked against terraform.tfvars when present):
  TFVARS_FILE, GCP_EXPECTED_ACCOUNT, GCP_PROJECT_ID, GCP_EXPECTED_BILLING_ACCOUNT
  GCLOUD (path to gcloud binary)
EOF
}

die() {
  echo "guard: $*" >&2
  exit 1
}

scrub_env_prefix() {
  local prefix=$1 var
  while IFS= read -r var; do
    if [[ -n "$var" ]]; then
      unset "$var"
    fi
  done < <(compgen -v "$prefix" || true)
}

resolve_gcloud() {
  if [[ -n "${GCLOUD:-}" ]]; then
    [[ -x "$GCLOUD" ]] || die "GCLOUD='$GCLOUD' is not executable"
    printf '%s\n' "$GCLOUD"
  elif command -v gcloud >/dev/null 2>&1; then
    command -v gcloud
  elif [[ -x "$HOME/.local/bin/gcloud" ]]; then
    printf '%s\n' "$HOME/.local/bin/gcloud"
  else
    die "gcloud not found on PATH or at \$HOME/.local/bin/gcloud"
  fi
}

# Read a simple quoted string assignment from a tfvars file without executing it
parse_tfvars_string() {
  local file=$1
  local target_key=$2
  local line key val found=0 result=""

  while IFS= read -r line || [[ -n "$line" ]]; do
    line=${line%$'\r'}
    if [[ "$line" =~ ^[[:space:]]*$ ]] || [[ "$line" =~ ^[[:space:]]*(#|//) ]]; then
      continue
    fi
    if [[ "$line" =~ ^[[:space:]]*([A-Za-z_][A-Za-z0-9_]*)[[:space:]]*=[[:space:]]*\"([^\"\\]*)\"[[:space:]]*((#|//).*)?$ ]]; then
      key=${BASH_REMATCH[1]}
      val=${BASH_REMATCH[2]}
      if [[ "$key" == "$target_key" ]]; then
        if (( found > 0 )); then
          die "duplicate '$target_key' assignment in $file"
        fi
        found=1
        result=$val
      fi
    elif [[ "$line" =~ ^[[:space:]]*${target_key}[[:space:]]*= ]]; then
      die "unsupported value syntax for '$target_key' in $file (expected a simple double-quoted string)"
    fi
  done < "$file"

  printf '%s' "$result"
}

to_lower() {
  printf '%s' "$1" | tr '[:upper:]' '[:lower:]'
}

to_upper() {
  printf '%s' "$1" | tr '[:lower:]' '[:upper:]'
}

normalize_billing() {
  local raw=$1
  if [[ -z "$raw" ]]; then
    printf ''
    return 0
  fi
  local id=${raw#billingAccounts/}
  printf 'billingAccounts/%s' "$(to_upper "$id")"
}

validate_account() {
  local acct=$1
  [[ "$acct" =~ ^[^[:space:]@]+@[^[:space:]@]+\.[^[:space:]@]+$ ]] \
    || die "invalid expected_account '$acct'"
}

validate_project() {
  local proj=$1
  [[ "$proj" =~ ^[a-z][a-z0-9-]{4,28}[a-z0-9]$ ]] \
    || die "invalid project_id '$proj'"
}

validate_billing() {
  local bill=$1
  if [[ -z "$bill" ]]; then
    return 0
  fi
  [[ "$bill" =~ ^(billingAccounts/)?[0-9A-Fa-f]{6}-[0-9A-Fa-f]{6}-[0-9A-Fa-f]{6}$ ]] \
    || die "invalid expected_billing_account '$bill'"
}

validate_sa_id() {
  local sa=$1
  [[ "$sa" =~ ^[a-z][a-z0-9-]{4,28}[a-z0-9]$ ]] \
    || die "invalid worker service account ID '$sa'"
}

check_reconcile() {
  local label=$1
  local file_val=$2
  local resolved_val=$3
  local mode=$4
  if [[ -z "$file_val" ]]; then
    return 0
  fi
  case "$mode" in
    exact)
      [[ "$file_val" == "$resolved_val" ]] \
        || die "$label mismatch: tfvars has '$file_val' but flag/env gave '$resolved_val'"
      ;;
    lower)
      [[ "$(to_lower "$file_val")" == "$(to_lower "$resolved_val")" ]] \
        || die "$label mismatch: tfvars has '$file_val' but flag/env gave '$resolved_val'"
      ;;
    billing)
      [[ "$(normalize_billing "$file_val")" == "$(normalize_billing "$resolved_val")" ]] \
        || die "$label mismatch: tfvars has '$file_val' but flag/env gave '$resolved_val'"
      ;;
  esac
}

# Scrub ambient Google/Cloud SDK auth and project variables (including CLOUDSDK_AUTH_ACCESS_TOKEN)
scrub_env_prefix "GOOGLE_"
scrub_env_prefix "GCLOUD_"
scrub_env_prefix "CLOUDSDK_AUTH_"
scrub_env_prefix "CLOUDSDK_CORE_"
scrub_env_prefix "CLOUDSDK_BILLING_"
unset CLOUDSDK_ACTIVE_CONFIG_NAME

default_tfvars="$SCRIPT_DIR/terraform.tfvars"
tfvars_file="${TFVARS_FILE:-$default_tfvars}"
tfvars_explicit=0
if [[ -n "${TFVARS_FILE:-}" ]]; then
  tfvars_explicit=1
fi

flag_account=""
flag_project=""
flag_billing=""
flag_sa_id=""
out_path=""
dry_run=0

while (( $# > 0 )); do
  case "$1" in
    --tfvars)
      (( $# >= 2 )) || die "--tfvars requires a path"
      tfvars_file=$2
      tfvars_explicit=1
      shift 2
      ;;
    --tfvars=*)
      tfvars_file=${1#--tfvars=}
      tfvars_explicit=1
      shift
      ;;
    --account)
      (( $# >= 2 )) || die "--account requires an email"
      flag_account=$2
      shift 2
      ;;
    --account=*)
      flag_account=${1#--account=}
      shift
      ;;
    --project)
      (( $# >= 2 )) || die "--project requires a project ID"
      flag_project=$2
      shift 2
      ;;
    --project=*)
      flag_project=${1#--project=}
      shift
      ;;
    --billing)
      (( $# >= 2 )) || die "--billing requires a billing account ID"
      flag_billing=$2
      shift 2
      ;;
    --billing=*)
      flag_billing=${1#--billing=}
      shift
      ;;
    --sa-id)
      (( $# >= 2 )) || die "--sa-id requires a service account ID"
      flag_sa_id=$2
      shift 2
      ;;
    --sa-id=*)
      flag_sa_id=${1#--sa-id=}
      shift
      ;;
    --out)
      (( $# >= 2 )) || die "--out requires a file path"
      out_path=$2
      shift 2
      ;;
    --out=*)
      out_path=${1#--out=}
      shift
      ;;
    --dry-run|--check-only)
      dry_run=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown argument: $1"
      ;;
  esac
done

file_account=""
file_project=""
file_billing=""
file_sa_id=""

if [[ -f "$tfvars_file" ]]; then
  file_account=$(parse_tfvars_string "$tfvars_file" "expected_account")
  file_project=$(parse_tfvars_string "$tfvars_file" "project_id")
  file_billing=$(parse_tfvars_string "$tfvars_file" "expected_billing_account")
  file_sa_id=$(parse_tfvars_string "$tfvars_file" "worker_service_account_id")
elif (( tfvars_explicit == 1 )); then
  die "tfvars file not found: $tfvars_file"
fi

expected_account=${flag_account:-${GCP_EXPECTED_ACCOUNT:-$file_account}}
project_id=${flag_project:-${GCP_PROJECT_ID:-$file_project}}
expected_billing=${flag_billing:-${GCP_EXPECTED_BILLING_ACCOUNT:-$file_billing}}
sa_id=${flag_sa_id:-${file_sa_id:-cloudlease-machines-worker}}

[[ -n "$expected_account" ]] || die "expected_account is required (set in terraform.tfvars or pass --account)"
[[ -n "$project_id" ]] || die "project_id is required (set in terraform.tfvars or pass --project)"

check_reconcile "expected_account" "$file_account" "$expected_account" "lower"
check_reconcile "project_id" "$file_project" "$project_id" "exact"
check_reconcile "expected_billing_account" "$file_billing" "$expected_billing" "billing"
check_reconcile "worker_service_account_id" "$file_sa_id" "$sa_id" "exact"

validate_account "$expected_account"
validate_project "$project_id"
validate_billing "$expected_billing"
validate_sa_id "$sa_id"

worker_sa_email="${sa_id}@${project_id}.iam.gserviceaccount.com"

GCLOUD_BIN=$(resolve_gcloud)

# 0. Refuse persistent gcloud config auth overrides that take precedence over --account
cfg_overrides=$("$GCLOUD_BIN" config list --quiet \
  --format='value(auth.impersonate_service_account,auth.credential_file_override,auth.access_token_file)' 2>&1) \
  || die "failed to inspect active gcloud config: $cfg_overrides"
if [[ -n "${cfg_overrides//[[:space:]]/}" ]]; then
  die "active gcloud config has persistent auth override set ('$cfg_overrides'); unset auth/impersonate_service_account, auth/credential_file_override, and auth/access_token_file before running"
fi

# 1. Verify expected_account is logged into gcloud
accts=$("$GCLOUD_BIN" auth list --format='value(account)' --quiet 2>&1) \
  || die "failed to list gcloud accounts: $accts"
grep -Fixq -- "$expected_account" <<<"$accts" \
  || die "$expected_account is not logged into gcloud (run: gcloud auth login $expected_account)"

# 2. Verify expected_account can access project_id and the project is ACTIVE
proj_info=$("$GCLOUD_BIN" --account="$expected_account" --project="$project_id" --quiet \
  projects describe "$project_id" --format='value(projectId,lifecycleState)' 2>&1) \
  || die "failed to describe project '$project_id' as '$expected_account': $proj_info"

IFS=$'\t' read -r actual_proj actual_state <<<"$proj_info"
if [[ "$actual_proj" != "$project_id" || "$actual_state" != "ACTIVE" ]]; then
  die "project describe returned '$proj_info', expected '${project_id}<TAB>ACTIVE'"
fi

# 3. Verify billing account when expected_billing_account is configured
expected_billing_norm=""
if [[ -n "$expected_billing" ]]; then
  expected_billing_norm=$(normalize_billing "$expected_billing")
  bill_info=$("$GCLOUD_BIN" --account="$expected_account" --project="$project_id" --quiet \
    billing projects describe "$project_id" --format='value(billingEnabled,billingAccountName)' 2>&1) \
    || die "failed to check billing for project '$project_id' as '$expected_account': $bill_info"

  IFS=$'\t' read -r bill_enabled bill_account <<<"$bill_info"
  if [[ "$(to_lower "$bill_enabled")" != "true" || "$(to_lower "$bill_account")" != "$(to_lower "$expected_billing_norm")" ]]; then
    die "project '$project_id' billing is '$bill_info', expected 'True<TAB>${expected_billing_norm}'"
  fi
fi

print_wrangler_commands() {
  local key_file=$1
  local q_key q_project q_sa q_acct
  q_key=$(printf '%q' "$key_file")
  q_project=$(printf '%q' "$project_id")
  q_sa=$(printf '%q' "$worker_sa_email")
  q_acct=$(printf '%q' "$expected_account")

  cat <<EOF

Upload the secrets from the repository root:
  pnpm exec wrangler secret put GCP_SERVICE_ACCOUNT_KEY --config apps/machines/wrangler.jsonc < ${q_key}
  printf '%s' ${q_project} | pnpm exec wrangler secret put GCP_PROJECT --config apps/machines/wrangler.jsonc
  printf '%s' ${q_sa} | pnpm exec wrangler secret put GCP_SERVICE_ACCOUNT_EMAIL --config apps/machines/wrangler.jsonc

Delete the local key file immediately after uploading:
  rm -f ${q_key}

List or revoke keys later (strictly pinned to this account and project):
  gcloud --account=${q_acct} --project=${q_project} iam service-accounts keys list --iam-account=${q_sa}
EOF
}

if (( dry_run == 1 )); then
  echo "guard: OK"
  echo "  account:         $expected_account"
  echo "  project:         $project_id"
  if [[ -n "$expected_billing_norm" ]]; then
    echo "  billing:         $expected_billing_norm"
  else
    echo "  billing:         (unchecked; expected_billing_account is empty)"
  fi
  echo "  service account: $worker_sa_email"
  echo "  dry-run:         skipping key creation"
  target_display=${out_path:-"<umask-077-temp-file>"}
  echo
  echo "Would run:"
  printf '  %q --account=%q --project=%q --quiet iam service-accounts keys create %q --iam-account=%q\n' \
    "$GCLOUD_BIN" "$expected_account" "$project_id" "$target_display" "$worker_sa_email"
  print_wrangler_commands "$target_display"
  exit 0
fi

command -v jq >/dev/null 2>&1 || die "jq is required to validate the minted service account key"

if [[ -n "$out_path" ]]; then
  [[ ! -e "$out_path" && ! -L "$out_path" ]] || die "refusing to overwrite existing path: $out_path"
  out_dir=$(dirname -- "$out_path")
  [[ -d "$out_dir" ]] || die "output directory does not exist: $out_dir"
fi

# Restrict permissions before creating any file that will hold a private key
umask 077

tmp_key=""
cleanup_tmp() {
  if [[ -n "$tmp_key" && -f "$tmp_key" ]]; then
    rm -f -- "$tmp_key"
  fi
}
trap cleanup_tmp EXIT

if [[ -n "$out_path" ]]; then
  tmp_key=$(mktemp "${out_dir}/.cloudlease-gcp-key.XXXXXX")
else
  # Keep XXXXXX at the end for BSD/macOS mktemp compatibility
  tmp_key=$(mktemp "${TMPDIR:-/tmp}/cloudlease-gcp-key.XXXXXX")
fi
chmod 600 "$tmp_key"

"$GCLOUD_BIN" --account="$expected_account" --project="$project_id" --quiet \
  iam service-accounts keys create "$tmp_key" \
  --iam-account="$worker_sa_email" >/dev/null

# Validate the key JSON before handing it to the caller
key_type=$(jq -r '.type // empty' "$tmp_key" 2>/dev/null || true)
key_project=$(jq -r '.project_id // empty' "$tmp_key" 2>/dev/null || true)
key_email=$(jq -r '.client_email // empty' "$tmp_key" 2>/dev/null || true)
key_id=$(jq -r '.private_key_id // empty' "$tmp_key" 2>/dev/null || true)
has_private_key=$(jq -r 'if (.private_key | type == "string" and length > 0) then "yes" else "no" end' "$tmp_key" 2>/dev/null || true)

if [[ "$key_type" != "service_account" || "$key_project" != "$project_id" || "$key_email" != "$worker_sa_email" || -z "$key_id" || "$has_private_key" != "yes" ]]; then
  echo "guard: minted key JSON failed validation (type='$key_type', project_id='$key_project', client_email='$key_email'); removing local file" >&2
  if [[ -n "$key_id" ]]; then
    echo "guard: revoke the unexpected key in GCP: gcloud --account='$expected_account' --project='$project_id' iam service-accounts keys delete '$key_id' --iam-account='$worker_sa_email'" >&2
  fi
  exit 1
fi

final_key=$tmp_key
if [[ -n "$out_path" ]]; then
  [[ ! -e "$out_path" && ! -L "$out_path" ]] || die "refusing to overwrite existing path: $out_path"
  mv -- "$tmp_key" "$out_path"
  chmod 600 "$out_path"
  out_dir=$(dirname -- "$out_path")
  out_base=$(basename -- "$out_path")
  abs_out_dir=$(cd -- "$out_dir" && pwd)
  final_key="${abs_out_dir%/}/${out_base}"
fi

# Disarm EXIT cleanup now that the validated key is ready for the operator to upload
tmp_key=""
trap - EXIT

echo "Minted and validated key ${key_id} for ${worker_sa_email}"
echo "Key file (mode 0600): ${final_key}"
echo "WARNING: This file contains a private key. Upload it with wrangler and delete it immediately."
print_wrangler_commands "$final_key"
