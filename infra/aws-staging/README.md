# Staging outputs through S3 and CloudFront

This Terraform configuration lets AWS machines stage a run's outputs in a private S3 bucket in
their own region, and lets `code` (or any host holding the signing key) pull them through
Amazon CloudFront. Data out of AWS then counts against CloudFront's always-free 1 TB a month
instead of EC2's $0.09 per GB after the account's free 100 GB:

- EC2 to S3 in the same region: free
- S3 to CloudFront (origin fetches): free
- CloudFront to the internet, pay-as-you-go: the first 1 TB and 10 million requests a month
  free, for the whole AWS Organization, then about $0.085 per GB in North America

The always-free 1 TB applies only to a distribution billed pay-as-you-go, which is what
Terraform creates. Never subscribe this distribution to a CloudFront flat-rate pricing plan:
the free flat-rate plan caps transfer at 100 GB a month.

It needs `infra/aws-machines` applied first, and changes nothing there: no IAM user, role,
boundary or launch template, and the machines Worker's key gains nothing. Machines stage with
temporary credentials that `cloudlease stage mint` makes for one run at a time.

## What it creates

- one S3 bucket, `cloudlease-staging-<account>-<region>`:
  - every public access block on, ACLs disabled (bucket owner owns every object), SSE-S3
    encryption, versioning off
  - a lifecycle rule that deletes every object 7 days after it was written
    (`expiration_days`) and aborts a multipart upload 1 day after it began, so outputs nobody
    pulled, and parts a lost machine left, never bill for long
  - a bucket policy that lets only this distribution read, and refuses any request without TLS
- one S3 gateway endpoint in the machines VPC, on its route table: the machines' S3 traffic
  goes over it instead of their public addresses. It is free, and a run's credentials work
  only through it. Its policy is AWS's default full access, since a machine already reaches
  any bucket over its internet route
- one CloudFront distribution, pay-as-you-go, `PriceClass_100`, HTTPS only, `GET` and `HEAD`
  only, caching disabled (every pull is a one-off, and range requests pass to S3), and only
  URLs signed by the trusted key group are served
- one origin access control, so CloudFront reads the bucket with SigV4 and the bucket names
  only this distribution
- one CloudFront public key and a key group holding it. The private key is made with
  `openssl` and never enters Terraform state

## Who may do what

| Who | May | Where |
| --- | --- | --- |
| one run's credentials, through the machines VPC's S3 endpoint only | `PutObject`, `GetObject`, `DeleteObject`, `AbortMultipartUpload`, `ListMultipartUploadParts` | objects under `staging/<run>/` |
| the same | `ListBucket` with a prefix under `staging/<run>/` | the bucket |
| this distribution (`AWS:SourceArn`) | `GetObject` | objects under `staging/` |
| anyone without TLS | nothing (explicit deny) | the bucket |

Machines hold no standing AWS credentials. Before a run, `cloudlease stage mint` (on the Mac mini, as its
default profile) calls `GetFederationToken` with a session policy that is the first two rows
above, for 12 hours by default (at most 36). The credentials are the default profile's
permissions cut down to that policy, and they reach the pool's machines in homebased's
`--env-file`, which travels over homebased's own connection and never through cloudlease, the
instance's user data or its metadata service. So:

- A copy taken off a machine works only from inside the machines VPC, only on that run's
  prefix, and only until it expires.
- One run cannot read, list or overwrite another run's outputs.
- The machines Worker's key gains nothing: an instance it launches gets no credentials, and
  without them the bucket refuses it.
- No IAM changes: no user, role, instance profile or `iam:PassRole`, so the Worker's boundary
  stays EC2 only and nothing needs `infraops-admin`.

Signed requests are needed anyway: S3 refuses anonymous multipart uploads, and every upload
over 8 MiB is multipart.

Reads and listing are there so a replacement Spot machine can see what an interrupted one
already staged and carry on, listing an upload's parts so a rerun resumes a multipart upload
instead of sending every part again, and deletes so a restaged file can drop parts it no
longer has. Resuming a multipart upload needs the journal `put` keeps in `STAGE_STATE_DIR`,
since the session cannot list a bucket's uploads to find it: a rerun on the same machine
resumes, while a replacement machine without that journal starts the file's upload over.
The lifecycle rule removes everything else, including a multipart upload nobody resumed.

