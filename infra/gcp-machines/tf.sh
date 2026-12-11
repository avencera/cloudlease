#!/usr/bin/env bash
# Account-, project-, and billing-guarded wrapper for Terraform in infra/gcp-machines.
#
# Reads expected_account, project_id, and optional expected_billing_account from
# terraform.tfvars (or flags/env), clears ambient GCP/ADC/gcloud environment variables,
# verifies gcloud auth, project state, and billing account, mints an explicit short-lived
# OAuth access token for expected_account, and execs terraform.
#
# Usage:
#   ./tf.sh [--tfvars PATH] [--account EMAIL] [--project ID] [--billing ID] [--] <terraform args...>
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

usage() {
  cat <<'EOF'
Usage:
  tf.sh [--tfvars PATH] [--account EMAIL] [--project ID] [--billing ID] [--] <terraform args...>

Options:
  --tfvars PATH    Path to tfvars file (default: infra/gcp-machines/terraform.tfvars)
  --account EMAIL  Expected authenticated gcloud account email
  --project ID     Expected GCP project ID
  --billing ID     Expected billing account ([billingAccounts/]XXXXXX-XXXXXX-XXXXXX)
  -h, --help       Show this help text

Environment overrides (checked against terraform.tfvars when present):
  TFVARS_FILE, GCP_EXPECTED_ACCOUNT, GCP_PROJECT_ID, GCP_EXPECTED_BILLING_ACCOUNT
  GCLOUD (path to gcloud binary), TERRAFORM (path to terraform binary)
EOF
}

die() {
  echo "guard: $*" >&2
  exit 1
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

resolve_terraform() {
  if [[ -n "${TERRAFORM:-}" ]]; then
    [[ -x "$TERRAFORM" ]] || die "TERRAFORM='$TERRAFORM' is not executable"
    printf '%s\n' "$TERRAFORM"
  elif command -v terraform >/dev/null 2>&1; then
    command -v terraform
  else
    die "terraform not found on PATH"
  fi
}

# Read a simple quoted string assignment from a tfvars file without executing it
parse_tfvars_string() {
  local file=$1
  local target_key=$2
  local line key val found=0 result=""

  while IFS= read -r line || [[ -n "$line" ]]; do
    line=${line%$'\r'}
    # Skip blank lines and comment-only lines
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

normalize_billing() {
  local raw=$1
  if [[ -z "$raw" ]]; then
    printf ''
    return 0
  fi
  local id=${raw#billingAccounts/}
  printf 'billingAccounts/%s' "${id^^}"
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
      [[ "${file_val,,}" == "${resolved_val,,}" ]] \
        || die "$label mismatch: tfvars has '$file_val' but flag/env gave '$resolved_val'"
      ;;
    billing)
      [[ "$(normalize_billing "$file_val")" == "$(normalize_billing "$resolved_val")" ]] \
        || die "$label mismatch: tfvars has '$file_val' but flag/env gave '$resolved_val'"
      ;;
  esac
}

# Reject terraform flags that could redirect the working directory or override guarded inputs
check_terraform_args() {
  local expect_var=0 arg var_name
  for arg in "$@"; do
    if (( expect_var == 1 )); then
      expect_var=0
      var_name=${arg%%=*}
      case "$var_name" in
        project_id|expected_account|expected_billing_account)
          die "refusing -var override for guarded variable '$var_name'; set it in terraform.tfvars"
          ;;
      esac
      continue
    fi

    case "$arg" in
      -chdir|-chdir=*)
        die "refusing -chdir; tf.sh always runs in $SCRIPT_DIR"
        ;;
      -var-file|-var-file=*)
        die "refusing -var-file; pass tf.sh --tfvars PATH so the guard checks the same file"
        ;;
      -var)
        expect_var=1
        ;;
      -var=*)
        var_name=${arg#-var=}
        var_name=${var_name%%=*}
        case "$var_name" in
          project_id|expected_account|expected_billing_account)
            die "refusing -var override for guarded variable '$var_name'; set it in terraform.tfvars"
            ;;
        esac
        ;;
    esac
  done
}

# Scrub ambient Google/Cloud SDK auth and project variables so other accounts can never leak in
unset GOOGLE_APPLICATION_CREDENTIALS \
  GOOGLE_CREDENTIALS \
  GOOGLE_OAUTH_ACCESS_TOKEN \
  GOOGLE_IMPERSONATE_SERVICE_ACCOUNT \
  GOOGLE_CLOUD_KEYFILE_JSON \
  GCLOUD_KEYFILE_JSON \
  GOOGLE_PROJECT \
  GOOGLE_CLOUD_PROJECT \
  GCLOUD_PROJECT \
  GOOGLE_BILLING_PROJECT \
  GOOGLE_USER_PROJECT_OVERRIDE \
  GOOGLE_USE_DEFAULT_CREDENTIAL \
  CLOUDSDK_ACTIVE_CONFIG_NAME \
  CLOUDSDK_CORE_ACCOUNT \
  CLOUDSDK_CORE_PROJECT \
  CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE \
  CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT \
  CLOUDSDK_AUTH_ACCESS_TOKEN_FILE \
  CLOUDSDK_BILLING_QUOTA_PROJECT

