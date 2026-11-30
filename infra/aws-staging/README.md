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
boundary or launch template, and the machines Worker's key gains nothing.

## What it creates

- one S3 bucket, `cloudlease-staging-<account>-<region>` by default:
  - every public access block on, ACLs disabled (bucket owner owns every object), SSE-S3
    encryption, versioning off
  - a lifecycle rule that deletes every object 7 days after it was written
    (`expiration_days`) and aborts a multipart upload 1 day after it began, so outputs nobody
    pulled, and parts a lost machine left, never bill for long
  - a bucket policy, below, that also refuses any request without TLS
- one S3 gateway endpoint in the machines VPC, on its route table: the machines' S3 traffic
  goes over it instead of their public addresses. It is free, and it is what the bucket
  policy trusts. Its policy is AWS's default full access, since a machine already reaches any
  bucket over its internet route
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
| a request through the machines VPC's S3 endpoint | `PutObject`, `GetObject`, `AbortMultipartUpload`, `ListMultipartUploadParts` | objects under `staging/` |
| the same | `ListBucket` with a prefix under `staging/` | the bucket |
| this distribution (`AWS:SourceArn`) | `GetObject` | objects under `staging/` |
| anyone without TLS | nothing (explicit deny) | the bucket |

Nothing may delete an object or touch the bucket's settings except the account's own
administrators; the lifecycle rule does the deleting.

Machines have no AWS credentials, and none are added. Their requests are unsigned, and the
bucket policy grants them to any principal whose request arrives through the endpoint
(`aws:SourceVpce`). Only an instance in the machines VPC can send a request through it, and
S3 counts a grant pinned to one endpoint as non-public, so the public access block still holds
(S3 refuses a public policy outright, so an apply would fail rather than expose the bucket).
This is narrower than an instance profile in one way and wider in another:

- There is no key to steal. Role credentials read from a machine's metadata service work from
  anywhere; an unsigned grant works only from inside the VPC.
- Every machine in the VPC may stage, read and list under `staging/`, not just those of one
  class. Every machine runs a client's own jobs, and the staging bucket holds nothing else, so
  this costs nothing an instance profile on every class would not.
- No `iam:PassRole`: an instance profile would need the Worker's boundary, which denies every
  call outside EC2 and KMS, widened by an administrator in `infra/aws-operator`, and a second
  launch template.

Reads and listing are there so a replacement Spot machine can see what an interrupted one
already staged and carry on, rather than staging everything again.

A machine can still overwrite a staged object, so nothing in the bucket is trusted on its own:
`stage.sh seal` prints the BLAKE3 hash of the run's `BLAKE3SUMS`, the job reports it through
its own channel (its homebased output, say), and `pull.sh` checks the manifest against it when
`STAGE_SUMS_BLAKE3` is set and every file against the manifest always.

## Limits

- **30 GB per object.** CloudFront serves no single object over 30 GB. `stage.sh put` splits a
  file over 24 GiB into `<name>.part-0000`, `-0001`, … streamed straight from the file (no
  extra disk), and `pull.sh` joins and checks them. Staging shards as they finish keeps every
  object small anyway.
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
terraform output -json machine_env
terraform output -json pull_env
```

The signer key may be made on the pulling host instead (`code`) and only its public half copied
to `main` for the apply; the private half never needs to leave the host that pulls.

Check afterwards that the distribution bills pay-as-you-go: in the CloudFront console its
pricing plan shows as pay-as-you-go, with no flat-rate plan attached.

To rotate the signer, make a new key pair, point `signer_public_key_file` at it and apply: the
new public key is created and trusted before the old one is removed.

## Hashing with BLAKE3

Every checksum is BLAKE3, computed by `b3sum`: object metadata, the `BLAKE3SUMS` manifest,
`ASSEMBLE` and the hash `seal` prints. `b3sum` maps a file on disk and hashes it on every core,
so a pack of hundreds of GB hashes at about disk speed rather than on the one core `sha256sum`
uses. Only a split file's parts, streamed from their offsets, hash on one core.

`stage.sh put` and `seal` and `pull.sh` need it; `stage.sh has`, `stage.sh watch` and
`pull.sh sign` do not. Without it they stop before touching the bucket and say how to get it.
Ubuntu 22.04 and later package it in universe, which Canonical's EC2 images enable:

```sh
sudo apt-get install -y b3sum   # Ubuntu 22.04 or later
cargo install b3sum --locked    # anywhere with a Rust toolchain
```

The formats, for any other client that stages or pulls a run:

- every object `put` writes carries `blake3=<64 hex>` metadata, the hash of its bytes; a part
  of a split file also carries `whole-blake3=<64 hex>` (the whole file's) and
  `whole-parts=<N>`
- `BLAKE3SUMS` has one `<64 hex>  <name>` line per object, sorted by name with `LC_ALL=C`,
  `ASSEMBLE` among them when the run has split files. It is written last; its presence is the
  seal
- `ASSEMBLE` has one `<64 hex>  <name>  <parts>` line per split file: the joined file's hash and
  how many `<name>.part-NNNN` objects make it

## Staging from a machine

`stage.sh` needs AWS CLI v2, which Canonical's Ubuntu images do not include
(`snap install aws-cli --classic` installs it), and `b3sum` (above). Ship `stage.sh` as a boot
file and set the three variables from `terraform output machine_env`:

```sh
export STAGE_BUCKET=cloudlease-staging-123456789012-us-east-1 STAGE_REGION=us-east-1 STAGE_PREFIX=staging/