A machine of the run can still overwrite that run's objects, so nothing in the bucket is
trusted on its own: `cloudlease stage seal` prints the BLAKE3 hash of the run's `BLAKE3SUMS`,
the job reports it through its own channel (its homebased output, say), and `cloudlease pull`
checks the
manifest against it when `STAGE_SUMS_BLAKE3` is set and every file against the manifest
always.

## Limits

- **Object size.** CloudFront caches GET responses up to 50 GB. `cloudlease stage put`
  splits a file over 24 GiB into `<name>.part-0000`, `-0001`, … read straight from the file
  (no extra disk), so no object comes near that;
  `cloudlease pull` joins and checks them. Staging shards as they finish keeps every object small anyway.
- **Same region.** The bucket must be in the machines' region; a cross-region upload is paid
  transfer and would not pass through the gateway endpoint.
- **1 TB a month.** Past it CloudFront bills about $0.085 per GB. The allowance is shared by
  the AWS Organization and resets on the first of each month (UTC). Check the month's
  CloudFront usage in Cost Explorer or the CloudFront usage report before a pull that might
  pass it.
- **Storage.** About $0.023 per GB-month while objects wait: 180 GB for a day costs about
  $0.14, and the lifecycle rule bounds it at 7 days.

## Apply

Run on the Mac mini (`main`) in `~/code/cloudlease/infra/aws-staging`, with the default
profile, `local-automation`: its `PowerUserAccess` covers S3, CloudFront and the VPC endpoint,
and nothing here touches IAM, so no administrator is needed.

```sh
# the signer key, kept on the host that pulls; only the public half goes to AWS
install -d -m 700 ~/.config/cloudlease
openssl genrsa -out ~/.config/cloudlease/staging-signer.key 2048
chmod 600 ~/.config/cloudlease/staging-signer.key
openssl rsa -pubout -in ~/.config/cloudlease/staging-signer.key \
  -out ~/.config/cloudlease/staging-signer.pub.pem

terraform -chdir=../aws-machines output -json staging_network
cp terraform.tfvars.example terraform.tfvars   # account, region, VPC, route table, public key
terraform init
terraform plan -out=staging.plan               # read it: only adds
terraform apply staging.plan                   # the distribution takes a few minutes
terraform output -json mint_env
terraform output -json pull_env
```

The signer key may be made on the pulling host instead (`code`) and only its public half copied
to `main` for the apply; the private half never needs to leave the host that pulls.

Check afterwards that the distribution bills pay-as-you-go: in the CloudFront console its
pricing plan shows as pay-as-you-go, with no flat-rate plan attached.

To rotate the signer, make a new key pair, point `signer_public_key_file` at it and apply: the
new public key is created and trusted before the old one is removed.

## Credentials for a run

Install the CLI on the Mac mini from a checkout (`cargo install --locked --path
crates/cloudlease-cli` puts `cloudlease` in `~/.cargo/bin`). Then, with the default profile and
`mint_env`'s four variables exported:

```sh
cloudlease stage mint "$RUN" ~/.config/cloudlease/stage-"$RUN".env   # mode 600
```

or from `code`, so the credentials go straight into a file there:

```sh
(umask 077; ssh main "STAGE_BUCKET=… STAGE_REGION=us-east-1 STAGE_PREFIX=staging/ \
  STAGE_VPC_ENDPOINT=vpce-… ~/.cargo/bin/cloudlease stage mint $RUN -" \
  >~/.config/cloudlease/stage-"$RUN".env)
```

`STAGE_HOURS` sets how long the credentials last: 12 hours by default, 1 to 36.

The file holds `STAGE_BUCKET`, `STAGE_REGION`, `STAGE_PREFIX`, `STAGE_RUN` and the temporary
`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`. Give it to the pool:
`homebased pool create … --env-file ~/.config/cloudlease/stage-"$RUN".env`. Delete it after
the run; the credentials expire on their own.

## Hashing with BLAKE3

Every hash a run carries is BLAKE3, computed inside `cloudlease` by blob-beam: object
metadata, the `BLAKE3SUMS` manifest, `ASSEMBLE` and the hash `seal` prints. No hash ever maps
a file: blake3 is built without its `mmap` feature. On the machine, `stage put` hashes each
object on several cores before sending it, running up to `--hash-ahead` bytes (4 GiB) ahead
of the upload, so hashing overlaps the transfer. `pull` checks each file's hash before it
moves into place.

Every upload also carries a full-object CRC-64/NVME checksum, which S3 checks on arrival and
keeps with the object. A rerun of `put` skips an object only when its size, CRC-64/NVME and
metadata all match the local file; an object an older upload left without a CRC is sent
again once.

