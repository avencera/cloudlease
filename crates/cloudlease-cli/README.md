# cloudlease-cli

The `cloudlease` binary has three families of commands:

- `report` measures local Linux usage (`report usage`), lists saved checks (`report history`),
  suggests trial sizes (`report sizing`), and summarizes GitHub Actions Spot runner latency,
  cold start, Spot interruptions, retries, wasted compute, cache steps, and cost per successful
  job (`report github`, operator token).
  `status` diagnoses the binary,
  its config and both Workers, and `machines` reads the
  machines Worker (`apps/machines`): the classes a token may rent, its runs and, for the
  operator, accrued spend. Renting machines goes through `homebased pool`; cloudlease only
  shows what the Worker holds
- the queue operator commands (`cleanup`, `queue`, `worker` and `unit`) inspect and steer
  `apps/queue`: queue progress and controls, result export, workers and their logs, unit
  history, Vast.ai and Modal managed pools (`queue pools`) and their worker profiles
  (`queue profiles`), and resumable provider cleanup
- the operations commands (`stage`, `pull`, `scratch` and `deploy`) stage a run's outputs
  from an AWS machine into the staging bucket, pull a sealed run through CloudFront, mount
  build scratch on a machine and deploy the machines Worker behind a config guard. They need
  no other tool for staging or pulling: STS and the instance metadata service are built in,
  and [blob-beam](https://crates.io/crates/blob-beam) does the S3 uploads, the CloudFront
  downloads, the URL signature and the BLAKE3 hashing

## Install

### On the Mac mini or another operator host

From a checkout:

```sh
cargo install --locked --path crates/cloudlease-cli
```

That puts `cloudlease` in `~/.cargo/bin`. Run it again after pulling to update.

### On a machine

Each `cli-vX.Y.Z` tag publishes static Linux binaries, `cloudlease-x86_64-unknown-linux-musl`
and `cloudlease-aarch64-unknown-linux-musl`, with a `SHA256SUMS` file, as a public GitHub
release that downloads without a token. Pin a version and the digest of the binary for the
machine's architecture, and check it before running anything. Replace the placeholder with
the 64-character hex digest on this target's line of the release's `SHA256SUMS`, without the
file name:

```sh
set -eu
tag=cli-v0.5.0
target=x86_64-unknown-linux-musl   # or aarch64-unknown-linux-musl
sha256='<64-hex-sha256>'
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
curl -fsSL -o "$dir/cloudlease" \
  "https://github.com/avencera/cloudlease/releases/download/$tag/cloudlease-$target"
echo "$sha256  $dir/cloudlease" | sha256sum -c -
install -m 0755 "$dir/cloudlease" /usr/local/bin/cloudlease
```

The download lands in a private directory of its own, so nothing else on the machine can
swap the file between the check and the install.

Keep the digest literal in the job or boot data rather than fetching `SHA256SUMS` alongside
the binary, so a replaced release asset cannot swap what runs. A machine's boot mounts scratch
with its own embedded helper before this binary is installed (`infra/aws-machines/README.md`,
"Large scratch").

## Check CPU use during a job

Run `cloudlease report usage` on the Linux machine doing the work. It takes ten one-second
samples by default. Use `cloudlease report usage --seconds 30 --json` for a longer check.
Sampling starts only when you run the command. It saves one summary to the
current run if it can read the machine's private Cloudlease lease. Without
a lease file, the check stays local. The command needs no Worker configuration
and rejects `--config` and `--context`.

For a pool job or a GitHub Actions step, [install the binary](#on-a-machine)
and run the check in the same shell as a representative phase. For example,
use this block for a build that usually takes more than 30 seconds.

```sh
cloudlease report usage --seconds 30 >&2 &
sampler=$!
status=0
cargo build --release || status=$?
wait "$sampler" || true
exit "$status"
```

The report appears in the log when sampling ends. A short build leaves idle
time in the sample. Pick a shorter window in that case. Repeat during the
busiest phase before changing the machine size.

- **Busy CPUs** are equivalent fully busy logical CPUs across the host.
  The mean uses CPU time over the whole window. The p90 is the value at or
  below which at least 90% of samples fall. The peak is the busiest sample.
  I/O wait and time taken by the hypervisor (steal) are shown separately.
  If Linux moves time between idle and I/O wait and either counter drops,
  the check uses their combined time and marks the wait percentage unavailable.
- **Peak host RAM** is the largest sampled difference between total and
  available memory. Missing readings give an unavailable peak. Short spikes
  can fall between samples.
- Other jobs count too. On a shared host or in a container, check job limits
  before using host figures. The process parallelism estimate can differ
  from the host count. It does not change the host percentage.

For example, if a 64-CPU job averages 5 busy CPUs and stays below 8 for 90%
of samples, try a smaller class with enough RAM, storage and bandwidth.
Compare time and cost for the same work and outputs. A brief peak alone
does not tell you whether more CPUs save time.

### Save and read a check

The last line of the report shows the result. With `--json`, read
`history.status` alongside the measurement on stdout.

| Status | Meaning |
|---|---|
| `saved` | The service confirmed the lease and measurement. See `history.lease_id`. |
| `no_lease` | No lease file was present. The measurement stayed local. |
| `local` | You used `--no-save` to skip all lease access. |
| `unconfirmed` | The command could not read the lease or confirm the save. See `history.message`. |

By default, a completed measurement succeeds even if the save is unconfirmed.
Use `--save` to require confirmation. A missing lease or failed upload then
returns a nonzero exit code and leaves the measurement on stdout with status
`unconfirmed`. If the reply was lost, the run can already contain the check.

On a Cloudlease GitHub Actions runner, the runner account cannot read
`/etc/cloudlease/lease.json` directly. After you [install the verified
binary](#on-a-machine) as root, use this command in the build step to give
only the check access to the lease. The CLI never invokes sudo or changes
file permissions.

```sh
sudo -n /usr/local/bin/cloudlease report usage --seconds 30
```

To require a save and then look up the result, use these commands.

```sh
cloudlease report usage --seconds 30 --save
# later, on a host with machines read access
cloudlease report history --since 7d
```

Cloudflare keeps the latest 200 checks per run, across all its machines.
The listing includes the lease, receipt time, sample count, logical CPUs,
average, p90, peak and sampled peak RAM. In `machines runs --json`, see
`runs[].cpu_checks`. The saved CPU counts use thousandths of a CPU and RAM
uses MiB. Runs without saved checks omit this field. A check never renews
the lease, changes the machine size or sends an alert.

### Review history and size a job

On a host with machines read access, run either command with or without
`--json`. Both include released runs and default to the last seven days.
Use the same `--since` values as `machines runs --all`, such as `90m`, `24h`,
`7d`, `2w` or an RFC 3339 timestamp.

```sh
cloudlease report history --since 7d
cloudlease report sizing --since 7d --json
```

History groups checks by run and lease. The Worker receipt time
(`recorded_at`) must be between `since` and `as_of`, including both ends.
Both reports show how many runs answered and how many had checks. In JSON,
read `complete`, `unanswered` and `possibly_truncated_runs` before using
`leases[].checks`. A run at the 200-check limit can lack earlier checks.
Missing checks give no evidence about idle time.

Sizing adds `leases[].sizing`. Read the action and reason for each lease.

- `collect_more` means the evidence is insufficient. Save at least two
  separate checks of 30 seconds or longer on the same lease during busy
  phases. Every check must show CPU activity, a stable logical CPU count
  and a RAM peak. The CLI also holds back advice for incomplete lists,
  capped runs and checks that appear to overlap based on receipt times.
  Upload delays can affect that estimate.
- `retain` means peak CPU use plus 25% leaves no smaller whole CPU count.
  A brief spike can cause this result even with a low average.
- `try_smaller` gives a CPU count and minimum RAM in MiB. Each is the
  highest observed peak plus 25%, rounded up. For example, peaks of 4.1
  busy CPUs and 6,144 MiB on 16 CPUs give a trial of 6 CPUs and at least
  7,680 MiB. The highest window average and highest window p90 are
  separate evidence. Neither is a percentile for the whole job.

Only AWS Spot currently supplies CPU and RAM bounds in the class catalog.
The CLI can name a lower-priced class for the same app when its bounds
fit and its region, architecture, storage, network, lifetime and launch
requirements are compatible. The gp3 root disk must match or exceed the
current size, IOPS and throughput. If either class lacks performance data
in an older catalog, the CLI gives only numeric targets for that comparison.
A class can have more CPUs than the trial
minimum. Prices are current catalog rates. For GCP and other cases without
a verified match, check the numeric targets against provider specs and
job requirements, including disk, accelerators and provisioning.

Confirm that the checks cover the busiest phases. Host samples can miss
short spikes and include other jobs. Compare time, cost and output on the
same workload before changing a runner. No report resizes a machine.

## Status and machines

| Command | Does |
|---|---|
| `cloudlease status` | diagnoses the binary (version, commit, and whether the cloudlease checkout it runs in has moved past it), the config file and context, and both Workers; exits 0 whenever the diagnosis completes |
| `cloudlease machines classes [--provider <name>]` | lists the classes the token may rent: price per hour, `max_hours`, whether the class needs a raised hourly cap, its specs, and (for the operator) the apps that may use it, under the Worker's caps |
| `cloudlease machines runs [--all] [--since <time>]` | lists active runs, or with `--all` every run that may have had a machine since `<time>` (default 24h ago), with a warning naming any run that did not answer |
| `cloudlease machines spend [--since <time>]` | shows accrued spend per provider and per run since `<time>` (default 24h ago); needs the machines operator token |

`<time>` is an RFC 3339 time such as `2026-12-07T15:00:00Z` or a duration ago such as `90m`,
`24h`, `7d` or `2w`. `--provider` is `digitalocean`, `phoenixnap`, `latitude`, `aws` or `gcp`.

`runs` and `spend` show `ACCRUED`, the spend the caps count at each class's price, and beside
it `ACTUAL`, what EC2 bills for AWS Spot runs from each machine's pool price history
(`apps/machines/README.md`, "Actual AWS cost"). `ACTUAL` is `-` for other providers, and for
an AWS run or provider when any of its machines has no known price, such as when the Worker
may not read `ec2:DescribeSpotPriceHistory`; it is never a partial sum. `--json` carries the
report's `actual_accrued_usd` and `actual_per_hour_usd`, absent in the same cases.

`classes` and `runs` take the machines operator token or a client token; with both
configured the operator's is sent, since it sees every app. A client token sees only its
app's classes and runs. `spend` refuses a client-only config before sending anything.

`status --json` answers one object whose sections are tagged by `state`:

- `cli`: `version`, `git_sha`, `dirty`, and `staleness`: `current`, `stale` (with
  `binary_sha`, `head_sha` and `repo_root`), `not_in_repo` or `unknown`. A stale binary is
  rebuilt with `cargo install --locked --path crates/cloudlease-cli`
- `config`: `loaded`, `not_found` (only the environment applies) or `invalid` (with
  `error`), plus `origin`, `resolved_path`, `searched_paths`, `context` and
  `available_contexts`
- `machines`: `unconfigured` (`reason`), `misconfigured` (`error`), `unreachable`,
  `auth_failed` (`role`), `failing` (a report answered an error), `degraded` or `ready`.
  `ready` and `degraded` carry `auth_scope`, `worker_version`, `health`, `caps`,
  `class_count`, `providers`, `active_run_count`, `runs_complete` and `unusable_token`;
  `degraded` means the reports answered but the health report says a required setting is
  broken. Whenever a URL is set, `health` carries the unauthenticated `GET /v1/health` answer
- `queue`: `unconfigured`, `misconfigured`, `unreachable`, `auth_failed`, `failing`,
  `not_ready` (`GET /v1/ready` says the gateway lacks a setting, so nothing else is read;
  `role` and `unusable_token`) or `ready` (`role`, `worker_profile_count`,
  `worker_profiles_note`, `unusable_token`, and with the operator token
  `active_queue_count`, `unreadable_queue_count` and `queues_truncated`)

A token that is set but unusable (malformed, or an unreadable or shared token file) fails
only the commands that need it while the Worker's other token still works; `status` names it
in `unusable_token`. Neither the CLI's reads nor its queue commands follow redirects, so a
bearer token goes only to the configured URL.

Every listing's `--json` carries `scope` (such as `machines_classes`, `machines_runs`,
`machines_spend`, `queue_worker_profiles`, `queue_workers` or `queue_findings`),
`scope_description` and `endpoint`, and an empty listing's text says which Worker and scope
it covered. The machines listings keep the Worker's report fields, except that the report's
own `scope` (the token's role) is `auth_scope`.

## Queue operator commands

| Command | Does |
|---|---|
| `cloudlease queue create --request <json> --worker-token-file <file> [--label <text>]` | creates or confirms one external-worker queue with the admin token (`--label` also needs the operator token) |
| `cloudlease queue status <queue>` | shows progress and the queue's controls |
| `cloudlease queue scale <queue> --leases <count>` | sets the maximum number of active leases |
| `cloudlease queue findings <queue>` | lists completed retained results |
| `cloudlease queue export <queue> --output <dir> [--verify]` | exports every retained result, optionally checking each ordinal and digest |
| `cloudlease queue pause`, `resume`, `cancel --yes <queue>` | stops or resumes new claims, or cancels pending work |
| `cloudlease queue pools status <pool>`, `queue pools cancel <pool> --yes` | shows (operator or admin token) or drains (operator token) a Vast.ai or Modal managed pool |
| `cloudlease queue profiles list [--after <profile>]`, `queue profiles show <profile>` | shows the immutable worker profiles managed pools launch from (operator or admin token) |
| `cloudlease worker list <queue>`, `worker logs <worker> --queue <queue> [--follow]` | shows workers, the age of each GPU sample, and retained logs |
| `cloudlease unit inspect <unit> [--queue <queue>]` | shows a unit and its events |
| `cloudlease cleanup --plan <toml>` | waits for a queue, stops its exact provider instances and keeps its results |

They exit with a stable class: 0 success, 2 usage, 3 authentication, 4 not found,
5 conflict, 6 unavailable, 7 export verification and 8 internal; `machines` uses the same
classes.

## Configuration

`status`, `machines`, `queue`, `worker` and `unit` take `--config <path>`,
`--context <name>` and `--json` anywhere on the command line. The config file is
`--config`, else `CLOUDLEASE_CONFIG` (or `CLOUDECK_CONFIG`), else the first existing file of:

- Linux: `$XDG_CONFIG_HOME/cloudlease/config.toml` (`~/.config/cloudlease/config.toml` when
  `XDG_CONFIG_HOME` is unset), then `cloudeck/config.toml` beside it
- macOS: `~/Library/Application Support/cloudlease/config.toml`, then
  `$XDG_CONFIG_HOME/cloudlease/config.toml`, then `~/.config/cloudlease/config.toml`, then
  `~/Library/Application Support/cloudeck/config.toml`

No file is fine when the environment sets everything. Each Worker has its own table:

```toml
default_context = "lab"              # optional; --context or CLOUDLEASE_CONTEXT overrides it

[queue]                              # the queue Worker, apps/queue
api_base_url = "https://queue.example"
operator_token_file = "queue-operator.token"
admin_token_file = "queue-admin.token"     # only queue create needs it

[machines]                           # the machines Worker, apps/machines
api_base_url = "https://machines.example"
operator_token_file = "machines-operator.token"
client_token_file = "machines-client.token"

[contexts.lab.machines]              # replaces [machines] whole under context lab
api_base_url = "https://machines-lab.example"
client_token_file = "lab-client.token"
```

Each token is inline (`operator_token = "..."`) or in a file (`operator_token_file`,
relative to the config's directory), never both. A token file must be a regular file that
denies group and other access (mode 600); its surrounding whitespace is trimmed, and every
token is 32 to 256 visible ASCII bytes. A config holding any inline token must itself deny
group and other access. A context's `queue` or `machines` table replaces the top-level
table whole, and a context without one uses the top-level table. Unknown keys are refused,
and so is the old layout (`default_profile`, `[profiles.<name>]`, or a top-level
`api_base_url` or `operator_token`), with a message naming the new tables.

The environment overrides single values; an empty variable counts as unset:

| Variable | Overrides | Also read, in order |
|---|---|---|
| `CLOUDLEASE_CONFIG` | the config file | `CLOUDECK_CONFIG` |
| `CLOUDLEASE_CONTEXT` | `default_context` | |
| `CLOUDLEASE_QUEUE_URL` | `[queue] api_base_url` | `CLOUDLEASE_API_BASE_URL`, `CLOUDECK_API_BASE_URL` |
| `CLOUDLEASE_QUEUE_OPERATOR_TOKEN` | `[queue]` operator token | `CLOUDLEASE_OPERATOR_TOKEN`, `CLOUDECK_OPERATOR_TOKEN` |
| `CLOUDLEASE_QUEUE_ADMIN_TOKEN` | `[queue]` admin token | `CLOUDLEASE_ADMIN_TOKEN`, `CLOUDECK_ADMIN_TOKEN` |
| `CLOUDLEASE_MACHINES_URL` | `[machines] api_base_url` | |
| `CLOUDLEASE_MACHINES_OPERATOR_TOKEN` | `[machines]` operator token | |
| `CLOUDLEASE_MACHINES_CLIENT_TOKEN` | `[machines]` client token | |
| `CLOUDLEASE_CLEANUP_CONFIG` | `cleanup --plan` | `CLOUDECK_CLEANUP_CONFIG` |

`cleanup` reads its queue Worker URL from the plan and the operator token from
`CLOUDLEASE_QUEUE_OPERATOR_TOKEN` (or its older names). `--profile`, `CLOUDLEASE_PROFILE`,
`CLOUDECK_PROFILE` and the top-level `profile` and `pool` commands are gone: use
`--context`, `CLOUDLEASE_CONTEXT`, `queue profiles` and `queue pools`.

## Operations commands

| Command | Runs on | Does |
|---|---|---|
| `cloudlease stage put <file-or-dir> [<name>]` | machine | uploads a finished file, or every file of a directory, with its BLAKE3 hash, skipping each object already staged unchanged and resuming an interrupted multipart upload; over 24 GiB a file goes up as parts |
| `cloudlease stage has <name>` | machine | exits 0 when the name is staged in full, 1 when not |
| `cloudlease stage seal` | machine | writes the run's `BLAKE3SUMS` (and `ASSEMBLE`) and prints the manifest's BLAKE3 hash |
| `cloudlease stage watch [<flag>]` | machine | waits for EC2's Spot interruption notice, then creates the flag file |
| `cloudlease stage mint <run> <env-file>` | operator | writes one run's temporary staging credentials as an env file (mode 600; `-` for stdout) |
| `cloudlease pull <run> <out-dir>` | operator or pull host | pulls a sealed run, checking every file; rerun it to finish a failed pull |
| `cloudlease pull sign <run>` | operator | prints the signed query string that opens every object of the run |
| `cloudlease scratch [<mount>]` | machine, as root | stripes instance store into RAID 0, formats it ext4 and mounts it (default `/scratch`), or makes a directory on the root volume when there is none |
| `cloudlease deploy check <dir>` | operator | refuses a deploy directory Wrangler would read another config from |
| `cloudlease deploy deploy <dir> [--message <text>] [--tag <tag>]` | operator | checks, deploys that `wrangler.jsonc`, then verifies the new version |
| `cloudlease deploy verify <dir> <version-id>` | operator | compares a deployed version's vars and compatibility date with the file |

`cloudlease <command> --help` lists each command's arguments and environment. Every failure,
a usage error included, exits 1 with one line on stderr, as the scripts they replaced did, and
`stage has` exits 1 for a name not staged in full. They refuse `--config`, `--context` and
`--json`, which only the Worker commands read.

`stage put` takes `--force` (upload even objects that match), `--concurrency`, `--part-size`,
`--upload-memory`, `--max-open-uploads`, `--small-streams`, `--hash-ahead` and
`--state-dir`. `pull` takes `--no-verify` (skip each file's hash, so a file already in place
is kept when its size matches, and a joined file whenever it exists; the manifests are still
checked), `--keep-parts` (keep the parts of each file this pull joins; a joined file already
in place that checks out needs `--force` to get them back), `--force` (download every file
again), `--small-streams`, `--connections`, `--signed-query-file` (a query `pull sign`
printed, so the pull host needs no private key) and `--write-mode direct|buffered`.

`deploy` also refuses a shell that sets `CLOUDFLARE_ENV` or `WRANGLER_CI_OVERRIDE_NAME`, or a
`.env` or `.env.local` in the working directory that sets one, since Wrangler would then deploy
another environment or Worker than `wrangler.jsonc` names.
`infra/aws-staging/README.md` covers staging and pulling in full, and `apps/machines/README.md`
("Deploy") the deploy guard.

## Operations environment

| Variable | Read by | Default |
|---|---|---|
| `STAGE_BUCKET`, `STAGE_RUN` and the `AWS_*` credentials | `stage put`, `has`, `seal` | required; `stage mint` writes them with `STAGE_REGION` and `STAGE_PREFIX` |
| `STAGE_REGION` | `stage put`, `has`, `seal` | `us-east-1` |
| `STAGE_PREFIX` | `stage`, `pull`, `pull sign` | `staging/` |
| `STAGE_PART_BYTES` | `stage put`, `has`, `seal` | `25769803776` (24 GiB): a larger file is staged as `<name>.part-NNNN` objects of this size |
| `STAGE_CONCURRENCY` | `stage put`, `has`, `seal` | `32` requests in flight across every object of one command |
| `STAGE_CHUNK_BYTES` | `stage put` | `134217728` (128 MiB) per multipart part, from 5 MiB to 5 GiB; a huge object takes larger parts to stay within 10,000 |
| `STAGE_UPLOAD_MEMORY` | `stage put` | `4294967296` (4 GiB) of part buffers |
| `STAGE_STATE_DIR` | `stage put` | `$XDG_STATE_HOME/cloudlease/stage-uploads`, else `$HOME/.local/state/cloudlease/stage-uploads`: where multipart upload journals live, so a rerun with the same directory resumes (one without it starts over) |
| `STAGE_BUCKET`, `STAGE_REGION`, `STAGE_PREFIX`, `STAGE_VPC_ENDPOINT` | `stage mint` | required; Terraform's `mint_env` output |
| `STAGE_HOURS` | `stage mint` | `12`, from 1 to 36 |
| `STAGE_DOMAIN`, `STAGE_KEY_PAIR_ID`, `STAGE_PRIVATE_KEY` | `pull`, `pull sign` | required; Terraform's `pull_env` output and the signer's key file. `pull` needs no key pair or key when given a signed query |
| `STAGE_SIGNED_QUERY` | `pull` | unset; a query `pull sign` printed, used instead of signing (`--signed-query-file` reads one from a file) |
| `STAGE_SUMS_BLAKE3` | `pull` | unset; the hash `stage seal` printed, checked against the manifest |
| `STAGE_URL_HOURS` | `pull`, `pull sign` | `6`, from 1 to 168 |
| `STAGE_JOBS` | `pull` | `8` objects at once |
| `STAGE_RANGE_JOBS` | `pull` | `4` byte ranges of one object at once; `1` fetches one range at a time |
| `STAGE_RANGE_BYTES` | `pull` | `67108864` (64 MiB) per range, at least `1024` |
| `STAGE_CONNECTIONS` | `pull` | `STAGE_JOBS` × `STAGE_RANGE_JOBS` requests in flight at once |
| `WRANGLER` | `deploy` | `npx wrangler` |

An empty variable counts as unset.

## Releases

Pushing a `cli-vX.Y.Z` tag runs `.github/workflows/release.yml`: it builds both musl targets
on native runners with the `dist` profile, checks each binary is static and reports the
tag's version and commit (`cloudlease X.Y.Z (<12-hex commit>)`, never `-dirty`), and
publishes them with `SHA256SUMS`. Bump `version` in the workspace
`Cargo.toml` to match before tagging. To try the builds first, run the workflow by hand on a
branch (`gh workflow run release.yml --ref <branch>`): it builds and checks both binaries and
uploads them as workflow artifacts, but checks no tag and publishes nothing.

## Tests

`just test` runs the unit tests in `src/` (the queue operator commands, the config layout
and search order, macOS's included), `tests/cli_api.rs` (`status`, `machines`,
`queue profiles`, contexts, token files and `--version` against fake Workers),
`tests/staging.rs`
(mint, stage and pull against a fake STS, a fake S3 that checks CRC-64/NVME and lists
multipart parts, and a fake CloudFront origin that checks the signature), `tests/deploy.rs` (the
deploy guard against a fake Wrangler) and `tests/scratch.rs` (the disk choice, and the mount
against fake `lsblk`, `mdadm` and `mkfs.ext4`). None touches an AWS or Cloudflare account or
needs root.
