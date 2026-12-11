#!/usr/bin/env bash
# Self-contained tests for infra/gcp-machines/tf.sh and mint-key.sh using stub gcloud and
# terraform binaries in a temporary directory. Makes zero live GCP calls.
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
TF_SH="$SCRIPT_DIR/tf.sh"
MINT_SH="$SCRIPT_DIR/mint-key.sh"

TMP_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/gcp-guards-test.XXXXXX")
trap 'rm -rf -- "$TMP_ROOT"' EXIT

STUB_BIN="$TMP_ROOT/bin"
mkdir -p "$STUB_BIN"

cat >"$STUB_BIN/gcloud" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

# Record every gcloud invocation and any leaked ambient GCP/CLOUDSDK/TF_CLI_ARGS env vars
{
  printf 'ARGS:%s\n' "$*"
  for v in \
    GOOGLE_APPLICATION_CREDENTIALS \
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
    CLOUDSDK_AUTH_ACCESS_TOKEN \
    CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE \
    CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT \
    CLOUDSDK_AUTH_ACCESS_TOKEN_FILE \
    CLOUDSDK_BILLING_QUOTA_PROJECT; do
    if [[ -n "${!v+x}" ]]; then
      printf 'LEAKED:%s=%s\n' "$v" "${!v}"
    fi
  done
} >> "${STUB_LOG:?}"

account=""
project=""
args=()
while (( $# > 0 )); do
  case "$1" in
    --account=*) account=${1#--account=}; shift ;;
    --project=*) project=${1#--project=}; shift ;;
    --quiet) shift ;;
    *) args+=("$1"); shift ;;
  esac
done

cmd="${args[0]:-} ${args[1]:-}"
case "$cmd" in
  "config list")
    if [[ -n "${STUB_CONFIG_LIST_FAIL:-}" ]]; then
      echo "ERROR: config list failed" >&2
      exit 1
    fi
    printf '%s\n' "${STUB_CONFIG_OVERRIDES:-}"
    ;;
  "auth list")
    printf '%s\n' "${STUB_AUTH_ACCOUNTS:-owner@example.com}"
    ;;
  "projects describe")
    target=${args[2]:-}
    if [[ -n "${STUB_PROJECT_FAIL:-}" ]]; then
      echo "ERROR: project not accessible" >&2
      exit 1
    fi
    printf '%s\t%s\n' "${STUB_PROJECT_ID:-$target}" "${STUB_PROJECT_STATE:-ACTIVE}"
    ;;
  "billing projects")
    if [[ -n "${STUB_BILLING_FAIL:-}" ]]; then
      echo "ERROR: billing api failed" >&2
      exit 1
    fi
    printf '%s\t%s\n' "${STUB_BILLING_ENABLED:-True}" "${STUB_BILLING_ACCOUNT:-billingAccounts/000000-111111-222222}"
    ;;
  "auth print-access-token")
    if [[ "$account" != "${STUB_TOKEN_ACCOUNT:-owner@example.com}" || "$project" != "${STUB_TOKEN_PROJECT:-my-gcp-project}" ]]; then
      echo "ERROR: wrong token target account=$account project=$project" >&2
      exit 1
    fi
    printf '%s\n' "${STUB_ACCESS_TOKEN:-stub-oauth-token-12345}"
    ;;
  "iam service-accounts")
    # Expect: iam service-accounts keys create <out> --iam-account=<sa>
    if [[ "${args[2]:-}" != "keys" || "${args[3]:-}" != "create" ]]; then
      echo "ERROR: unexpected iam subcommand: ${args[*]}" >&2
      exit 1
    fi
    out_file=${args[4]:-}
    iam_acct=""
    for a in "${args[@]}"; do
      if [[ "$a" == --iam-account=* ]]; then
        iam_acct=${a#--iam-account=}
      fi
    done
    printf 'KEY_CREATE:%s:%s\n' "$out_file" "$iam_acct" >> "${STUB_KEY_LOG:-$STUB_LOG}"
    cat >"$out_file" <<JSON
{
  "type": "${STUB_KEY_TYPE:-service_account}",
  "project_id": "${STUB_KEY_PROJECT:-$project}",
  "private_key_id": "${STUB_KEY_ID:-abcdef0123456789}",
  "private_key": "${STUB_KEY_PRIVATE:------BEGIN PRIVATE KEY-----\nSTUB\n-----END PRIVATE KEY-----\n}",
  "client_email": "${STUB_KEY_EMAIL:-$iam_acct}"
}
JSON
    ;;
  *)
    echo "ERROR: unexpected gcloud command: ${args[*]}" >&2
    exit 1
    ;;