stage.sh watch /run/cloudlease-interrupted &   # flags EC2's two-minute Spot notice
for shard in $(shards_to_build); do
  stage.sh has "$RUN" "$shard" && continue      # staged before an interruption
  [ -e /run/cloudlease-interrupted ] && break   # no new work in the last two minutes
  build "$shard" >"/scratch/out/$shard"
  stage.sh put "$RUN" "/scratch/out/$shard" "$shard"
  rm "/scratch/out/$shard"
done
stage.sh seal "$RUN"                            # once every shard is staged; prints its hash
```

- `put` uploads a finished file (multipart, 32 parts in parallel; `STAGE_CONCURRENCY` changes
  it) with its BLAKE3 hash in the object's metadata, and skips one already staged unchanged, so
  a replacement machine can rerun the same loop.
- `has` answers whether a name is staged, from that metadata.
- `seal` lists the run, writes `BLAKE3SUMS` (and `ASSEMBLE` for split files) last, and prints
  the manifest's BLAKE3 hash. Seal only once every shard is staged; `pull.sh` takes a run
  without `BLAKE3SUMS` as not finished.
- `watch` polls the instance metadata (IMDSv2) for `spot/instance-action` every 5 seconds and
  creates its flag file once EC2 posts the notice. In the two minutes left, let the uploads in
  flight finish and start no new shard. Anything unfinished is built again by the replacement
  machine that the lease's `interrupted` release leads homebased to start.

Names are `/`-separated segments of letters, digits, `.`, `_` and `-`; `BLAKE3SUMS`, `ASSEMBLE`
and names ending in `.part-NNNN` are reserved. A run's objects live under
`staging/<run>/<name>`.

## Pulling to `code`

```sh
export STAGE_DOMAIN=d111111abcdef8.cloudfront.net STAGE_KEY_PAIR_ID=K2JCJMDEHXQW5F
export STAGE_PRIVATE_KEY=~/.config/cloudlease/staging-signer.key
export STAGE_SUMS_BLAKE3=<what stage.sh seal printed>

infra/aws-staging/pull.sh "$RUN" /data/pmc-pack
```

It signs one custom policy covering `https://<domain>/staging/<run>/*` for 6 hours
(`STAGE_URL_HOURS`) with SHA-256 (CloudFront's signature algorithm), fetches `BLAKE3SUMS`,
downloads 8 objects at a time (`STAGE_JOBS`), resuming partial ones, moves each into place
only once its BLAKE3 hash matches, then joins split files and checks them whole. It needs
`b3sum` (above) as well as `curl` and `openssl`. A failed pull leaves the good files in place;
rerun it to fetch the rest. A rerun hashes the files already in place again, joined ones
against `ASSEMBLE`, and fetches any that no longer match. `pull.sh sign <run>` prints the signed
query string alone, to append to `https://<domain>/staging/<run>/<name>?` for `curl` or a
browser.

## Tests

`infra/aws-staging/test.sh` (`just test-staging`) stages a run with `stage.sh` into a fake S3,
pulls it with `pull.sh` from a local HTTP server, and checks the round trip, the BLAKE3
metadata, manifest and `ASSEMBLE`, the split and join (with parts of megabytes, so a range read
that closes its pipe early fails), a symlinked file, a rebuilt split file, reruns, refetching
local files that changed, refusal of tampered objects, a wrong manifest, a wrongly joined file
and an unsealed run, that both scripts refuse to run without `b3sum`, and that the URL
signature verifies with the public key. It needs `b3sum` and touches no AWS account. What only
a live apply can confirm is listed under the deploy runbook's staging test.
