# Linux Spot runners for GitHub Actions

Use these settings for `praveenperera/warpspec`. Jobs stay on GitHub-hosted runners
unless **praveenperera** opts in. Start with a manual CI run. Check the
[public repository security rules](../../SECURITY.md#github-actions-on-public-repositories)
before enabling the webhook. GitHub can assign any matching job to an idle runner.
A single-use registration does not reserve that runner for a specific job ID.

## How one job runs

1. GitHub sends a signed `workflow_job` delivery to `POST /v1/webhooks/github`.
   The Worker checks the signature, repository, sender and routing label.
2. The `GithubJobs` Durable Object saves the job and schedules an alarm. The
   webhook returns `202` for new work and `200` for a duplicate. Check the body
   for `queue_full` or `ignored` if a `202` response did not queue the job.
   If a queued delivery returns `500` or `queue_full`, fix the error or wait for
   capacity. Open the GitHub App or repository webhook settings. Under
   **Advanced → Recent deliveries**, select the failed delivery and click **Redeliver**.
3. Each alarm claims up to four ready jobs, oldest first. If more jobs can start,
   the next alarm runs immediately. Each alarm uses one installation token per repository. It checks
   the workflow run, the live PR when applicable, and the job's queued status.
   It requests a single-use registration for each attempt.
4. A `Run` object reserves hourly capacity and starts one Spot VM. The launcher
   verifies the archive and renews the lease. The job-start hook checks the
   assigned repository, actors, event and full push ref. Push jobs require a matching entry in `allowed_push_refs`. It also checks the PR author, source
   repository and label. The launcher requests release on exit or SIGTERM.
5. The Worker counts waiting jobs and free runners separately for each repository and label. If another shard uses a runner, the original job stays queued. The Worker records the
   runner name and registration from `in_progress` and `completed`. The alarm
   releases the VM that ran the job. For cancellation without an assignment,
   it first asks GitHub to delete the idle registration. A busy VM stays up.
   The VM stops an idle runner ten minutes after `run.sh` starts. The coordinator checks
   pickup 15 minutes after the claim to allow for boot time. If creation is
   uncertain, it checks the registration by ID or name before release. A busy
   runner supplies no free capacity, even if the assignment event is missing.
   Permanent GitHub cleanup errors send one alert. Release retries continue independently.
   The Worker retries saved machine releases even if you remove GitHub settings.
6. The alarm checks active leases and recovers abandoned claims after five
   minutes. If a busy VM ends, the Worker checks whether GitHub queued the job again.
   A still-queued job can retry from the first Spot class until its original
   queue deadline. Each retry gets a new runner name. Heartbeat expiry and
   the hard deadline limit VM lifetime. A five-minute sweep removes orphans.

Capacity and API failures delay retries by 60, 120, 240 and then 300 seconds.
A longer GitHub rate limit takes precedence. Policy rejections stop retries.
The Worker sends one ntfy alert for a GitHub setup error and one if a job
exceeds its queue deadline.

## Register the GitHub App

1. In GitHub, open **Settings → Developer settings → GitHub Apps → New GitHub App**.
   Choose a unique name. Use `https://github.com/praveenperera/warpspec` for the
   homepage. Limit installation to this account.
2. Enable the webhook. Keep SSL verification on. Set the URL to
   `https://cloudlease-machines.avencera.workers.dev/v1/webhooks/github`.
   Generate a random secret in a password manager. Use the same value for the App
   and the Worker.
3. Under **Repository permissions**, set the following permissions.

   | Permission | Access | Use |
   | --- | --- | --- |
   | Administration | Read and write | Register runners and delete idle registrations |
   | Actions | Read-only | Check workflow runs and queued jobs |
   | Pull requests | Read-only | Check author, head revision, repository and label |

4. Subscribe to **Workflow job** (`workflow_job`). Create the App. Save its numeric
   **App ID** and generate a private key. Keep the downloaded PEM outside the repo.
5. Open **Install App**, select **Only select repositories** and install on
   **praveenperera/warpspec** only. In the repository's **Settings → Actions →
   General**, require approval for all outside contributors. Review any workflow
   changes before authorizing a run. Do not approve untrusted self-hosted jobs.

## Configure and deploy the Worker

Start with a working [machines deployment](README.md#deploy) and configured GCP
credentials. GitHub runners are strictly GCP Spot only (no AWS classes are
permitted in the `github-actions` app). Use a checkout with the `v3` migration
and `GITHUB_JOBS` binding. Leave `github-actions` out of `CLIENT_TOKENS`. From
the cloudlease root, build the Worker and check the deployment directory.

```sh
pnpm install --frozen-lockfile
CARGO_BUILD_JOBS=2 pnpm run build:machines
cd apps/machines
cloudlease deploy check .
```

With Wrangler signed in to the target account, set the secrets. At the first two
prompts enter the webhook secret and numeric App ID. Set `GITHUB_APP_PEM` to the
path of the downloaded key. GitHub's PKCS#1 and PKCS#8 RSA PEM formats both work
with keys of at least 2048 bits.

```sh
wrangler secret put GITHUB_WEBHOOK_SECRET
wrangler secret put GITHUB_APP_ID
wrangler secret put GITHUB_APP_PRIVATE_KEY < "${GITHUB_APP_PEM:?Set the PEM path}"
```

Alternatively, use a fine-grained PAT scoped to this repository with the same
permissions. Set `wrangler secret put GITHUB_ACTIONS_TOKEN` and omit both App
secrets. Create a repository webhook under **Settings → Webhooks** with the same
URL, secret, JSON content type and **Workflow jobs** event. Use one delivery source.

Copy the `GITHUB_ACTIONS_CONFIG` entry from
[wrangler.github-actions.example.jsonc](wrangler.github-actions.example.jsonc)
into the existing `vars` object in `wrangler.jsonc`, beside `MACHINES_CONFIG`.
Keep the other variables and migrations. The example includes both Linux SHA-256
digests for `actions/runner` v2.339.0. Keep `allow_non_spot` false and check
`allowed_repos`, `allowed_actors`, `required_pr_label` and `allowed_push_refs`
against the workflow rules below.

The example sets `"prepare": {"toolchain": "build-tools"}` on all four routes
(`cloudlease-8c`, `cloudlease-16c`, `cloudlease-30c`, and `cloudlease-60c`).
This installs Git and the native build tools before checkout. Keep the
workflow's pinned Rust setup step so the runner user gets its own toolchain.
Use Ubuntu images with Python 3 and procps.
Push events require at least one allowed ref. The Worker only advertises
`x64` or `arm64` when all candidate classes guarantee that architecture.

Each secret update can publish a Worker version. Health can return 503 until the
configuration and all required secrets are present. From `apps/machines`, deploy
and check the result.

```sh
cloudlease deploy deploy . --message "Enable Warpspec Spot runners"
curl -fsS https://cloudlease-machines.avencera.workers.dev/v1/health |
  jq -e '.ok == true and .github_actions == true'
```

Expect HTTP 200 and `"github_actions": true`. Redeliver the App ping under
**Advanced → Recent deliveries** if it arrived before deployment. Check for
`200` and `pong`. A 401 indicates a signature mismatch. A 404 indicates that the
integration is off. Check for missing settings or mixed credentials on 503.
Health alone cannot verify GitHub permissions or Spot availability.

## Size the jobs

After [installing the verified CLI](../../crates/cloudlease-cli/README.md#check-cpu-use-during-a-job),
run `sudo -n /usr/local/bin/cloudlease report usage --seconds 30` alongside
a busy build phase. Repeat in a separate busy phase on the same runner.
Keep operator credentials off the runner. On a separate operator host,
[configure the machines operator token](../../crates/cloudlease-cli/README.md#configuration).
The `github-actions` app has no client token. Run `cloudlease report history --since 7d`
and `cloudlease report sizing --since 7d` on that host.
Compare the CPU and RAM targets with both the
primary and fallback VM specs before trying a smaller runner label.

The shared rate limit is `HOURLY_SPEND_CAP_CENTS=1600` ($16/hour). Each VM
reserves its class ceiling until deletion is confirmed. All routes are **GCP
Spot only** (no AWS fallbacks), preferring `c3d-highcpu` across 6 zones as
primary with `n4d-highcpu` as GCP fallback where applicable. Right-size each job
so cores are not left idle.

| Label | Primary (GCP Spot) | Fallback (GCP Spot) | Recommended use & cost |
| --- | --- | --- | --- |
| `cloudlease-8c` | `gcp-8c` (`c3d-highcpu-8`, 8 vCPU / 16 GB, $0.20/hour) | None (6 C3D zones) | Small/serial jobs (`host`, `cache_eviction`) and 18-way individual `soundness_audit` shards ($3.60/hour total for all 18) |
| `cloudlease-16c` | `gcp-16c` (`c3d-highcpu-16`, 16 vCPU / 32 GB, $0.35/hour) | None (6 C3D zones) | Default for `ci.yml` (`lint`, `crates`, `xtask`, `cli`, `soundness`, `check` shards with `--test-threads 4`) and `release.yml` Linux builds |
| `cloudlease-30c` | `gcp-30c` (`c3d-highcpu-30`, 30 vCPU / 60 GB, $0.60/hour) | `gcp-32c-n4d` ($0.60/hour) | Multi-shard work-stealing `cargo xtask audit-shards` batches (e.g. 6 shards/VM × 3 VMs = $1.80/hour total) |
| `cloudlease-60c` | `gcp-60c` (`c3d-highcpu-60`, 60 vCPU / 120 GB, $1.15/hour) | `gcp-64c-n4d` ($1.10/hour) | Full-machine work-stealing `cargo xtask audit-shards` runs only (never single-shard or serial CI jobs) |

The example allows 18 concurrent jobs and a 3,600-second queue wait. A lower
`max_concurrent_jobs`, other runs or provider vCPU quotas can force jobs to
wait. Set `max_pending_jobs` and `max_queue_wait_secs` for bursts (defaults 32
jobs and 1,800 seconds). Set each route's optional `spend_cap_cents` for a
tighter per-run budget. All four routes set `max_job_minutes` to 140 so the
120-minute soundness audit has 20 minutes for boot and setup.

A stockout returns the permit before trying the next class. If every class is
out of stock, the job can retry from the primary while still eligible. Spot
preemption can fail a running job. In **Actions**, open the run and select
**Re-run failed jobs**. A queued job cannot automatically move to a GitHub-hosted
runner. To change the selection, cancel it and start a new run without the opt-in.

## View runner metrics

The `GithubJobs` Durable Object keeps per-job and per-runner lifecycle records for
30 days and joins them with each runner's `Run` object on `GET /v1/github/metrics`.
From an operator host configured with the machines operator token, run:

```sh
cloudlease report github --since 24h --provider gcp
cloudlease report github --since 7d --repo praveenperera/warpspec --provider gcp
cloudlease report github --since 7d --json
```

You can also query the endpoint directly with the operator bearer token:

```sh
curl -fsS -H "Authorization: Bearer $CLOUDLEASE_MACHINES_OPERATOR_TOKEN" \
  "https://cloudlease-machines.avencera.workers.dev/v1/github/metrics?since=$(date -u -d '24 hours ago' +%Y-%m-%dT%H:%M:%SZ)&provider=gcp" | jq
```

What the report measures:

- **Queue-to-job-start & total CI duration:** end-to-end wait from GitHub job
  `created_at` to `started_at` (plus coordinator queue wait and webhook ingest
  delay), per-job total and execution durations, and completed workflow-run wall
  clock (`max(completed_at) - min(queued_at)` across runs whose tracked jobs all
  finished).
- **Cost per successful job:** total spend across every tracked runner attempt in
  the window (successful jobs, startup and teardown overhead, failed/cancelled
  jobs, Spot interruptions, boot failures, idle cancellations, and retries)
  divided by `successful_jobs`.
- **Estimated ceilings vs actual billing:** GCP Spot classes are priced from
  configured class hourly ceilings (~2x live Spot rates) because live GCP billing
  is not queried. The report labels this `ESTIMATED CEILING ONLY` and leaves
  `total_actual_usd` / `cost_per_successful_job_actual_usd` unset (`null`) unless
  every answered run has actual provider pricing.
- **VM cold start:** waterfall from coordinator claim → provisioned lease, VM
  creation → first lease heartbeat (`first_renewed_at`), and VM creation → GitHub
  job pickup.
- **Spot interruptions, retries & wasted compute time:** counts `interrupted`
  leases, retried jobs, stockout fallbacks, re-queued jobs after executor loss,
  boot/provision failures, and breaks every VM second into disjoint productive,
  startup/teardown overhead, Spot-interrupted, boot-failed, idle-unassigned, and
  failed/cancelled execution buckets.
- **Cache performance (where measurable):** parses cache restore and save (`Post ...`)
  step durations and failures from completed `workflow_job` webhooks (such as
  `Swatinem/rust-cache`, `actions/cache`, and `sccache`). GitHub webhooks do not
  expose step logs or `cache-hit` outputs, so `hit_rate_measurable` is always
  `false`.
- **Missing & legacy data:** explicitly lists unanswered run objects (marking
  `complete: false`), pre-metrics `github-actions` runs in `RUN_INDEX` (kept
  separate so they never skew `cost_per_successful_job`), runners missing
  `first_renewed_at`, jobs missing GitHub timestamps or webhook `steps`, and runs
  without actual billing.

## Warpspec v0.5.0 workflow edits

Apply these fragments in `.github/workflows`. Replace existing keys where shown.
Keep the rest of each workflow, including its permissions, steps and timeouts.
The selectors run on GitHub without checking out code. Only fixed JSON label
lists go to the job outputs.

### CI and soundness audit

In `ci.yml`, set `on` and `concurrency` as follows. This keeps the existing
`run_soundness_audit` input. Only changes to the `cloudlease-ci` label
start the CI jobs again.

```yaml
on:
  pull_request:
    branches: [master]
    types: [opened, synchronize, reopened, labeled, unlabeled]
  push:
    branches: [master]
  workflow_dispatch:
    inputs:
      run_soundness_audit:
        description: Include the soundness_audit shards in the Linux test matrix
        type: boolean
        default: true
      use_cloudlease:
        description: Use Linux Spot runners
        type: boolean
        default: false

concurrency:
  group: ci-${{ github.event.pull_request.number || (github.event_name == 'workflow_dispatch' && format('dispatch-{0}', github.run_id)) || github.sha }}
  cancel-in-progress: >-
    ${{ github.event_name == 'pull_request' &&
        (!github.event.label || github.event.label.name == 'cloudlease-ci') }}
```

In `soundness-audit.yml`, set `on` and `concurrency` as follows. It keeps the reusable
workflow for releases and adds a PR trigger. The `plan` job
still generates all 18 shards. A tag call from `release.yml` stays on GitHub.

```yaml
on:
  workflow_call:
  pull_request:
    branches: [master]
    types: [labeled, unlabeled, synchronize, reopened]
  workflow_dispatch:
    inputs:
      use_cloudlease:
        description: Use Linux Spot runners
        type: boolean
        default: false

concurrency:
  group: soundness-audit-${{ github.event.pull_request.number || github.run_id }}
  cancel-in-progress: >-
    ${{ github.event_name == 'pull_request' &&
        (!github.event.label || github.event.label.name == 'cloudlease-ci') }}
```

Paste this job under `jobs` in **both** files. `runs-on` selects `cloudlease-16c`
for standard CI builds and `check` shards (32 GB RAM lets `check` shards use
`--test-threads 4`). `small` and `audit` select `cloudlease-8c` for small/serial
jobs (`host`, `cache_eviction`) and individual 18-way `soundness_audit` shards.
If you switch `soundness-audit.yml` to multi-shard work-stealing `cargo xtask
audit-shards` batches, point `audit` at `cloudlease-30c` (e.g. 6 shards/VM × 3
VMs) or `cloudlease-60c` for a single full-machine batch.

```yaml
  choose-runner:
    if: >-
      (github.event.action != 'labeled' && github.event.action != 'unlabeled') ||
      github.event.label.name == 'cloudlease-ci'
    runs-on: ubuntu-24.04
    permissions: {}
    outputs:
      runs-on: ${{ steps.pick.outputs.ci }}
      small: ${{ steps.pick.outputs.small }}
      audit: ${{ steps.pick.outputs.audit }}
    steps:
      - id: pick
        env:
          OPT_IN: >-
            ${{ github.repository == 'praveenperera/warpspec' &&
                github.actor == 'praveenperera' &&
                github.triggering_actor == 'praveenperera' &&
                ((github.event_name == 'pull_request' &&
                  github.event.pull_request.head.repo.full_name == github.repository &&
                  github.event.pull_request.user.login == 'praveenperera' &&
                  contains(github.event.pull_request.labels.*.name, 'cloudlease-ci')) ||
                 (github.event_name == 'workflow_dispatch' && inputs.use_cloudlease == true)) }}
        run: |
          if [ "$OPT_IN" = true ]; then
            echo 'ci=["self-hosted","linux","cloudlease-16c"]' >> "$GITHUB_OUTPUT"
            echo 'small=["self-hosted","linux","cloudlease-8c"]' >> "$GITHUB_OUTPUT"
            echo 'audit=["self-hosted","linux","cloudlease-8c"]' >> "$GITHUB_OUTPUT"
          else
            echo 'ci=["ubuntu-24.04"]' >> "$GITHUB_OUTPUT"
            echo 'small=["ubuntu-24.04"]' >> "$GITHUB_OUTPUT"
            echo 'audit=["ubuntu-24.04"]' >> "$GITHUB_OUTPUT"
          fi
```

In `ci.yml`, use `runs-on` (`cloudlease-16c`) in `lint` and `small`
(`cloudlease-8c`) in `host`.

```yaml
    # in lint:
    needs: choose-runner
    runs-on: ${{ fromJSON(needs.choose-runner.outputs.runs-on) }}

    # in host:
    needs: choose-runner
    runs-on: ${{ fromJSON(needs.choose-runner.outputs.small) }}
```

In `ci.yml`, replace the keys from `needs` through `runs-on` in `tests` so
`cache_eviction` and individual `soundness_audit` shards use `small`
(`cloudlease-8c`), while `crates`, `xtask`, `cli`, `soundness`, and `check`
shards use `runs-on` (`cloudlease-16c`). Keep the existing runners for the other
jobs. Add `needs: choose-runner` to `test-plan`, `macos`, `windows` and `action`
so unrelated label changes skip them. For the aggregate `test`, add
`choose-runner` to its dependencies and use
`if: always() && needs.choose-runner.result == 'success'`.

```yaml
    needs: [test-plan, choose-runner]
    strategy:
      fail-fast: false
      matrix: ${{ fromJSON(needs.test-plan.outputs.matrix) }}
    runs-on: >-
      ${{ fromJSON(
            (matrix.part == 'cache_eviction' || matrix.part == 'soundness_audit') &&
            needs.choose-runner.outputs.small ||
            needs.choose-runner.outputs.runs-on
          ) }}
```

In `soundness-audit.yml`, replace the same keys in `shards`. Leave `plan` on
GitHub. For multi-shard work-stealing `cargo xtask audit-shards` batches, update
the `audit` output in `choose-runner` to `cloudlease-30c` (or `cloudlease-60c`
for a full-machine batch).

```yaml
    needs: [plan, choose-runner]
    strategy:
      fail-fast: false
      matrix: ${{ fromJSON(needs.plan.outputs.matrix) }}
    runs-on: ${{ fromJSON(needs.choose-runner.outputs.audit) }}
```

### Release

In `release.yml`, keep the existing `v*` push trigger, PR path filters and
required manual `tag` input. Add this sibling of `tag` under
`on.workflow_dispatch.inputs`.

```yaml
      use_cloudlease:
        description: Also build the published tag on Linux Spot
        type: boolean
        default: false
```

Add this job under `jobs`. The current workflow starts releases on a tag push.
The `release` clause also checks the version tag if you already use a release
event. Do not add a second publishing trigger.

```yaml
  choose-runner:
    runs-on: ubuntu-24.04
    permissions: {}
    outputs:
      runs-on: ${{ steps.pick.outputs.runs-on }}
    steps:
      - id: pick
        env:
          OPT_IN: >-
            ${{ github.repository == 'praveenperera/warpspec' &&
                github.actor == 'praveenperera' &&
                github.triggering_actor == 'praveenperera' &&
                ((github.event_name == 'workflow_dispatch' && inputs.use_cloudlease == true) ||
                 (vars.CLOUDLEASE_RELEASE_CI == 'true' &&
                  ((github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') &&
                    !github.event.deleted) ||
                   (github.event_name == 'release' && startsWith(github.event.release.tag_name, 'v'))))) }}
        run: |
          if [ "$OPT_IN" = true ]; then
            echo 'runs-on=["self-hosted","linux","cloudlease-16c"]' >> "$GITHUB_OUTPUT"
          else
            echo 'runs-on=["ubuntu-24.04"]' >> "$GITHUB_OUTPUT"
          fi
```

Move the Linux x86-64 row out of `upload-assets`. Keep the other rows on their
existing hosted images. Add `attach-linux` to the dependencies of
`publish-release` so it waits for the archive and checksum. Keep the Linux
glibc, library, spec and npm checks in the read-only build job before artifact
upload. Use `archive.tar.gz` as their archive path and replace `matrix.target`
in those checks with `x86_64-unknown-linux-gnu`. Install `jq` and Node.js on
the Spot VM before those checks.

```yaml
  build-linux:
    needs: [check-versions, choose-runner]
    if: github.event_name != 'workflow_dispatch' && needs.check-versions.outputs.tested-sha != ''
    runs-on: ${{ fromJSON(needs.choose-runner.outputs.runs-on) }}
    permissions: { contents: read }
    steps:
      - uses: actions/checkout@d23441a48e516b6c34aea4fa41551a30e30af803
        with:
          ref: ${{ needs.check-versions.outputs.tested-sha }}
          persist-credentials: false
      - uses: dtolnay/rust-toolchain@b725eda525362e7cf34af9a7243cac1e3f01a7ec
        with:
          toolchain: stable
          targets: x86_64-unknown-linux-gnu
      - uses: taiki-e/install-action@b80e2bb2635f28eb98b9fce1e2f0887e1535c6b2
        with:
          tool: cargo-zigbuild@0.24.0
      - uses: mlugg/setup-zig@d1434d08867e3ee9daa34448df10607b98908d29
        with:
          version: 0.17.0
          use-cache: false
      - run: |
          set -euo pipefail
          cargo zigbuild --locked --release --bin warpspec --target x86_64-unknown-linux-gnu.2.28
          tar -czf archive.tar.gz LICENSE THIRD_PARTY_LICENSES.md -C target/x86_64-unknown-linux-gnu/release warpspec
          sha256sum archive.tar.gz > archive.sha256
      - uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9
        with:
          name: linux-x64
          path: |
            archive.tar.gz
            archive.sha256
          if-no-files-found: error

  attach-linux:
    needs: [build-linux, create-release]
    if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')
    runs-on: ubuntu-24.04
    permissions: { contents: write }
    steps:
      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333
        with:
          name: linux-x64
      - env:
          GH_TOKEN: ${{ github.token }}
        run: |
          set -euo pipefail
          test "$(sha256sum archive.tar.gz)" = "$(cat archive.sha256)"
          asset="warpspec-$GITHUB_REF_NAME-x86_64-unknown-linux-gnu.tar.gz"
          mv archive.tar.gz "$asset"
          sha256sum "$asset" > "$asset.sha256"
          gh release upload "$GITHUB_REF_NAME" "$asset" "$asset.sha256" --repo "$GITHUB_REPOSITORY" --clobber
```

The checksum verifies that the archive arrived intact. The hosted job never runs the binary.
Use only reviewed tags.

Manual release runs republish npm and crates.io from an existing release and
skip `upload-assets`. Keep that guard. Add this read-only job under `jobs` for
the extra opt-in build. It uses the exact commit that passed `check-versions`.
It does not upload an archive or change the publish jobs. For a build without
republishing, dispatch CI instead.

```yaml
  manual-linux-build:
    needs: [check-versions, choose-runner]
    if: >-
      github.event_name == 'workflow_dispatch' &&
      fromJSON(needs.choose-runner.outputs.runs-on)[0] == 'self-hosted'
    runs-on: ${{ fromJSON(needs.choose-runner.outputs.runs-on) }}
    permissions:
      contents: read
    steps:
      - uses: actions/checkout@d23441a48e516b6c34aea4fa41551a30e30af803
        with:
          ref: ${{ needs.check-versions.outputs.tested-sha }}
          persist-credentials: false
      - uses: dtolnay/rust-toolchain@b725eda525362e7cf34af9a7243cac1e3f01a7ec
        with:
          toolchain: stable
      - run: cargo build --locked --release --bin warpspec
```

### Keep ordinary PRs fast

Warpspec normally skips the standalone audit on PRs. To keep this behavior for
unlabelled PRs, add this key to `plan` in `soundness-audit.yml`. The existing
`shards` dependency skips the matrix when the plan is skipped.

```yaml
    needs: choose-runner
    if: >-
      github.event_name != 'pull_request' ||
      contains(github.event.pull_request.labels.*.name, 'cloudlease-ci')
```

### Opt in and verify

As **praveenperera**, create the label once. Set `PR` to your same-repository
PR number. In the UI, use **Issues → Labels → New label**, then **Labels** on
the PR. Adding the label can start both CI and the standalone audit. They share
the same hourly limit.

```sh
repo=praveenperera/warpspec
gh label create cloudlease-ci --repo "$repo" --color 1D76DB --description "Opt in to Linux Spot runners"
gh pr edit "${PR:?Set the PR number}" --repo "$repo" --add-label cloudlease-ci
```

To opt out later, remove the label in the UI or run this command.

```sh
gh pr edit "${PR:?Set the PR number}" --repo praveenperera/warpspec --remove-label cloudlease-ci
```

For a manual test, select **Actions → CI → Run workflow** and check **Use Linux
Spot runners**, or run one of these commands after the workflow is on `master`.

```sh
gh workflow run ci.yml -R praveenperera/warpspec --ref master -f use_cloudlease=true -f run_soundness_audit=false
gh workflow run soundness-audit.yml -R praveenperera/warpspec --ref master -f use_cloudlease=true
```

Check the runner name and labels on the job page. In the App's recent deliveries,
check the queued and completed events. Use [machine inspection](README.md#inspection)
to confirm the run ended and its capacity returned. Run once without the box
checked to verify the hosted default.

For `v0.5.0`, first complete the normal release checks. In **Settings → Secrets
and variables → Actions → Variables**, create the repository variable
`CLOUDLEASE_RELEASE_CI` with value `true` just before pushing the reviewed tag.

```sh
gh variable set CLOUDLEASE_RELEASE_CI --repo praveenperera/warpspec --body true
gh variable get CLOUDLEASE_RELEASE_CI --repo praveenperera/warpspec
```

Push `v0.5.0` through the normal release process. The switch applies to every
matching tag while enabled. After the run, delete the variable in the same UI or
run the following command. An absent variable selects GitHub-hosted runners.

```sh
gh variable delete CLOUDLEASE_RELEASE_CI --repo praveenperera/warpspec
```