esac
EOF

cat >"$STUB_BIN/terraform" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

{
  printf 'PWD:%s\n' "$PWD"
  printf 'ARGS:%s\n' "$*"
  printf 'TOKEN:%s\n' "${GOOGLE_OAUTH_ACCESS_TOKEN:-}"
  printf 'PROJECT:%s\n' "${GOOGLE_PROJECT:-}"
  printf 'BILLING_PROJECT:%s\n' "${GOOGLE_BILLING_PROJECT:-}"
  printf 'USER_PROJECT_OVERRIDE:%s\n' "${GOOGLE_USER_PROJECT_OVERRIDE:-}"
  for v in \
    GOOGLE_APPLICATION_CREDENTIALS \
    GOOGLE_CREDENTIALS \
    GOOGLE_IMPERSONATE_SERVICE_ACCOUNT \
    GOOGLE_CLOUD_KEYFILE_JSON \
    GCLOUD_KEYFILE_JSON \
    GOOGLE_CLOUD_PROJECT \
    GCLOUD_PROJECT \
    CLOUDSDK_ACTIVE_CONFIG_NAME \
    CLOUDSDK_CORE_ACCOUNT \
    CLOUDSDK_CORE_PROJECT \
    CLOUDSDK_AUTH_ACCESS_TOKEN \
    TF_CLI_ARGS \
    TF_CLI_ARGS_plan \
    TF_CLI_ARGS_apply; do
    if [[ -n "${!v+x}" ]]; then
      printf 'LEAKED:%s=%s\n' "$v" "${!v}"
    fi
  done
} > "${STUB_TF_LOG:?}"
EOF

chmod +x "$STUB_BIN/gcloud" "$STUB_BIN/terraform"

pass_count=0
fail_count=0

pass() {
  pass_count=$((pass_count + 1))
  printf 'PASS: %s\n' "$1"
}

fail() {
  fail_count=$((fail_count + 1))
  printf 'FAIL: %s\n' "$1" >&2
}

assert_eq() {
  local actual=$1 expected=$2 msg=$3
  if [[ "$actual" != "$expected" ]]; then
    fail "$msg (expected '$expected', got '$actual')"
    return 1
  fi
}

assert_contains() {
  local haystack=$1 needle=$2 msg=$3
  if [[ "$haystack" != *"$needle"* ]]; then
    fail "$msg (missing '$needle' in output)"
    return 1
  fi
}

assert_not_contains() {
  local haystack=$1 needle=$2 msg=$3
  if [[ "$haystack" == *"$needle"* ]]; then
    fail "$msg (unexpected '$needle' in output)"
    return 1
  fi
}

file_mode() {
  stat -c '%a' "$1" 2>/dev/null || stat -f '%Lp' "$1"
}

write_tfvars() {
  local path=$1
  local project=${2-my-gcp-project}
  local account=${3-owner@example.com}
  local billing=${4-billingAccounts/000000-111111-222222}
  local worker_sa=${5-}
  cat >"$path" <<EOF
# Test tfvars
project_id               = "$project"
expected_account         = "$account"
expected_billing_account = "$billing"
EOF
  if [[ -n "$worker_sa" ]]; then
    printf 'worker_service_account_id = "%s"\n' "$worker_sa" >>"$path"
  fi
}