default_tfvars="$SCRIPT_DIR/terraform.tfvars"
tfvars_file="${TFVARS_FILE:-$default_tfvars}"
tfvars_explicit=0
if [[ -n "${TFVARS_FILE:-}" ]]; then
  tfvars_explicit=1
fi

flag_account=""
flag_project=""
flag_billing=""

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
    -h|--help)
      usage
      exit 0
      ;;
    --)
      shift
      break
      ;;
    *)
      break
      ;;
  esac
done

if (( $# == 0 )); then
  usage >&2
  exit 2
fi

check_terraform_args "$@"

file_account=""
file_project=""
file_billing=""
tfvars_is_custom=0

if [[ -f "$tfvars_file" ]]; then
  tfvars_abs=$(cd -- "$(dirname -- "$tfvars_file")" && pwd)/$(basename -- "$tfvars_file")
  if [[ "$tfvars_abs" != "$default_tfvars" ]]; then
    tfvars_is_custom=1
  fi
  tfvars_file=$tfvars_abs
  file_account=$(parse_tfvars_string "$tfvars_file" "expected_account")
  file_project=$(parse_tfvars_string "$tfvars_file" "project_id")
  file_billing=$(parse_tfvars_string "$tfvars_file" "expected_billing_account")
elif (( tfvars_explicit == 1 )); then
  die "tfvars file not found: $tfvars_file"
fi

expected_account=${flag_account:-${GCP_EXPECTED_ACCOUNT:-$file_account}}
project_id=${flag_project:-${GCP_PROJECT_ID:-$file_project}}
expected_billing=${flag_billing:-${GCP_EXPECTED_BILLING_ACCOUNT:-$file_billing}}

[[ -n "$expected_account" ]] || die "expected_account is required (set in terraform.tfvars or pass --account)"
[[ -n "$project_id" ]] || die "project_id is required (set in terraform.tfvars or pass --project)"

check_reconcile "expected_account" "$file_account" "$expected_account" "lower"
check_reconcile "project_id" "$file_project" "$project_id" "exact"
check_reconcile "expected_billing_account" "$file_billing" "$expected_billing" "billing"

validate_account "$expected_account"
validate_project "$project_id"
validate_billing "$expected_billing"

# Refuse ambient TF_VAR_* overrides that conflict with the guarded identity or project
if [[ -n "${TF_VAR_expected_account:-}" && "${TF_VAR_expected_account,,}" != "${expected_account,,}" ]]; then
  die "TF_VAR_expected_account='${TF_VAR_expected_account}' does not match guarded expected_account '$expected_account'"
fi
if [[ -n "${TF_VAR_project_id:-}" && "${TF_VAR_project_id}" != "$project_id" ]]; then
  die "TF_VAR_project_id='${TF_VAR_project_id}' does not match guarded project_id '$project_id'"
fi
if [[ -n "${TF_VAR_expected_billing_account:-}" ]]; then
  if [[ -z "$expected_billing" ]] || [[ "$(normalize_billing "$TF_VAR_expected_billing_account")" != "$(normalize_billing "$expected_billing")" ]]; then
    die "TF_VAR_expected_billing_account='${TF_VAR_expected_billing_account}' does not match guarded expected_billing_account '$expected_billing'"
  fi
fi

GCLOUD_BIN=$(resolve_gcloud)
TERRAFORM_BIN=$(resolve_terraform)

# 1. Verify expected_account is logged into gcloud
accts=$("$GCLOUD_BIN" auth list --format='value(account)' --quiet 2>/dev/null || true)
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
if [[ -n "$expected_billing" ]]; then
  expected_billing_norm=$(normalize_billing "$expected_billing")
  bill_info=$("$GCLOUD_BIN" --account="$expected_account" --project="$project_id" --quiet \
    billing projects describe "$project_id" --format='value(billingEnabled,billingAccountName)' 2>&1) \
    || die "failed to check billing for project '$project_id' as '$expected_account': $bill_info"

  IFS=$'\t' read -r bill_enabled bill_account <<<"$bill_info"
  if [[ "${bill_enabled,,}" != "true" || "${bill_account,,}" != "${expected_billing_norm,,}" ]]; then
    die "project '$project_id' billing is '$bill_info', expected 'True<TAB>${expected_billing_norm}'"
  fi
fi

# 4. Mint an explicit short-lived OAuth access token for expected_account
access_token=$("$GCLOUD_BIN" --account="$expected_account" --project="$project_id" --quiet \
  auth print-access-token) \
  || die "failed to mint OAuth access token for '$expected_account'"

if [[ -z "$access_token" || "$access_token" =~ [[:space:]] ]]; then
  die "gcloud auth print-access-token returned an unexpected value"
fi

export GOOGLE_OAUTH_ACCESS_TOKEN="$access_token"
export GOOGLE_PROJECT="$project_id"
export GOOGLE_BILLING_PROJECT="$project_id"
export GOOGLE_USER_PROJECT_OVERRIDE="true"

cd "$SCRIPT_DIR"

if (( tfvars_is_custom == 1 )); then
  subcmd=$1
  shift
  case "$subcmd" in
    plan|apply|destroy|refresh|import|console)
      exec "$TERRAFORM_BIN" "$subcmd" "-var-file=$tfvars_file" "$@"
      ;;
    *)
      exec "$TERRAFORM_BIN" "$subcmd" "$@"
      ;;
  esac
else
  exec "$TERRAFORM_BIN" "$@"
fi