The formats, for any other client that stages or pulls a run (`spark-fetch pull-stage` reads
the same ones):

- every object `put` writes carries `blake3=<64 hex>` metadata, the hash of its bytes; a part
  of a split file also carries `whole-blake3=<64 hex>` (the whole file's) and
  `whole-parts=<N>`
- `BLAKE3SUMS` has one `<64 hex>  <name>` line per object, sorted by name with `LC_ALL=C`,
  `ASSEMBLE` among them when the run has split files. It is written last; its presence is the
  seal
- `ASSEMBLE` has one `<64 hex>  <name>  <parts>` line per split file: the joined file's hash and
  how many `<name>.part-NNNN` objects make it

## Staging from a machine

`cloudlease` needs nothing else on the machine: it talks to S3 and the instance metadata
itself. Install a pinned release with its sha256 checked, as the [CLI's
README](../../crates/cloudlease-cli/README.md#on-a-machine) shows, and run a loop like this,
with the env file's variables in the environment:

```sh
#!/usr/bin/env bash
set -euo pipefail   # any failed build or upload stops the job before rm or seal

cloudlease stage watch /run/cloudlease-interrupted &   # flags EC2's two-minute Spot notice
for shard in $(shards_to_build); do
  cloudlease stage has "$shard" && continue            # staged before an interruption
  if [[ -e /run/cloudlease-interrupted ]]; then
    echo "Spot notice: waiting for EC2 to take the machine" >&2
    sleep infinity                                     # an exit is final: homebased reruns
  fi                                                   # only a job whose machine was lost
  build "$shard" >"/scratch/out/$shard"
  cloudlease stage put "/scratch/out/$shard" "$shard"
  rm "/scratch/out/$shard"                             # only once its upload succeeded
done
for shard in $(shards_to_build); do cloudlease stage has "$shard"; done   # every shard, or fail
cloudlease stage seal                                  # prints the BLAKE3 hash to report
```

- `put` uploads a finished file with its BLAKE3 hash in the object's metadata, and skips one
  already staged unchanged, so a replacement machine can rerun the same loop. Up to 8 MiB a
  file goes up as one request; past it, as a multipart upload of 128 MiB parts
  (`STAGE_CHUNK_BYTES`), with 32 requests in flight across every object of the command
  (`STAGE_CONCURRENCY`) in at most 4 GiB of part buffers (`STAGE_UPLOAD_MEMORY`). A journal
  under `~/.local/state/cloudlease/stage-uploads` (`STAGE_STATE_DIR`) records each part S3
  acknowledges, so a rerun after a crash checks those parts with `ListParts` and sends only
  the rest. A symlink stages its target. A directory stages every file under it as
  `<name>/<relative path>`, or its relative path alone with no name, on one shared scheduler.
  A file over 24 GiB goes up as parts, each read from the file by exact byte range. A
  restaged file first drops the parts (or the whole object) it no longer has, so a machine
  stopped partway never leaves a name that `has` accepts and `seal` rejects. `--force` uploads
  even what matches.
- `has` answers whether a name is staged in full: the object, or every part of one file.
- `seal` lists the run, checks every split file's parts are all there and from one file,
  writes `BLAKE3SUMS` (and `ASSEMBLE` for split files) last, and prints the manifest's
  BLAKE3 hash. Seal only once every shard is staged; `pull` takes a run without
  `BLAKE3SUMS` as not finished.
- `watch` polls the instance metadata (IMDSv2) for `spot/instance-action` every 5 seconds and
  creates its flag file once EC2 posts the notice. In the two minutes left, let the upload in
  flight finish, start no new shard, and wait rather than exit: homebased reruns a job on a
  replacement machine (`--job-retries`) only when its machine is lost, and takes a job that
  exits, even with an error, as finished. The replacement skips every shard already staged.

Names are `/`-separated segments of letters, digits, `.`, `_` and `-`; `BLAKE3SUMS`,
`ASSEMBLE`, names ending in `.part-NNNN`, `.cloudlease-pull.lock` (where `pull` holds its lock),
names under `.pull` and names with a segment ending in a download working file's suffix
(`.blob-beam.part`, `.blob-beam.state.json`, `.blob-beam.state.json.tmp` or
`.blob-beam.partial`) are reserved, the last three in any case. Each segment is at most 255
bytes and the last at most 220, so a split file's part and its working files still fit in a
file name. `put` and `seal` refuse a run
where a name is also another's directory or two names or directories differ only in case,
since `pull` could not land both. A run's objects live under
`staging/<run>/<name>`.

## Pulling to `code`

```sh
export STAGE_DOMAIN=d111111abcdef8.cloudfront.net STAGE_KEY_PAIR_ID=K2JCJMDEHXQW5F
export STAGE_PRIVATE_KEY=~/.config/cloudlease/staging-signer.key
export STAGE_SUMS_BLAKE3=<what stage seal printed>

cloudlease pull "$RUN" /data/pmc-pack
```

It signs one custom policy covering `https://<domain>/staging/<run>/*` for 6 hours
(`STAGE_URL_HOURS`) with SHA-256 (CloudFront's signature algorithm), fetches `BLAKE3SUMS`,
refuses names that would leave the output directory, nest inside one another, differ only in
case (directories too: `Data/a` and `data/b`), take a reserved name, or have a segment over
255 bytes or a last segment over 230 (room for its working files), and
caps each manifest at 64 MiB and 500,000 lines. Nothing is written before those checks pass.
It fetches both manifests on every pull, checks `ASSEMBLE` against its line in `BLAKE3SUMS`
before it lands, and writes both into the output directory, then downloads 8 large
objects at a time (`STAGE_JOBS`) beside 64 small ones (4 MiB or less, `--small-streams`),
each into `<name>.blob-beam.part` beside its destination, and moves each into place only once
its BLAKE3 hash matches. A split file is written straight into place from its parts and
checked whole; `--keep-parts` keeps the parts beside it. It follows no symlink inside the
output directory. A rerun skips every file already in the output that matches the manifest
and replaces any that does not, so a failed or interrupted pull is finished by running it
again; `--force` downloads everything again. One pull at a time holds
`<out-dir>/.cloudlease-pull.lock`; another pull into the same directory fails at once.

CloudFront caps what one connection carries, so each object larger than 4 MiB downloads as
`STAGE_RANGE_JOBS` (4) byte ranges of up to `STAGE_RANGE_BYTES` (67108864, 64 MiB) at once,
each written at its offset; `STAGE_RANGE_BYTES` is at least 1024. `<name>.blob-beam.state.json`
records the finished ranges, so a rerun fetches only the rest. `STAGE_RANGE_JOBS=1` fetches
one range at a time. An origin that does not serve ranges gets each object whole. At
most `STAGE_CONNECTIONS` requests are in flight at once (`STAGE_JOBS` × `STAGE_RANGE_JOBS` by
default). `--no-verify` skips each file's hash, still checking `BLAKE3SUMS` against
`STAGE_SUMS_BLAKE3` and `ASSEMBLE` against `BLAKE3SUMS`; a file already at its destination
is then kept when its size matches the object's, and a joined file whenever it exists, so
add `--force` to replace them. `--keep-parts` keeps the parts of each file the pull joins; a
joined file already in place that checks out is not joined again, so its parts come back
only with `--force` as well.

To pull on a host without the private key, sign on a host that has it with
`cloudlease pull sign "$RUN"`, copy the query it prints to the pull host, and pull with it in
`STAGE_SIGNED_QUERY` or a file named by `--signed-query-file`; `STAGE_KEY_PAIR_ID` and
`STAGE_PRIVATE_KEY` are then not needed. The query expires like any other, after
`STAGE_URL_HOURS`.

`cloudlease pull sign <run>` prints the signed query string alone, to append to
`https://<domain>/staging/<run>/<name>?` for `curl` or a browser.

## Tests

`crates/cloudlease-cli/tests/staging.rs` (part of `just test`) mints a run's credentials
against a fake STS and checks their session policy, stages the run into a fake S3 that checks
and keeps each object's CRC-64/NVME, pulls it from a local HTTP server that checks the
signature, and checks the round trip of files and directories, the BLAKE3 metadata, manifest
and `ASSEMBLE`, the split and join, restaging, skipping matching objects and resending legacy
ones, a killed multipart upload resuming, ranged downloads through failures, reruns over
damaged files, the pull flags, a signed query without a key, the pull lock, refusal of
tampered objects, a wrong manifest, a wrongly joined file, a symlinked file, colliding names
and an unsealed run, and that the URL signature verifies with the public key and matches a
fixed fixture byte for byte.
It touches no AWS account. What only a live apply can confirm is listed under the deploy
runbook's staging test.