# Run a command with stub PATH and noisy ambient GCP/CLOUDSDK/TF_CLI_ARGS vars to verify scrubbing
run_with_leaks() {
  env \
    -u GCLOUD -u TERRAFORM -u TFVARS_FILE \
    -u GCP_EXPECTED_ACCOUNT -u GCP_PROJECT_ID -u GCP_EXPECTED_BILLING_ACCOUNT \
    -u TF_VAR_project_id -u TF_VAR_expected_account -u TF_VAR_expected_billing_account \
    PATH="$STUB_BIN:$PATH" \
    GOOGLE_APPLICATION_CREDENTIALS="/tmp/wrong-work-adc.json" \
    GOOGLE_CREDENTIALS='{"client_email":"wrong@work.example"}' \
    GOOGLE_OAUTH_ACCESS_TOKEN="stale-wrong-token" \
    GOOGLE_IMPERSONATE_SERVICE_ACCOUNT="wrong@work.iam.gserviceaccount.com" \
    GOOGLE_PROJECT="wrong-work-project" \
    CLOUDSDK_ACTIVE_CONFIG_NAME="work-config" \
    CLOUDSDK_CORE_ACCOUNT="wrong@work.example" \
    CLOUDSDK_CORE_PROJECT="wrong-work-project" \
    CLOUDSDK_AUTH_ACCESS_TOKEN="leaked-raw-access-token" \
    TF_CLI_ARGS="-var=expected_account=wrong@work.example" \
    TF_CLI_ARGS_plan="-var=project_id=wrong-work-project" \
    TF_CLI_ARGS_apply="-var=project_id=wrong-work-project" \
    "$@"
}

# 1. tf.sh succeeds when account, project, and billing match, scrubs ambient leaks, and pins -var
test_tf_success_and_scrub() {
  local case_dir="$TMP_ROOT/case1"
  mkdir -p "$case_dir"
  local tfvars="$case_dir/test.tfvars"
  write_tfvars "$tfvars"
  local glog="$case_dir/gcloud.log"
  local tflog="$case_dir/tf.log"
  : >"$glog"

  if ! STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" plan -no-color -var=allow_iap_ssh=false; then
    fail "tf.sh matching guard should succeed"
    return
  fi

  local tf_out g_out
  tf_out=$(cat "$tflog")
  g_out=$(cat "$glog")

  assert_not_contains "$g_out" "LEAKED:" "gcloud must not see leaked ambient GCP/CLOUDSDK vars" || return
  assert_not_contains "$tf_out" "LEAKED:" "terraform must not see leaked ambient GCP/CLOUDSDK/TF_CLI_ARGS vars" || return
  assert_contains "$tf_out" "TOKEN:stub-oauth-token-12345" "terraform must receive minted OAuth token" || return
  assert_contains "$tf_out" "PROJECT:my-gcp-project" "terraform must receive pinned GOOGLE_PROJECT" || return
  assert_contains "$tf_out" "BILLING_PROJECT:my-gcp-project" "terraform must receive pinned GOOGLE_BILLING_PROJECT" || return
  assert_contains "$tf_out" "USER_PROJECT_OVERRIDE:true" "terraform must receive GOOGLE_USER_PROJECT_OVERRIDE=true" || return
  assert_contains "$tf_out" "ARGS:plan -var-file=$tfvars -no-color -var=allow_iap_ssh=false -var=project_id=my-gcp-project -var=expected_account=owner@example.com -var=expected_billing_account=billingAccounts/000000-111111-222222" \
    "custom -var-file must precede user flags and guarded -var flags must come last" || return
  assert_contains "$tf_out" "PWD:$SCRIPT_DIR" "terraform must run in infra/gcp-machines" || return
  pass "tf.sh succeeds on match, scrubs ambient leaks + TF_CLI_ARGS, and preserves -var precedence"
}

