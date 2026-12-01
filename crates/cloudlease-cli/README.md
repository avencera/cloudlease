# cloudlease-cli

The `cloudlease` binary: it stages a run's outputs from an AWS machine into the staging bucket,
pulls a sealed run through CloudFront, mounts build scratch on a machine and deploys the
machines Worker behind a config guard. It needs no other tool for staging or pulling: S3, STS,
the instance metadata service and BLAKE3 hashing are all built in.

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
the binary, so a replaced release asset cannot swap what runs. `infra/aws-machines/README.md`
("Large scratch") shows the same steps as boot commands.

## Commands

| Command | Runs on | Does |
|---|---|---|
| `cloudlease stage put <file> [<name>]` | machine | uploads a finished output with its BLAKE3 hash, skipping one already staged unchanged; over 24 GiB it goes up as parts |
| `cloudlease stage has <name>` | machine | exits 0 when the name is staged in full, 1 when not |
| `cloudlease stage seal` | machine | writes the run's `BLAKE3SUMS` (and `ASSEMBLE`) and prints the manifest's BLAKE3 hash |
| `cloudlease stage watch [<flag>]` | machine | waits for EC2's Spot interruption notice, then creates the flag file |
| `cloudlease stage mint <run> <env-file>` | operator | writes one run's temporary staging credentials as an env file (mode 600; `-` for stdout) |
| `cloudlease pull <run> <out-dir>` | operator | pulls a sealed run, checking every file; rerun it to finish a failed pull |
| `cloudlease pull sign <run>` | operator | prints the signed query string that opens every object of the run |
| `cloudlease scratch [<mount>]` | machine, as root | stripes instance store into RAID 0, formats it ext4 and mounts it (default `/scratch`), or makes a directory on the root volume when there is none |
| `cloudlease deploy check <dir>` | operator | refuses a deploy directory Wrangler would read another config from |
| `cloudlease deploy deploy <dir> [--message <text>] [--tag <tag>]` | operator | checks, deploys that `wrangler.jsonc`, then verifies the new version |
| `cloudlease deploy verify <dir> <version-id>` | operator | compares a deployed version's vars and compatibility date with the file |

`cloudlease <command> --help` lists each command's arguments and environment.
`infra/aws-staging/README.md` covers staging and pulling in full, and `apps/machines/README.md`
("Deploy") the deploy guard.

## Environment

| Variable | Read by | Default |
|---|---|---|
| `STAGE_BUCKET`, `STAGE_RUN` and the `AWS_*` credentials | `stage put`, `has`, `seal` | required; `stage mint` writes them with `STAGE_REGION` and `STAGE_PREFIX` |
| `STAGE_REGION` | `stage put`, `has`, `seal` | `us-east-1` |
| `STAGE_PREFIX` | `stage`, `pull`, `pull sign` | `staging/` |
| `STAGE_CONCURRENCY` | `stage put` | `32` multipart uploads in flight per object |
| `STAGE_BUCKET`, `STAGE_REGION`, `STAGE_PREFIX`, `STAGE_VPC_ENDPOINT` | `stage mint` | required; Terraform's `mint_env` output |
| `STAGE_HOURS` | `stage mint` | `12`, from 1 to 36 |
| `STAGE_DOMAIN`, `STAGE_KEY_PAIR_ID`, `STAGE_PRIVATE_KEY` | `pull`, `pull sign` | required; Terraform's `pull_env` output and the signer's key file |
| `STAGE_SUMS_BLAKE3` | `pull` | unset; the hash `stage seal` printed, checked against the manifest |
| `STAGE_URL_HOURS` | `pull`, `pull sign` | `6`, from 1 to 168 |
| `STAGE_JOBS` | `pull` | `8` objects at once |
| `STAGE_RANGE_JOBS` | `pull` | `4` byte ranges of one object at once; `1` downloads each object as one stream |
| `STAGE_RANGE_BYTES` | `pull` | `67108864` (64 MiB) per range, at least `1024` |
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

`just test` runs `tests/staging.rs` (mint, stage and pull against a fake STS, S3 and
CloudFront origin), `tests/deploy.rs` (the deploy guard against a fake Wrangler) and
`tests/scratch.rs` (the disk choice, and the mount against fake `lsblk`, `mdadm` and
`mkfs.ext4`). None touches an AWS or Cloudflare account or needs root.
