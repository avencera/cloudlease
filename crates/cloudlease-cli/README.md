# cloudlease-cli

The `cloudlease` binary has two families of commands:

- the queue operator commands (`cleanup`, `queue`, `worker`, `unit`, `pool` and `profile`)
  inspect and steer `apps/queue`: queue progress and controls, result export, workers and
  their logs, unit history, managed pools and worker profiles, and resumable provider
  cleanup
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
tag=cli-v0.1.0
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

## Queue operator commands

| Command | Does |
|---|---|
| `cloudlease queue create --request <json> --worker-token-file <file> [--label <text>]` | creates or confirms one external-worker queue |
| `cloudlease queue status <queue>` | shows progress and the queue's controls |
| `cloudlease queue scale <queue> --leases <count>` | sets the maximum number of active leases |
| `cloudlease queue findings <queue>` | lists completed retained results |
| `cloudlease queue export <queue> --output <dir> [--verify]` | exports every retained result, optionally checking each ordinal and digest |
| `cloudlease queue pause`, `resume`, `cancel --yes <queue>` | stops or resumes new claims, or cancels pending work |
| `cloudlease worker list <queue>`, `worker logs <worker> --queue <queue> [--follow]` | shows workers and their retained log tail |
| `cloudlease unit inspect <unit> [--queue <queue>]` | shows a unit and its events |
| `cloudlease pool status <pool>`, `pool cancel <pool> --yes` | shows or drains a managed pool |
| `cloudlease profile list`, `profile show <profile>` | shows the immutable worker profiles |
| `cloudlease cleanup --plan <toml>` | waits for a queue, stops its exact provider instances and keeps its results |

They take `--config <path>`, `--profile <name>` and `--json` anywhere on the command line.
The profile comes from `config.toml` in the `cloudlease` config directory
(`~/.config/cloudlease/config.toml` on Linux), with `api_base_url` and `operator_token` per
`[profiles.<name>]` table, or from `CLOUDLEASE_CONFIG`, `CLOUDLEASE_PROFILE`,
`CLOUDLEASE_API_BASE_URL`, `CLOUDLEASE_ADMIN_TOKEN` and `CLOUDLEASE_OPERATOR_TOKEN`; each
falls back to its `CLOUDECK_*` name. A config holding a token must deny group and other
access. They exit with a stable class: 0 success, 2 usage, 3 authentication, 4 not found,
5 conflict, 6 unavailable, 7 export verification and 8 internal.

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
`stage has` exits 1 for a name not staged in full. They refuse `--config`, `--profile` and
`--json`, which only the queue operator commands read.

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
tag's version, and publishes them with `SHA256SUMS`. Bump `version` in the workspace
`Cargo.toml` to match before tagging. To try the builds first, run the workflow by hand on a
branch (`gh workflow run release.yml --ref <branch>`): it builds and checks both binaries and
uploads them as workflow artifacts, but checks no tag and publishes nothing.

## Tests

`just test` runs the queue operator commands' unit tests in `src/lib.rs`, `tests/staging.rs`
(mint, stage and pull against a fake STS, a fake S3 that checks CRC-64/NVME and lists
multipart parts, and a fake CloudFront origin that checks the signature), `tests/deploy.rs` (the
deploy guard against a fake Wrangler) and `tests/scratch.rs` (the disk choice, and the mount
against fake `lsblk`, `mdadm` and `mkfs.ext4`). None touches an AWS or Cloudflare account or
needs root.