# 2. tf.sh passes --account/--project/--billing flags to Terraform even without a tfvars file
test_tf_flags_without_tfvars() {
  local case_dir="$TMP_ROOT/case2"
  mkdir -p "$case_dir"
  local glog="$case_dir/gcloud.log"
  local tflog="$case_dir/tf.log"
  : >"$glog"

  # Copy tf.sh into an isolated dir with no terraform.tfvars so we test pure flag/env mode
  local isolated="$case_dir/stack"
  mkdir -p "$isolated"
  cp "$TF_SH" "$isolated/tf.sh"

  if ! STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$isolated/tf.sh" \
      --account owner@example.com \
      --project my-gcp-project \
      --billing billingAccounts/000000-111111-222222 \
      -- plan; then
    fail "tf.sh with flags and no tfvars should succeed"
    return
  fi

  local tf_out
  tf_out=$(cat "$tflog")
  assert_contains "$tf_out" "-var=project_id=my-gcp-project" "flag project_id must reach terraform" || return
  assert_contains "$tf_out" "-var=expected_account=owner@example.com" "flag expected_account must reach terraform" || return
  assert_contains "$tf_out" "-var=expected_billing_account=billingAccounts/000000-111111-222222" "flag billing must reach terraform" || return

  # Verify import places -var flags before positional ADDR ID arguments
  rm -f "$tflog"
  if ! STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$isolated/tf.sh" \
      --account owner@example.com \
      --project my-gcp-project \
      --billing billingAccounts/000000-111111-222222 \
      -- import google_compute_network.machines projects/my-gcp-project/global/networks/cloudlease-machines; then
    fail "tf.sh import should succeed"
    return
  fi
  tf_out=$(cat "$tflog")
  assert_contains "$tf_out" "ARGS:import -var=project_id=my-gcp-project -var=expected_account=owner@example.com -var=expected_billing_account=billingAccounts/000000-111111-222222 google_compute_network.machines projects/my-gcp-project/global/networks/cloudlease-machines" \
    "import must receive -var flags before positional arguments" || return
  pass "tf.sh forwards flag/env inputs to Terraform without tfvars (and orders import flags first)"
}

# 3. tf.sh refuses auto-loaded *.auto.tfvars and terraform.tfvars.json files
test_tf_refuses_autoloaded_tfvars() {
  local case_dir="$TMP_ROOT/case3"
  local isolated="$case_dir/stack"
  mkdir -p "$isolated"
  cp "$TF_SH" "$isolated/tf.sh"
  write_tfvars "$isolated/terraform.tfvars"
  local glog="$case_dir/gcloud.log"
  local tflog="$case_dir/tf.log"
  : >"$glog"

  printf 'project_id = "evil-other-project"\n' > "$isolated/override.auto.tfvars"
  local out rc=0
  out=$(STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$isolated/tf.sh" plan 2>&1) || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse *.auto.tfvars" || return
  assert_contains "$out" "refusing auto-loaded" "error must name auto-loaded tfvars" || return
  rm -f "$isolated/override.auto.tfvars"

  printf '{"project_id":"evil-other-project"}\n' > "$isolated/terraform.tfvars.json"
  rc=0
  out=$(STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$isolated/tf.sh" plan 2>&1) || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse terraform.tfvars.json" || return
  assert_contains "$out" "refusing auto-loaded" "error must name terraform.tfvars.json" || return
  [[ ! -e "$tflog" ]] || { fail "terraform must not run when auto-loaded tfvars exist"; return; }
  pass "tf.sh refuses *.auto.tfvars and terraform.tfvars.json overrides"
}

# 4. tf.sh refuses saved plan files (both plan -out and apply <plan>)
test_tf_refuses_saved_plans() {
  local case_dir="$TMP_ROOT/case4"
  mkdir -p "$case_dir"
  local tfvars="$case_dir/test.tfvars"
  write_tfvars "$tfvars"
  local glog="$case_dir/gcloud.log"
  local tflog="$case_dir/tf.log"
  : >"$glog"

  local out rc=0
  out=$(STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" plan -out=saved.plan 2>&1) || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse plan -out=saved.plan" || return
  assert_contains "$out" "refusing -out saved plan" "plan -out error must explain refusal" || return

  rc=0
  out=$(STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" apply saved.plan 2>&1) || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse apply saved.plan" || return
  assert_contains "$out" "refusing saved plan argument" "apply saved.plan error must explain refusal" || return

  rc=0
  out=$(STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" apply -auto-approve saved.plan 2>&1) || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse apply -auto-approve saved.plan" || return

  rc=0
  out=$(STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" apply -- saved.plan 2>&1) || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse apply -- saved.plan" || return

  [[ ! -e "$tflog" ]] || { fail "terraform must not run for saved plans"; return; }
  pass "tf.sh refuses saved plan creation (-out) and saved plan apply"
}

# 5. tf.sh refuses when expected_account is not logged in
test_tf_wrong_account() {
  local case_dir="$TMP_ROOT/case5"
  mkdir -p "$case_dir"
  local tfvars="$case_dir/test.tfvars"
  write_tfvars "$tfvars"
  local glog="$case_dir/gcloud.log"
  local tflog="$case_dir/tf.log"
  : >"$glog"

  local out rc=0
  out=$(STUB_LOG="$glog" STUB_TF_LOG="$tflog" STUB_AUTH_ACCOUNTS="other@work.example" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" plan 2>&1) || rc=$?

  assert_eq "$rc" "1" "tf.sh must exit 1 on wrong account" || return
  assert_contains "$out" "is not logged into gcloud" "wrong account error must explain login failure" || return
  [[ ! -e "$tflog" ]] || { fail "terraform must not run when account check fails"; return; }
  pass "tf.sh refuses when expected_account is not logged in"
}

# 6. tf.sh and mint-key.sh refuse persistent gcloud config auth overrides
test_refuses_persistent_gcloud_config_overrides() {
  local case_dir="$TMP_ROOT/case6"
  mkdir -p "$case_dir"
  local tfvars="$case_dir/test.tfvars"
  write_tfvars "$tfvars"
  local glog="$case_dir/gcloud.log"
  local tflog="$case_dir/tf.log"
  local klog="$case_dir/keys.log"
  : >"$glog"

  local out rc=0
  out=$(STUB_LOG="$glog" STUB_TF_LOG="$tflog" STUB_CONFIG_OVERRIDES="impersonated@other.iam.gserviceaccount.com" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" plan 2>&1) || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse persistent gcloud config auth override" || return
  assert_contains "$out" "persistent auth override" "tf.sh error must name persistent auth override" || return
  [[ ! -e "$tflog" ]] || { fail "terraform must not run with persistent gcloud override"; return; }

  rc=0
  out=$(STUB_LOG="$glog" STUB_KEY_LOG="$klog" STUB_CONFIG_OVERRIDES="/tmp/other-cred.json" \
    run_with_leaks "$MINT_SH" --tfvars "$tfvars" --check-only 2>&1) || rc=$?
  assert_eq "$rc" "1" "mint-key.sh must refuse persistent gcloud config auth override" || return
  assert_contains "$out" "persistent auth override" "mint-key.sh error must name persistent auth override" || return
  [[ ! -e "$klog" ]] || { fail "mint-key.sh must not mint key with persistent gcloud override"; return; }

  rc=0
  out=$(STUB_LOG="$glog" STUB_TF_LOG="$tflog" STUB_CONFIG_LIST_FAIL="1" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" plan 2>&1) || rc=$?
  assert_eq "$rc" "1" "tf.sh must fail closed if gcloud config list fails" || return
  pass "tf.sh and mint-key.sh refuse persistent gcloud config auth overrides and fail closed"
}

# 7. tf.sh refuses when project is wrong or not ACTIVE
test_tf_wrong_project() {
  local case_dir="$TMP_ROOT/case7"
  mkdir -p "$case_dir"
  local tfvars="$case_dir/test.tfvars"
  write_tfvars "$tfvars"
  local glog="$case_dir/gcloud.log"
  local tflog="$case_dir/tf.log"
  : >"$glog"

  local out rc=0
  out=$(STUB_LOG="$glog" STUB_TF_LOG="$tflog" STUB_PROJECT_ID="some-other-project" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" plan 2>&1) || rc=$?

  assert_eq "$rc" "1" "tf.sh must exit 1 on mismatched project describe" || return
  assert_contains "$out" "project describe returned" "wrong project error must explain mismatch" || return
  [[ ! -e "$tflog" ]] || { fail "terraform must not run when project check fails"; return; }

  rc=0
  out=$(STUB_LOG="$glog" STUB_TF_LOG="$tflog" STUB_PROJECT_STATE="DELETE_REQUESTED" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" plan 2>&1) || rc=$?
  assert_eq "$rc" "1" "tf.sh must exit 1 on non-ACTIVE project" || return
  [[ ! -e "$tflog" ]] || { fail "terraform must not run on non-ACTIVE project"; return; }
  pass "tf.sh refuses mismatched or non-ACTIVE project"
}

# 8. tf.sh refuses wrong billing account or disabled billing
test_tf_wrong_billing() {
  local case_dir="$TMP_ROOT/case8"
  mkdir -p "$case_dir"
  local tfvars="$case_dir/test.tfvars"
  write_tfvars "$tfvars"
  local glog="$case_dir/gcloud.log"
  local tflog="$case_dir/tf.log"
  : >"$glog"

  local out rc=0
  out=$(STUB_LOG="$glog" STUB_TF_LOG="$tflog" STUB_BILLING_ACCOUNT="billingAccounts/AAAAAA-BBBBBB-CCCCCC" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" plan 2>&1) || rc=$?

  assert_eq "$rc" "1" "tf.sh must exit 1 on wrong billing account" || return
  assert_contains "$out" "billing is" "wrong billing error must explain mismatch" || return
  [[ ! -e "$tflog" ]] || { fail "terraform must not run when billing check fails"; return; }

  rc=0
  out=$(STUB_LOG="$glog" STUB_TF_LOG="$tflog" STUB_BILLING_ENABLED="False" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" plan 2>&1) || rc=$?
  assert_eq "$rc" "1" "tf.sh must exit 1 when billingEnabled is False" || return
  [[ ! -e "$tflog" ]] || { fail "terraform must not run when billing is disabled"; return; }
  pass "tf.sh refuses wrong billing account and disabled billing"
}

# 9. tf.sh accepts billing ID without billingAccounts/ prefix (case-insensitive) and empty billing
test_tf_billing_normalization_and_optional() {
  local case_dir="$TMP_ROOT/case9"
  mkdir -p "$case_dir"
  local tfvars_bare="$case_dir/bare.tfvars"
  write_tfvars "$tfvars_bare" "my-gcp-project" "owner@example.com" "000000-111111-aabbcc"
  local glog="$case_dir/gcloud.log"
  local tflog="$case_dir/tf.log"
  : >"$glog"

  if ! STUB_LOG="$glog" STUB_TF_LOG="$tflog" STUB_BILLING_ACCOUNT="billingAccounts/000000-111111-AABBCC" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars_bare" validate; then
    fail "tf.sh must normalize bare lowercase billing account ID"
    return
  fi

  local tfvars_empty="$case_dir/empty.tfvars"
  write_tfvars "$tfvars_empty" "my-gcp-project" "owner@example.com" ""
  rm -f "$tflog"
  if ! STUB_LOG="$glog" STUB_TF_LOG="$tflog" STUB_BILLING_FAIL="1" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars_empty" validate; then
    fail "tf.sh must allow empty expected_billing_account without calling billing API"
    return
  fi
  pass "tf.sh normalizes billing IDs (with/without prefix) and allows empty optional billing"
}

# 10. tf.sh refuses TF_VAR_*, -var, -var-file, -chdir, and conflicting CLI flags
test_tf_blocks_bypass_attempts() {
  local case_dir="$TMP_ROOT/case10"
  mkdir -p "$case_dir"
  local tfvars="$case_dir/test.tfvars"
  write_tfvars "$tfvars"
  local glog="$case_dir/gcloud.log"
  local tflog="$case_dir/tf.log"
  : >"$glog"

  local rc=0
  STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks env TF_VAR_project_id="other-proj-99" "$TF_SH" --tfvars "$tfvars" plan >/dev/null 2>&1 || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse conflicting TF_VAR_project_id" || return

  rc=0
  STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" plan -var=project_id=other-proj-99 >/dev/null 2>&1 || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse -var=project_id override" || return

  rc=0
  STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" plan --var=project_id=other-proj-99 >/dev/null 2>&1 || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse --var=project_id override" || return

  rc=0
  STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" plan --var project_id=other-proj-99 >/dev/null 2>&1 || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse --var project_id override" || return

  rc=0
  STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" import --var=project_id=other-proj-99 google_compute_network.machines projects/other-proj-99/global/networks/default >/dev/null 2>&1 || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse import --var=project_id override" || return

  rc=0
  STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" plan -var-file=/tmp/evil.tfvars >/dev/null 2>&1 || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse -var-file bypass" || return

  rc=0
  STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" plan --var-file=/tmp/evil.tfvars >/dev/null 2>&1 || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse --var-file bypass" || return

  rc=0
  STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" -chdir=/tmp plan >/dev/null 2>&1 || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse -chdir bypass" || return

  rc=0
  STUB_LOG="$glog" STUB_TF_LOG="$tflog" \
    run_with_leaks "$TF_SH" --tfvars "$tfvars" --project other-proj-99 plan >/dev/null 2>&1 || rc=$?
  assert_eq "$rc" "1" "tf.sh must refuse --project contradicting tfvars" || return

  [[ ! -e "$tflog" ]] || { fail "terraform must never run on bypass attempts"; return; }
  pass "tf.sh blocks TF_VAR_*, -var, -var-file, -chdir, and conflicting flag bypass attempts"
}

# 11. mint-key.sh --dry-run and --check-only verify guard without minting a key
test_mint_dry_run() {
  local case_dir="$TMP_ROOT/case11"
  mkdir -p "$case_dir"
  local tfvars="$case_dir/test.tfvars"
  write_tfvars "$tfvars"
  local glog="$case_dir/gcloud.log"
  local klog="$case_dir/keys.log"
  : >"$glog"

  local out
  if ! out=$(STUB_LOG="$glog" STUB_KEY_LOG="$klog" \
    run_with_leaks "$MINT_SH" --tfvars "$tfvars" --check-only 2>&1); then
    fail "mint-key.sh --check-only should succeed on matching guard: $out"
    return
  fi

  assert_not_contains "$(cat "$glog")" "LEAKED:" "mint-key.sh must scrub ambient GCP/CLOUDSDK vars including CLOUDSDK_AUTH_ACCESS_TOKEN" || return
  [[ ! -e "$klog" ]] || { fail "mint-key.sh --check-only must not call keys create"; return; }
  assert_contains "$out" "guard: OK" "dry-run must report guard OK" || return
  assert_contains "$out" "cloudlease-machines-worker@my-gcp-project.iam.gserviceaccount.com" "dry-run must show target SA email" || return
  assert_contains "$out" "wrangler secret put GCP_SERVICE_ACCOUNT_KEY" "dry-run must show wrangler secret put command" || return

  local rc=0
  STUB_LOG="$glog" STUB_KEY_LOG="$klog" STUB_AUTH_ACCOUNTS="wrong@work.example" \
    run_with_leaks "$MINT_SH" --tfvars "$tfvars" --dry-run >/dev/null 2>&1 || rc=$?
  assert_eq "$rc" "1" "mint-key.sh --dry-run must fail on wrong account" || return
  pass "mint-key.sh --check-only / --dry-run validates guards without creating keys"
}

# 12. mint-key.sh --out creates 0600 key, validates JSON, refuses overwrite, and prints wrangler commands
test_mint_out_and_validation() {
  local case_dir="$TMP_ROOT/case12"
  mkdir -p "$case_dir"
  local tfvars="$case_dir/test.tfvars"
  write_tfvars "$tfvars" "my-gcp-project" "owner@example.com" "billingAccounts/000000-111111-222222" "custom-worker-sa"
  local glog="$case_dir/gcloud.log"
  local klog="$case_dir/keys.log"
  local key_out="$case_dir/worker-key.json"
  : >"$glog"

  local out
  if ! out=$(STUB_LOG="$glog" STUB_KEY_LOG="$klog" \
    run_with_leaks "$MINT_SH" --tfvars "$tfvars" --out "$key_out" 2>&1); then
    fail "mint-key.sh --out should succeed: $out"
    return
  fi

  [[ -f "$key_out" ]] || { fail "expected key file at $key_out"; return; }
  local perms
  perms=$(file_mode "$key_out")
  assert_eq "$perms" "600" "minted key file must have 0600 permissions" || return
  assert_contains "$out" "custom-worker-sa@my-gcp-project.iam.gserviceaccount.com" "output must name custom worker SA" || return
  assert_contains "$out" "wrangler secret put GCP_SERVICE_ACCOUNT_KEY" "output must include GCP_SERVICE_ACCOUNT_KEY command" || return
  assert_contains "$out" "wrangler secret put GCP_PROJECT" "output must include GCP_PROJECT command" || return
  assert_contains "$out" "wrangler secret put GCP_SERVICE_ACCOUNT_EMAIL" "output must include GCP_SERVICE_ACCOUNT_EMAIL command" || return

  # Refuse to overwrite existing file
  local rc=0
  STUB_LOG="$glog" STUB_KEY_LOG="$klog" \
    run_with_leaks "$MINT_SH" --tfvars "$tfvars" --out "$key_out" >/dev/null 2>&1 || rc=$?
  assert_eq "$rc" "1" "mint-key.sh must refuse to overwrite an existing --out file" || return

  # Reject mismatched project_id inside returned JSON and remove the bad file
  local bad_out="$case_dir/bad-key.json"
  rc=0
  out=$(STUB_LOG="$glog" STUB_KEY_LOG="$klog" STUB_KEY_PROJECT="evil-other-project" \
    run_with_leaks "$MINT_SH" --tfvars "$tfvars" --out "$bad_out" 2>&1) || rc=$?
  assert_eq "$rc" "1" "mint-key.sh must fail when key JSON project_id mismatches" || return
  assert_contains "$out" "failed validation" "validation failure must explain reason" || return
  [[ ! -e "$bad_out" ]] || { fail "failed validation must not leave key at --out"; return; }

  # Reject mismatched client_email inside returned JSON
  rc=0
  out=$(STUB_LOG="$glog" STUB_KEY_LOG="$klog" STUB_KEY_EMAIL="wrong@my-gcp-project.iam.gserviceaccount.com" \
    run_with_leaks "$MINT_SH" --tfvars "$tfvars" --out "$bad_out" 2>&1) || rc=$?
  assert_eq "$rc" "1" "mint-key.sh must fail when key JSON client_email mismatches" || return
  [[ ! -e "$bad_out" ]] || { fail "failed email validation must not leave key at --out"; return; }

  # Relative --out must print an absolute path in instructions
  local rel_out
  if ! rel_out=$(cd "$case_dir" && STUB_LOG="$glog" STUB_KEY_LOG="$klog" \
    run_with_leaks "$MINT_SH" --tfvars "$tfvars" --out "rel-worker-key.json" 2>&1); then
    fail "mint-key.sh with relative --out should succeed: $rel_out"
    return
  fi
  local abs_case_dir
  abs_case_dir=$(cd "$case_dir" && pwd)
  assert_contains "$rel_out" "Key file (mode 0600): ${abs_case_dir}/rel-worker-key.json" "relative --out must resolve to an absolute path" || return
  rm -f -- "${abs_case_dir}/rel-worker-key.json"

  pass "mint-key.sh --out writes 0600 validated keys, refuses overwrite, and rejects bad JSON"
}

# 13. mint-key.sh without --out creates a 0600 temp file under TMPDIR
test_mint_default_temp_file() {
  local case_dir="$TMP_ROOT/case13"
  mkdir -p "$case_dir/tmp"
  local tfvars="$case_dir/test.tfvars"
  write_tfvars "$tfvars"
  local glog="$case_dir/gcloud.log"
  : >"$glog"

  local out
  if ! out=$(TMPDIR="$case_dir/tmp" STUB_LOG="$glog" \
    run_with_leaks "$MINT_SH" --tfvars "$tfvars" 2>&1); then
    fail "mint-key.sh with default temp file should succeed: $out"
    return
  fi

  local created_key
  created_key=$(sed -n 's/^Key file (mode 0600): //p' <<<"$out")
  [[ -n "$created_key" && -f "$created_key" ]] || { fail "expected temp key path in output"; return; }
  local perms
  perms=$(file_mode "$created_key")
  assert_eq "$perms" "600" "default temp key file must have 0600 permissions" || return
  rm -f -- "$created_key"
  pass "mint-key.sh creates a 0600 temp key file when --out is omitted"
}

test_tf_success_and_scrub
test_tf_flags_without_tfvars
test_tf_refuses_autoloaded_tfvars
test_tf_refuses_saved_plans
test_tf_wrong_account
test_refuses_persistent_gcloud_config_overrides
test_tf_wrong_project
test_tf_wrong_billing
test_tf_billing_normalization_and_optional
test_tf_blocks_bypass_attempts
test_mint_dry_run
test_mint_out_and_validation
test_mint_default_temp_file

printf '\nSummary: %d passed, %d failed\n' "$pass_count" "$fail_count"
(( fail_count == 0 ))
