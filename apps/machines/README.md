# cloudlease machines

A Cloudflare Worker that creates temporary machines on DigitalOcean, phoenixNAP Bare Metal
Cloud, Latitude.sh bare metal, AWS EC2 Spot or GCP Compute Engine (Spot, On-Demand and
Flex-start) for a client app and deletes them when their lease ends. Each machine class names
its provider. homebased uses it for batch pools: the client opens a run, asks for machines in
it, and each machine renews its own lease. Cloudflare enforces every machine's lifetime, so a
client or agent that dies leaves nothing running.

The rules live in `crates/cloudlease-machines`; this crate is the Worker around them. The run
object's handlers live there too (`object.rs`), reaching Durable Object storage, the alarm,
the gate and the rest of the Worker through traits, so `crates/cloudlease-sim` runs the same
handlers under seeded storage, alarm and provider HTTP faults; `src/app/run.rs` is the glue
that wires them to the `Run` Durable Object.

## API

Except for health and the GitHub webhook, routes take `Authorization: Bearer <token>`. A client token belongs to one
app and sees only that app's runs; a lease token is written into its machine's
`/etc/cloudlease/lease.json` and works only on that lease. The operator token only reads: the
spend report, classes and runs of every app (see [Inspection](#inspection)).

| Route | Credential | Answer |
| --- | --- | --- |
| `POST /v1/webhooks/github` | `X-Hub-Signature-256` | A new job returns `202` after storage. An alarm checks policy, starts runners and retries releases. Tracked assignments and completions return `200`. Unrelated assignments return `202`. A ping returns `200`. The route returns `404` when disabled |
| `POST /v1/runs` | client | `201` run, `200` for a retry of the same request |
| `GET /v1/runs/{run_id}` | client | `200` run with its machines |
| `POST /v1/runs/{run_id}/release` | client | `202` run; every lease of the run is released |
| `POST /v1/runs/{run_id}/machines` | client | `201` lease, `200` for a retry of the same request |
| `GET /v1/leases/{lease_id}` | client, or the lease's token | `200` lease; `410` to the lease token once the lease ended |
| `POST /v1/leases/{lease_id}/release` | client, or the lease's token | `202` lease, `200` if it had already ended |
| `POST /v1/leases/{lease_id}/renew` | the lease's token only | `200` with `heartbeat_deadline_at`, `hard_deadline_at` and `idle_hold_until`; `410` once ended |
| `POST /v1/leases/{lease_id}/cpu` | the live lease's token only | `201` with the recorded check, or `410` after expiry or release |
| `GET /v1/spend?since=<RFC 3339>` | operator | `200` spend report (see [Spend report](#spend-report)); a client token answers `403` |
| `GET /v1/github/metrics?since=<RFC 3339>&repo=<owner/name>&provider=<provider>` | operator | `200` GitHub Actions runner latency, cold-start, Spot-interruption, retry, wasted-compute, cache-step and cost-per-successful-job metrics (see [View runner metrics](GITHUB_ACTIONS.md#view-runner-metrics)); `404` when GitHub Actions is disabled, `403` to a client token |
| `GET /v1/classes` | operator or client | `200` caps and the classes the caller may see (see [Inspection](#inspection)) |
| `GET /v1/runs?state=active\|all&since=<RFC 3339>` | operator or client | `200` the runs the caller may see, newest first (see [Inspection](#inspection)) |
| `GET /v1/health` | none | `200` or `503` with the build `version` and one boolean per setting; `phoenixnap`, `latitude`, `aws` and `gcp` are `null` when the Worker has no settings for that provider and no class needs them, and `operator` when `OPERATOR_TOKEN_SHA256` is unset |

Bodies:

- run create: `{request_id, name, class, max_machines, deadline_at, spend_cap_cents?}`.
  `request_id` is a UUID, `deadline_at` RFC 3339 and at most `max_run_hours` away.
  `spend_cap_cents` is a whole number of US cents from 1 up to `run_spend_cap_usd`, which
  applies when it is absent; a retry must repeat it, or leave it out again.
- machine create: `{request_id, hostname, boot: {prepare?: {scratch?, toolchain?}, files:
  [{path, mode, content}], run: [[argv]]}, min_runtime_secs?}`. `prepare` is optional (see
  [Boot](#boot)).
  `boot` is at most 32 KiB as JSON, 16 files and 8 commands, and must render to at most
  64 KiB of user data (on Latitude.sh, once wrapped in base64 cloud-config, so about 48 KiB of
  script; on AWS, 16 KiB, EC2's limit); anything else is `400 invalid_boot` before a machine
  is admitted. `min_runtime_secs`, such as a job's kill-after, is how long the machine must
  be able to work once booted: a create whose lease could not last the run's boot grace
  plus that (by the run's deadline or the class's `max_hours`) is refused with
  `409 run_ended`, and one the run's spend cap could not pay for, with every live machine's
  bill extended to the end of that window and 5 minutes of teardown for the new one, with
  `429 spend_cap_reached`. Both are checked before the gate on a new create, and on every
  create once the gate answers, since other creates may have started meanwhile; a retry that
  resumes a stalled create is checked only then, since it may hold a permit whose grant never
  answered. A refusal after the gate returns the permit. No capacity is bought for work
  that cannot finish, and both refusals only grow more likely as the run goes on.
- run release: `{"reason": "requested"}`
- lease release: `{"reason": "requested" | "idle" | "done"}`
- renew: `{}`
- CPU check: `{"logical_cpus":16,"samples":30,"average_millicpus":4100,"p90_millicpus":5800,"peak_millicpus":9200,"peak_memory_mib":7168}`.
  CPU counts use thousandths of a logical CPU. Peak memory can be null.
  The [opt-in CLI check](../../crates/cloudlease-cli/README.md#check-cpu-use-during-a-job)
  sends only these numbers. The run object adds `lease_id` and `recorded_at`
  to the submitted `window` and keeps the latest 200 checks in its SQLite run
  record. `GET /v1/runs` includes them in `cpu_checks`, newest first, under
  the same access rules as the run. The field is absent until the first check.
  These self-reported measurements have no effect on heartbeats, billing or alerts.

A lease is `provisioning` until its droplet or server exists or it first renews, then
`running`, `releasing` once it ended, and `released` only after the provider confirms every
resource gone: the droplet, the server, or the instance. Its `release` says why
(`requested`, `idle`, `done`, `heartbeat_lapsed`, `hard_deadline`, `run_released`,
`spend_cap`, `create_failed`, `interrupted`) and who (`client`, `machine`, `cloudlease`).
Its `out_of_stock` is `true` when the provider refused the create for lack of capacity in
every place the class names (every phoenixNAP location, Latitude.sh site or AWS pool): nothing
was created or billed, and the machine's hourly-cap permit is due back at once (the run's
alarm retries a return that failed). The reason is still `create_failed`, so a client counting
failed creates counts it, unless the lease had already ended for another reason when the
refusal came, such as `run_released` for a run released during the create.
`interrupted` means the provider took the machine back while its lease was live, such as an
AWS Spot interruption. A run is `open` until its deadline or release, `releasing` while
any machine is not yet released, then `released`.

Errors are `{"error": {"code", "message", "retryable"}}`: `invalid_request`,
`invalid_boot`, `deadline_too_far` and `unknown_class` (400), `unauthorized` (401),
`forbidden` (403), `run_not_found` and `lease_not_found` (404), `run_full`,
`request_conflict` and `run_ended` (409), `lease_ended` (410), `spend_cap_reached` (429),
`internal` (500, retryable) and `busy` (503, retryable). Another app's run or lease answers
`404`; a bearer that is neither a client token nor the lease's own token answers `401`.

IDs route themselves: a run ID is `run_` and 24 hex digits derived from the app and its
`request_id`, and a lease ID is `{run_id}-{generation}`. A run's generations only go up:
one given to a create that was refused or expired is never given out again.

## GitHub Actions

The optional [Linux Spot runner guide](GITHUB_ACTIONS.md) covers GitHub App setup,
deployment, limits, runner metrics (`GET /v1/github/metrics` and `cloudlease report github`),
and Warpspec workflows. Migration `v3` adds the SQLite Durable
Object `GithubJobs` through the `GITHUB_JOBS` binding. It tracks job demand separately
from runner attempts. The limit includes reservations, active machines and runs
that still need release. The alarm checks idle machines 15 minutes after the claim.
The VM stops its idle runner 10 minutes after startup. Pending machine releases
continue if you remove GitHub settings.

`GET /v1/health` reports `github_actions: null` with all GitHub settings absent,
`true` for valid settings and `false` for incomplete or invalid settings (HTTP 503).
A client token for the runner app makes the configuration invalid.
This checks local configuration. Use a manual job to verify GitHub access.

## How a machine's life is enforced

Each run is one Durable Object, the owner of its machines; each machine is one generation of
it, with a core holding.

1. **Hard deadline.** A lease ends at the earliest of the run's `deadline_at` and the class's
   `max_hours` from its create. The run object's alarm fires then and deletes the machine.
   The deadline is also the machine's `until` tag, so the sweep deletes it even if the run
   object is broken.
2. **Heartbeat.** The machine must renew within the heartbeat window, 3 minutes by
   default, and first within its class's boot grace: 8 minutes after create for
   DigitalOcean, AWS and immediate GCP classes (queued GCP Flex-start adds `flex_queue_secs`
   on top), 20 for phoenixNAP and 15 for Latitude.sh by default. A provisioning lease's
   `heartbeat_deadline_at` is that boot deadline. homebased renews every 30 seconds. A run
   keeps the windows its config and class had when the run was created, so renews never
   read the config. A missed heartbeat ends the lease on the alarm, or on any earlier read
   or renew of it; a release ends it at once.
3. **Tag sweep.** Every 5 minutes the cron trigger lists every droplet and
   phoenixNAP server tagged with `CLOUDLEASE_TAG_PREFIX`, every Latitude.sh server and
   user data record in `LATITUDE_PROJECT`, every EC2 instance carrying the
   `{prefix}-managed` tag key in each region of `AWS_REGIONS`, and every Compute Engine
   instance in `GCP_PROJECT` (failing closed if any zone is reported unreachable). It first deletes every one past
   its `until` tag, without asking any run object, then asks each run object which of the
   rest it claims and deletes those no live lease claims. A run object that does not answer
   within 5 seconds keeps its other resources until the next sweep. If one provider's list
   fails, the sweep still deletes what the others listed but returns no hourly-gate permit
   that pass, since a permit's resource may sit at the provider it could not see. Each
   provider that fails to list keeps its own alert streak.
4. **Presence.** On a provider that takes machines back (AWS Spot and GCP), the run object
   reads each live lease's machine at every whole minute, from 2 minutes after the lease
   began (EC2 reads are eventually consistent, so a describe just after the launch may miss
   it). One minute grid serves every machine of the run, so one pass reads them all. A
   machine the provider no longer has ends its lease as `interrupted` by `cloudlease`; its
   cleanup confirms it gone and returns its permit. A failed read is retried a minute later,
   and the heartbeat still ends a lease whose machine stopped renewing.
5. **Spend caps.** See below.

A machine is `released` only after the droplet, or the server, then its
Latitude.sh user data record, or the EC2 instance, are confirmed absent; until then the run object retries with backoff. phoenixNAP shows a
deprovisioned server as `deleting` for a while, and it counts as present until it leaves
the server list.

## phoenixNAP

A phoenixNAP class names a `server_type`, an ordered list of up to 3 `locations` and an
`os` with cloud-init support (`ubuntu/jammy`). A create tries each location in turn and
moves on only when phoenixNAP answers that the type is out of stock there (HTTP 406),
which means nothing was created; after the last location the lease ends with
`create_failed`, adds nothing to the run's spend and returns its hourly-cap permit at once.
Any other failed create counts its minimum and keeps its permit until cleanup, since it may
have left a server behind. There is no fallback to another provider. Servers have local NVMe and no
volume. Every server gets the five Tag Manager tags `{prefix}-managed`, `-owner`, `-gen`,
`-kind` and `-until`, which the Worker creates on first use, and is deprovisioned with its
IP block.

A Worker without `PNAP_CLIENT_ID` and `PNAP_CLIENT_SECRET` refuses a run or machine on a
phoenixNAP class with `400 unknown_class`, and reports `"phoenixnap": false` on health
when a class needs them.

## Latitude.sh

A Latitude.sh class names a `plan`, an ordered list of up to 3 `sites` and an
`operating_system` that supports user data (`ubuntu_24_04_x64_lts`, which also deploys in
seconds where the plan lists it in `deploys_instantly`). All of the Worker's Latitude.sh
resources live in one project, `LATITUDE_PROJECT`, and every list is filtered to it.

Latitude.sh tags hold no values, so a machine's ownership lives elsewhere:

- The lease first creates a user data record holding the boot script, wrapped in a
  `#cloud-config` document (the only Linux format Latitude.sh documents) that writes it to
  `/var/lib/cloudlease/boot.sh` and runs it once. Its description is
  the machine's tag set (`{prefix}-managed`, `-owner-…`, `-gen-…`, `-kind-userdata`,
  `-until-…`). A record costs nothing.
- It then creates the server with `billing: hourly`, booting from that record. The server's
  hostname is `{prefix}-` and 16 hex digits of a hash of the owner and generation, not the
  client's hostname, so a server whose create answer was lost is still found by name. The
  lease's `hostname` stays the client's machine name; the server's OS hostname is the
  `{prefix}-…` one.
- The sweep reads a server's owner and ceiling from the record its hostname matches.
  Cleanup deletes the server, confirms it gone (`404`), then deletes the record.
- A server with that hostname shape and no record is an orphan once it is 10 minutes old by
  its `created_at`, or at once if Latitude.sh gives none: the sweep deletes it and alerts. This covers a create whose answer was
  lost and that Latitude.sh listed only after the lease's cleanup had given up and deleted
  the record. Any other server in the namespace without exactly one record is reported,
  never deleted. Keep hand-made servers in `LATITUDE_PROJECT` out of the `{prefix}-`
  namespace.

Sites fall through like phoenixNAP locations: only `SERVERS_OUT_OF_STOCK` moves on, and
after the last site the lease ends with `create_failed`, adds nothing to the run's spend
and returns its permit at once; the user data record it made is deleted by its cleanup.

A Worker without `LATITUDE_API_KEY` and `LATITUDE_PROJECT` refuses a Latitude.sh class with
`400 unknown_class`, and reports `"latitude": false` on health when a class needs them.

## AWS

An AWS class names what a job needs rather than instance types: a `region`, its
`requirements`, a `root_volume_gib` of at least 8, and a `spot_max_price_usd` from 0.001
(EC2's minimum). Its `price_per_hour_usd` must cover the max price plus what the root volume
and the public IPv4 address cost per hour at us-east-1 list prices in a 28-day month (gp3 at
$0.08 per GiB-month, $0.005 per IOPS-month above 3,000 and $0.04 per MiB/s-month above 125;
IPv4 at $0.005 an hour), so whichever pool EC2 picks, the Worker never counts less than AWS
bills; the config is refused otherwise. The requirements are:

- `architectures`: `x86_64`, `arm64` (Graviton) or both
- `vcpus`: `{min, max?}`, with `min` at least 1
- `memory_gib`: `{min, max?}`, optional
- `local_storage`: `"any"` (the default), `"excluded"`, or `{min_total_gb}` for SSD
  instance store of at least that many GB in all; HDD instance store never matches
- `min_network_gbps`: the least baseline bandwidth of the default network card, which is
  all one network interface can use, optional
- `allow_burstable`: `false` unless set, so burstable (T) types are left out. When set, the
  T3, T3a and T4g types that meet the other requirements match, the families whose Linux
  surplus credit rate the Worker knows ($0.05 per vCPU-hour for T3 and T3a, $0.04 for T4g)
  and that `infra/aws-machines` grants; T2, T8i, T9g and any other T family never match.
  Unlimited mode, the default for those families, bills a T type that runs above its
  baseline after its earned credits run out, so the class's `price_per_hour_usd` must also
  cover the most any matched type bills in surplus credits with every vCPU busy. AWS does
  not bill those credits as they accrue: it charges them when the instance stops or ends or
  leaves unlimited mode, or at the end of an hour once the surplus passes what the type can
  earn in 24 hours (about six hours of full use on a new `t3.medium`), so one charge can
  hold several hours of them; the run's spend still counts every hour. The launch template
  sets no credit mode, so a T instance takes the account's default for its family in the
  region. If that was changed to `standard`, a new T3, T3a or T4g starts with no credits
  and runs at its baseline (20% of each vCPU on a `t3.medium`), which can miss the
  heartbeat deadline on a busy boot; check with `aws ec2 get-default-credit-specification
  --region us-east-1 --instance-family t3` (and `t3a`, `t4g`) before rolling out a
  burstable class
- `allow_bare_metal` and `allow_accelerators`: `false` unless set, so metal types and types
  with GPUs, FPGAs, Inferentia or Trainium are left out
- `exclude_types`: patterns such as `c5*` or `*.metal*` (`*` is any run of characters)

Previous-generation types never match. The Worker expands the
requirements at config load against the committed catalog of its region,
`crates/cloudlease-machines/catalog/aws-<region>.tsv`: every current-generation type with
Spot that meets them, in every zone of the region's `aws_launch` entry that offers it, is
one Spot pool. A class that meets no pool, or more than 300, is refused at load with an
error that names the field, as is one that allows an architecture with no image. The
catalog is `DescribeInstanceTypes` and `DescribeInstanceTypeOfferings` written out by
`infra/aws-machines/catalog.sh`; regenerate it to pick up new types:

```sh
infra/aws-machines/catalog.sh us-east-1 > crates/cloudlease-machines/catalog/aws-us-east-1.tsv
```

The rest comes from the region's entry in `aws_launch`, which every AWS class of that
region shares: up to 3 `zones` (each a lettered zone of that region) each with the
`subnet_id` to launch into, `images` with an
`image_id` (Canonical's Ubuntu 24.04, pinned; see `infra/aws-machines`) and an optional
`root_device_name` (`/dev/sda1`, as on Canonical's images, when absent) for `x86_64`,
`arm64` or both, optional `exclude_types` that apply to every class of the region (the
committed config leaves out `x*`, as the account's Spot quota for X types is 0), a
`launch_template_id` and its `launch_template_version` (a number, never `$Latest` or
`$Default`, so a template edit changes nothing until `aws_launch` names the new version).
The entry is `terraform output -json class_fields` of `infra/aws-machines` without its
`provider` and `region`, plus `exclude_types`.

The expansion happens at load rather than through EC2's attribute-based selection
(`InstanceRequirements`): a fleet request takes at most four `InstanceRequirements`, and an
instant fleet launches into one subnet per override, so three zones and two architectures
already need six; the pools a class may use are fixed by the commit, tested against the
launch policy, and each gets the image of its own architecture. AWS documents no override
limit for an instant fleet and 300 for the other fleet types, so the Worker keeps to 300.

The committed config in `wrangler.jsonc` keeps its AWS classes in four class vars (see
Configuration). `MACHINES_CLASSES_AWS` holds `aws-4c` through `aws-192c` (4, 8, 16, 32, 48,
64 and 96 vCPUs, and 128 to 192), x86_64 or Graviton, with at least 2 GiB per vCPU, and SSD
instance store or none. `MACHINES_CLASSES_AWS_NVME` holds
`aws-8c-nvme` through `aws-192c-nvme` with at least 400, 800, 1,600, 2,400, 3,500 and 5,000
GB of local NVMe SSD (the 64 vCPU class takes 48 to 64 vCPUs). Every committed build AWS
class has a 200 GiB gp3 root at its baseline, room for a Rust toolchain, the cargo registry
and a target dir, for $0.03 an hour with the address, and may live 12 hours. A test keeps
every build AWS root at 150 GiB or more, and checks that each x86 compute class of 16 to 96
vCPUs offers `c8a`, `c7a`, `c7i` and `m7a` pools, so one family short of Spot capacity never
stalls it.
`MACHINES_CLASSES_AWS_X86` and `MACHINES_CLASSES_AWS_X86_NVME` hold the same classes on
x86_64 only, named with `-x86`, for jobs that run x86 binaries.
`MACHINES_CLASSES_AWS_X86_NVME` also holds `aws-96c-nvme-100g-x86`, 96 vCPUs with at least
30,000 GB of NVMe and 100 Gbps, which is `i3en.24xlarge` (`i7ie` is left out for its price)
at a Spot max of $3.20. Each of the other classes meets 41 to 285 pools in us-east-1f, 1b
and 1d. `MACHINES_CLASSES_AWS` also holds `aws-2c` for tiny and idle jobs: 2 vCPUs with 4
to 8 GiB, a 50 GiB gp3 root, and the burstable `t3`, `t3a` and `t4g` types beside the c and
m larges and others such as `im4gn.large` (193 pools), at a Spot max of $0.06. Its $0.18
price counts both vCPUs at the surplus credit rate as well, so the Worker's spend overstates
an idle machine's bill several times over. `cargo test -p cloudlease-machines --test
wrangler_config -- --nocapture` prints each class's pools. Check the max prices with `aws
ec2 describe-spot-price-history` before a run.

The Worker allows up to eight machines per run for up to 12 hours. The shared
`HOURLY_SPEND_CAP_CENTS` limit (1600) counts every machine across all runs until
the provider confirms deletion. Eight `gcp-90c` workers cost $13.60 per hour. Two
`gcp-60c` runners in separate runs bring the total to $15.90 per hour. A create
above $16 per hour fails with `spend_cap_reached`. GCP also limits vCPUs by project
and by machine family in each region. A regional quota refusal skips the remaining
zones in that region and tries the next region; a global quota refusal stops the
launch. A stock shortage triggers a retry in the next zone.

A class above either the hourly limit or the $120 run limit must set
`needs_raised_cap`, and a run on one first commits higher caps, drops the mark from each class
the new caps admit, and deploys that commit; a mark left on a class that fits fails the
config, and health answers `503`. `run_spend_cap_usd` is a total, the most one run may spend,
and is the run's cap when its create sends no `spend_cap_cents`; a client may ask for less but
never more, and homebased's `--spend-cap` does. Ten hours of two `aws-64c` at $3.63 need
$72.60 of it; a run whose total covers less ends with reason `spend_cap` when it runs out.
AWS class prices are Spot maxima, so a run often accrues about twice what AWS bills.

A build refuses a config in another build's form, such as AWS classes that name their own
zones and launch template or a `class_vars` var left unset: health answers `503`, and
creating a run or a machine answers `500 internal`, while reads of existing runs still
work. Deploy each build with the vars of the same commit.

The root volume is gp3 at its baseline of 3,000 IOPS and 125 MiB/s unless the class sets
both `root_volume_iops` and `root_volume_throughput_mibps`, as one that uses a large root
volume as build scratch should. The IOPS are 3,000 to 80,000 and at most 500 per GiB of
`root_volume_gib`; the throughput is 125 to 2,000 MiB/s and at most a quarter of the IOPS, so
1,000 MiB/s needs at least 4,000 IOPS. A class sets both or neither: to raise only one, it
names gp3's baseline for the other. The config is refused when a value breaks a limit, so
EC2 never sees a volume it would reject.

Each machine is one Spot instance launched by one instant EC2 Fleet (`CreateFleet`) of one
instance. The fleet offers every pool of the class as an override of the launch template,
with the `price-capacity-optimized` allocation strategy: EC2 picks the cheapest of the pools
least likely to be interrupted, so the order of the pools is no preference. Each override
sets the type, subnet, zone, the AMI of the type's architecture (an instant fleet may give
each override its own), root volume (with its IOPS and throughput when the class sets them),
IMDSv2 and the class's max price, so whichever pool EC2 picks costs at most the price the
Worker counts; the user data travels with
the launch, so one template version serves every machine. The request is one-time and EC2
terminates the instance when it needs the capacity back, so an interrupted instance is simply
gone: EC2 never stops it, keeps its volume or relaunches it. It has IMDSv2, a public IPv4
address from its subnet, the template's security group and an encrypted gp3 root volume and
network interface deleted with it. The instance, its root volume and the fleet carry the
key-value tags `{prefix}-managed=true`, `-owner`, `-gen`, `-kind=instance`, `-until` and
`Name` (the hostname). A fleet cannot tag the Spot request it opens, so cleanup accepts an
untagged one-time request as the instance's own. EC2 can leave that request
`active`/`fulfilled` after the instance terminates, so cleanup tries to cancel it after the
terminate. The IAM policy allows only cancels of tagged requests, so EC2 refuses this one
today; cleanup lets any cancel failure go, since the request costs nothing and launches
nothing, so it never holds up the cleanup or the permit (see
[`infra/aws-machines`](../../infra/aws-machines/README.md)).

EC2's reads lag its writes, so an instance it just launched can read as not found. Cleanup
counts not found as gone only once the tag search's two minute settle time has passed since
the lease ended, as for an empty tag search; until then it retries, so the machine's permit is
never returned while its instance may still be launching. A terminated instance stays
readable for about an hour, so a normal release confirms it gone at once.

A launch offers every pool of the class each time, including one that just took a machine
of the run back: EC2's allocation already steers away from pools short of Spot capacity, and a
replacement interrupted again only uses one more of the job's retries.

The fleet reports the pool it launched in by its override, and an instant fleet also reports
the instance's zone and subnet beside it; the launch reads either, so a launched instance is
never taken for a failed create when the override is missing.

A launch refuses pools that name two different images for one architecture, and more than
300 pools, before it calls EC2.

A fleet that launches nothing answers with an empty instance set and one error per refused
pool. When any pool refused for Spot capacity or for a Spot price above the max price, the
lease ends with `create_failed`, naming the refused pools; it adds nothing to the run's spend
and returns its permit at once. When every pool failed otherwise, such as a type a zone does
not offer, or the call itself failed, such as a quota or permission error, the create ends
with that error. A lost answer is never replayed: the lease's cleanup finds any instance by
its tags.

For build scratch, a class either offers types with local NVMe instance store (`c6id`, `m6id`,
`i4i`), or provisions a large, fast gp3 root on types without it (`c8a`); a machine whose boot
asks for `prepare.scratch` mounts whichever it has at `/scratch` (see [Boot](#boot) and
`infra/aws-machines/README.md`, "Large scratch").

The launch template's security group should allow no inbound traffic: a machine reaches its
coordinator outbound. The Worker never changes a security group or a launch template. The
sweep lists instances only: a one-time request launches nothing once its instance is gone
and costs nothing even when EC2 leaves it open, the root volume and
network interface are deleted with it, and EC2 deletes an instant fleet on its own some time
after its instance terminates, so none of them can be left behind.

The Worker uses its own IAM user, never rembuild's. `AWS_ACCESS_KEY_ID` and
`AWS_SECRET_ACCESS_KEY` are optional secrets, and `AWS_REGIONS` lists every region the Worker
launches in and sweeps; it comes from the Worker's settings rather than its classes, so
removing a class never takes its region out of the sweep. `infra/aws-machines` covers one
region, so `AWS_REGIONS` lists only that one until the Terraform covers more. A Worker without the keys, or whose
`AWS_REGIONS` omits a class's region, refuses that class with `400 unknown_class`, and
reports `"aws": false` on health when a class needs them. `infra/aws-machines` holds the
network, security group, launch template and IAM policy as Terraform.

homebased sees an interrupted machine's lease released with reason `interrupted`, which it
reads as an unknown reason that may have lost output, as for `heartbeat_lapsed`, and reruns
the job. The run object checks a live AWS lease's instance every minute once it is 2 minutes
old, so an interrupted lease ends about a minute after EC2 takes the instance; the job reruns
only after the old instance is gone.

## Paid-hour idle hold

phoenixNAP and Latitude.sh bill every started hour, so an idle machine there can wait out
the rest of its paid hour for free and take a job that arrives meanwhile. Each renew answer
names until when, as `idle_hold_until`, and homebased keeps an idle machine until then
instead of releasing it at its idle limit. It is the end of the hour counted from the lease's
creation, less a 10 minute release margin. The run's spend counts a machine until it is
confirmed gone, and phoenixNAP took 4m16s from release to `gone_at` in the live test, so the
margin covers that, the machine's 30 second renew round and one retried release.

The provider's billing starts at a moment cloudlease is not told, such as phoenixNAP's
`provisionedOn`, but between the lease's creation, which is saved before the provider create,
and the end of the run's boot grace, since a machine renews only once its server runs. In the
first hour the provider's hour cannot end before the counted one, so the hold applies at once.
After that there is no hold within the boot grace after each counted hour turns, when the
provider's hour may have only just started. Either way the hold never reaches a new provider
hour, nor a new counted hour, so it adds nothing to the run's spend and cannot trip a spend
cap. A hold that would pass the lease's hard deadline, and so the run's deadline, is `null`,
as it always is on DigitalOcean and AWS, which bill by the second. With phoenixNAP's 20
minute boot grace an idle machine is held when its idle limit ends in the first 50 minutes,
or 20 to 50 minutes into a later hour.

## Spend caps

Prices come from the class table in `MACHINES_CONFIG`, in US dollars per hour. Every
started billing increment is billed in full:

- DigitalOcean bills droplets per second with a minimum of 60 seconds or $0.01, whichever
  is higher, and a powered-off droplet still bills (DigitalOcean's billing docs, read
  2026-11-24). Classes use the droplet's local disk; the Worker creates no volumes.
- phoenixNAP bills every started hour in full, with a minimum of one hour, until the
  server is deleted, so a server deleted after 5 minutes costs an hour (phoenixNAP's
  billing docs, read 2026-11-24).
- Latitude.sh lists an hourly price but does not document how a partial hour rounds, so it
  is counted like phoenixNAP, every started hour in full, until that is measured.
- AWS bills a Linux instance per second with a minimum of 60 seconds, and nothing for a Spot
  instance it interrupts in its first hour. The root volume and public IPv4 address bill
  separately, about $0.021 an hour for 150 GiB of gp3 and the address, so an AWS class's
  price includes them, along with any IOPS above 3,000 ($0.005 per IOPS-month) and
  throughput above 125 MiB/s ($0.04 per MiB/s-month) it provisions; its
  `spot_max_price_usd` caps the instance alone. Data sent to the
  internet, about $0.09 per GB after the account's first 100 GB a month, is billed by AWS
  but not counted by either cap. `infra/aws-staging` avoids it for large outputs: machines
  stage them in a same-region S3 bucket and they are pulled through CloudFront, free up to
  1 TB a month.

- **Per run**: the run's accrued spend is each machine's price times its billed life, from
  create until it was confirmed gone, in whole increments and at least the minimum. On
  phoenixNAP the spend steps up at each hour from create, and the run object checks it
  then; a run can pass its cap by up to one hour of each machine, since the hour that
  crosses it is billed as it starts. Each create still waiting
  on the gate reserves one minimum, so simultaneous creates cannot pass the cap together. A
  run's cap is the client's `spend_cap_cents`, or else `run_spend_cap_usd`. A create that
  would take the run past it is refused with `spend_cap_reached`, and is checked again
  after the gate answers. A machine counts from its admission, while its create is still
  in flight. A run may spend exactly its cap; when accrued spend passes it, the run object
  saves the end, releases every machine with reason `spend_cap`, and alerts once. Every
  alarm and renew applies a saved end to any lease still live, so a shutdown cut short
  partway resumes and no lease of an ended run renews.
- **Cap versus deadline**: a run is admitted whatever its cap and deadline, so a cap below
  `price_per_hour` times the time to its deadline ends the run early: $3.00 at $1.96 an hour
  lasts 91.8 minutes of a 115 minute run. A client that sends `min_runtime_secs` has each
  create checked against the cap that is left, as above; one that does not learns only from
  the `spend_cap` release.
- **What a cap covers**: each machine is counted until cleanup confirms it gone, which runs
  on past the moment the provider stops billing (EC2 stops at `shutting-down`), so the
  counted spend can pass the cap by a delete's few seconds to minutes while the real bill
  passes it by little more than the time the alarm takes to send the deletes. Whatever a
  class's `price_per_hour_usd` leaves out, such as AWS data sent to the internet or S3
  staging storage, is not counted at all.
- **Per hour**: a rate cap. Every machine not yet confirmed gone holds a permit in the
  `Gate` object weighted by its class's price in cents per hour, rounded up. A create whose
  permit would take the total past `HOURLY_SPEND_CAP_CENTS` is refused with
  `spend_cap_reached`, and alerts. A permit is returned once its machine is confirmed gone,
  or at once when phoenixNAP, Latitude.sh or EC2 refused the create for stock in every
  location, site or pool, since nothing billed was created. A create that failed any other way keeps its permit until cleanup confirms
  the machine gone, which takes at least the two minute tag search, counted from the create's
  90 second deadline when that is later than the lease's end.

A run counts every machine at the class price and billing stored when the run was
created. If the class is repriced, rebilled, moved to another provider or removed from the
config while the run is open, the run takes no new machines (`409 run_ended`) and the
client starts a new run.

## Spend report

`GET /v1/spend?since=<RFC 3339>` reports what every run's machines accrued from `since` to
now, as the caps count it (`cloudlease machines spend [--since <time>]` prints it), so it
covers machines already gone and leads the providers' own billing by hours. It counts what the class price includes (the AWS root volume and IPv4
address among it) and nothing else, such as egress. `since` may not be in the future.

Run objects cannot be listed, so the `RunIndex` object records each run before it admits a
machine: at create, and again before each machine create, which also indexes a run whose
create failed to. A create the index does not take answers `500` and is retried by the
client. **Runs created before the index was deployed (2026-12-02) are not in it**; their
spend is missing until they end, at most `max_run_hours` plus cleanup later.

The first report to include a released run with a final bill saves its billing periods
and prices in the index. This includes older runs already marked released. Later reports
use those records to calculate costs for any `since`, without contacting the run again.
An AWS Spot estimate is not a final bill. If the index cannot save a bill, the report
still includes the answer and the next report asks the run again.

The route asks only active runs and runs without a saved final bill that overlap the window,
newest first, six at a time and each for at most 5 seconds, all within 20 seconds (plus at
most 5 seconds to save release times and bills). A run not asked by then is listed as unanswered, so a
partial report still arrives before a 30 second client timeout. A run's spend within the
window is the increments of each
machine's billing that started in it: a phoenixNAP server's hour that started before `since`
is not counted, and a window that starts before the run's create gives the run's whole
spend. The answer:

```json
{
  "since": "2026-12-01T00:00:00Z",
  "until": "2026-12-02T18:04:11.523Z",
  "complete": true,
  "providers": [
    {"provider": "aws", "accrued_usd": "6.420000", "per_hour_usd": "3.210000",
     "actual_accrued_usd": "2.871400", "actual_per_hour_usd": "1.402000",
     "runs": 3, "unanswered": 0, "complete": true}
  ],
  "runs": [
    {"run_id": "run_…", "app": "homebased", "name": "blob-beam", "class": "aws-96c-nvme",
     "provider": "aws", "state": "open", "created_at": "…", "ended_at": null,
     "accrued_usd": "6.420000", "per_hour_usd": "3.210000",
     "actual_accrued_usd": "2.871400", "actual_per_hour_usd": "1.402000"}
  ],
  "unanswered": []
}
```

Amounts are exact dollar strings with six decimals. `per_hour_usd` is the class price of
each machine admitted by the window's end and not yet confirmed gone. `actual_accrued_usd` and `actual_per_hour_usd`, for AWS
only, are what EC2 bills over the same window (see [Actual AWS cost](#actual-aws-cost)), and
are absent whenever any machine counted lacks a known price. `ended_at` is when a released run's last machine was
confirmed gone, or its end when that is later. A run that fails or does not answer in time
is listed in `unanswered` with the error, its provider's `complete` and the report's are
`false`, and nothing of it is in the totals. A report marks the runs it found released in
the index, so later windows that start after their end skip them.

## Actual AWS cost

Every cap counts an AWS machine at its class's `price_per_hour_usd`, a ceiling the Spot max
price guarantees. Beside that ceiling the Worker reports what EC2 actually bills for each
Spot machine, for reports only: no cap, permit or admission ever reads it.

The run object records the pool (instance type and zone) EC2 launched each machine in, reads
that pool's Spot price on its next alarm pass (within about two minutes; the create never
waits on it), and once the machine is confirmed gone reads the pool's price history over
its whole life with `ec2:DescribeSpotPriceHistory` (Linux/UNIX).
The bill follows AWS's Linux Spot billing: every started second with a 60 second minimum,
each instance hour at the Spot price in effect when that hour started (EC2's price change at
or before it, or its earliest change when none precedes it), summed and rounded up to the
micro-dollar once, plus the class's root volume and public IPv4 address for the whole life
by the started second. A machine EC2 interrupts in its first hour bills only that overhead,
and one refused for stock bills nothing. Burstable surplus credits and data sent to the
internet are not counted.

The figure is close to EC2's bill rather than equal to it. A machine counts from its
admission, before EC2 starts it, until cleanup confirms it gone, after EC2 stops billing it,
so it runs over by the boot and cleanup time, seconds to minutes; the first instance hour
is priced from the admission time. The overhead uses the class's conservative rate (a 28
day month at us-east-1 prices), a little above what a longer month bills.

A lease of an AWS run carries `spot` once its pool is known:

```json
"spot": {"instance_type": "c7g.4xlarge", "availability_zone": "us-east-1a",
         "spot_price_per_hour_usd": "0.015000", "overhead_per_hour_usd": "0.007381",
         "actual_cost_usd": "0.011190", "finalized": false}
```

`spot_price_per_hour_usd` is the price read after launch while the machine lives (it is not
refreshed, so a pool price that moved since shows only once the machine is gone), then the
price in effect when it was gone, and is absent when no price was read. `actual_cost_usd`
and a report's `actual_per_hour_usd` are estimates at that launch price until the price
history is read; then `finalized` turns `true`, and the prices are settled within the
limits above.
A run adds `accrued_usd`, its ceiling spend so far, and for AWS `actual_cost_usd` and
`actual_cost_final` (whether every machine's prices are settled). The spend report's runs and
providers, and the runs listing, add `actual_accrued_usd` and `actual_per_hour_usd` for AWS
over the same window as `accrued_usd`.

A failed read never holds up a launch, a release or a permit, and an alarm pass makes at
most one price read: a single attempt that gives up after 20 seconds, across all its pages.
Gone machines are read first, then machines never read, then failing ones in turn, oldest
retry first. A failing launch price read retries 10 minutes later; a failing history read
is tried at most six times, 10 minutes apart, then the launch price stays the estimate.
A refused read (`UnauthorizedOperation`) stops every read of that machine: the Worker logs a
warning naming `ec2:DescribeSpotPriceHistory`. A machine whose price was never read has no
actual cost, and neither then does its run or provider: an actual figure is never a partial
sum. A report window needs prices only for the machines that lived in it.
Other providers, and AWS machines launched before this tracking, have none either.

## Inspection

`GET /v1/classes` and `GET /v1/runs` take the operator token or a client token. The
operator sees every class and every run; a client token sees only the classes its app may
use and its app's own runs, and its runs report never asks, or names, another app's run.
Both answers, and `GET /v1/health`, carry the Worker's build `version`: the package version
and the commit `build.rs` stamped at compile time, such as `0.1.0+8fb99fd95616`, with
`-dirty` when tracked files differed from that commit, or the package version alone when
built outside a git checkout.

From a shell, `cloudlease machines classes` and `cloudlease machines runs [--all] [--since
<time>]` read these routes with the token in `[machines]` of the CLI's config, and
`cloudlease status` checks `GET /v1/health` and both reports at once
(`crates/cloudlease-cli/README.md`).

`GET /v1/classes` answers the configured caps and each class, by name:

```json
{
  "version": "0.1.0+8fb99fd95616",
  "api_base": "https://machines.example.com",
  "scope": {"role": "client", "app": "homebased"},
  "caps": {"hourly_spend_cap_cents": 2000, "run_spend_cap_usd": "25.000000",
           "max_run_hours": 24, "max_machines_per_run": 64, "heartbeat_ttl_secs": 180},
  "classes": [
    {"name": "do-c16", "provider": "digitalocean",
     "specs": {"region": "nyc3", "size": "c-16", "image": "ubuntu-24-04-x64"},
     "price_per_hour_usd": "0.500000", "max_hours": 12, "needs_raised_cap": false,
     "boot_grace_secs": 480, "apps": ["homebased"]}
  ]
}
```

`scope` is `{"role": "operator"}` for the operator token, whose classes list every app that
may use each. `hourly_spend_cap_cents` is the configured `HOURLY_SPEND_CAP_CENTS` the classes
were checked against; the gate's override may hold the live cap lower. `specs` follows
`provider`: `region`, `size` and `image` for DigitalOcean; `server_type`, `locations` and
`os` for phoenixNAP; `plan`, `sites` and `operating_system` for Latitude.sh; and for AWS the
requirements (`architectures`, `vcpus` and `memory_gib` as `{min, max}`, `local_storage` as
`{"mode": "any" | "excluded" | "required", "min_total_gb"?}`, `min_network_gbps`,
`allow_burstable`, `allow_bare_metal`, `allow_accelerators`, `exclude_types`) with what they
expand to (`instance_types`, `zones`, the `pools` count), `root_volume_gib`,
`root_volume_performance` and `spot_max_price_usd`. The performance object gives
the effective gp3 `iops` and `throughput_mibps`. The baseline is 3,000 IOPS and
125 MiB/s. Older Workers omit this object.
`boot_grace_secs` is cut to the class's `max_hours`, as a lease's is.

`GET /v1/runs` lists `state=active` runs by default: each the run index does not mark
released, whose run object says it is `open` or `releasing`. `state=all` lists every run that
may have had a machine since `since`, released or not; `since` defaults to a day ago, may not
be in the future, and is refused with `state=active`. Any other `state` answers
`400 invalid_request`. Each run object is asked as the spend report asks it, newest first,
six at a time, each for at most 5 seconds and all within 20 seconds:

```json
{
  "version": "0.1.0+8fb99fd95616",
  "scope": {"role": "operator"},
  "filter": {"state": "all", "since": "2026-12-06T16:00:00Z"},
  "as_of": "2026-12-07T16:00:00.123Z",
  "complete": true,
  "runs": [
    {"run_id": "run_…", "app": "homebased", "name": "blob-beam", "class": "aws-96c-nvme",
     "provider": "aws", "state": "open", "created_at": "…", "ended_at": null,
     "accrued_usd": "6.420000", "per_hour_usd": "3.210000", "actual_accrued_usd": "2.871400",
     "actual_per_hour_usd": "1.402000", "deadline_at": "…",
     "max_machines": 4, "live_machines": 2, "spend_cap_usd": "25.000000"}
  ],
  "unanswered": []
}
```

Every run object counts `accrued_usd` up to the report's `as_of`, so no charge after it is
in the report. `state` checks the run's deadline against `as_of` on the record the run object
holds when it answers, a moment after `as_of`: an explicit release made meanwhile shows
`released` with an `ended_at` just past `as_of` and drops out of the active list, while a run
whose deadline passes right after `as_of` still shows `open`. A run whose answer shows it
ended before `since` is left out, even while the index has yet to mark it released.
`accrued_usd` is what the run's machines were billed from its creation until `as_of`.
`live_machines` counts the machines that take one of the run's `max_machines`: pending
creates and leases whose resources may still exist. A run that fails or does not answer in
time is listed in `unanswered` whatever its state, and `complete` is `false`. Like the spend
report, the listing marks the runs it found released in the index, and it misses runs created
before the index was deployed.

## Alerts

Alerts go to the ntfy topic in `NTFY_URL`, with `NTFY_TOKEN` as a bearer when set, and to
the Worker log either way:

- a run reaching its spend cap (priority 4)
- a create refused by the hourly cap, cooled down per app and class for 30 minutes across runs (priority 4)
- a provider create failure, once per run and cooled down per app, class, and error code for 30 minutes across runs (priority 3)
- GitHub Actions runner API/authorization errors, queue expiries, and cleanup failures, cooled down per repository or cleanup kind for 30 minutes across runs (priority 3)
- a sweep deleting a resource whose lease no run had already ended, which means it leaked
  (priority 3)
- a run object failing to answer the sweep (priority 3), a resource the sweep fails to
  delete or still finds after its delete, such as one whose provider refuses the delete
  (priority 4), or — while the `Gate` holds at least one permit (a machine may be running) —
  a provider the sweep cannot list (priority 4) or the sweep failing outright for another
  reason (priority 4), on the third sweep in a row and then hourly (the `Monitor` object
  counts the streaks). When no permits are held (nothing is running), provider list failures
  and sweep-level failures only log and send no ntfy notifications. A provider whose
  settings are broken, such as a missing DigitalOcean token or one AWS secret set without
  the other, counts as one the sweep cannot list, since it may still have machines; its
  classes are refused with `400 unknown_class`, and the sweep returns no permit while it
  lasts. Each provider is built from its own settings, so the other providers' lease alarms,
  deletes and sweep carry on

No alert uses priority 5: the topic may be one a Superalert Mac app follows, which sounds its
alarm for every priority 5 message.

## Configuration

Upgrade the cloudlease CLI before deploying a Worker with DigitalOcean disabled. Older CLIs expect a boolean for `digitalocean` and cannot read the health report when it is `null`.

| Name | Kind | What |
| --- | --- | --- |
| `GITHUB_ACTIONS_CONFIG` | optional JSON var or secret | Repository, actor, event and label rules, runner hashes and job limits, separate from `MACHINES_CONFIG` |
| `GITHUB_WEBHOOK_SECRET` | secret | Required for signed GitHub webhooks when enabled |
| `GITHUB_APP_ID`, `GITHUB_APP_PRIVATE_KEY` | secrets | App ID and RSA PEM key for installation tokens |
| `GITHUB_ACTIONS_TOKEN` | secret | Alternative fine-grained PAT. Omit both App secrets when using this token |
| `DIGITALOCEAN_DISABLED` | var | Set to `"true"` only after all droplets are gone. The deployed Worker has no DigitalOcean classes and skips the adapter and sweep even if a token remains. Health reports `digitalocean: null`, or fails if a class still needs it. |
| `DIGITALOCEAN_TOKEN` | secret | Required unless disabled. Removing classes alone keeps the sweep active for old droplets. |
| `PNAP_CLIENT_ID`, `PNAP_CLIENT_SECRET` | secrets, optional | phoenixNAP OAuth client credentials (BMC servers and Tag Manager); set both or neither |
| `LATITUDE_API_KEY`, `LATITUDE_PROJECT` | secrets, optional | a Latitude.sh API key and the project ID (`proj_…`) the Worker creates and sweeps in; set both or neither |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` | secrets, optional | the access key of the Worker's own IAM user (`infra/aws-machines`); set both or neither |
| `AWS_REGIONS` | var, with the AWS keys | the regions the Worker launches in and sweeps, comma separated, such as `us-east-1` |
| `GCP_SERVICE_ACCOUNT_KEY` | secret, optional | JSON key of the Worker's dedicated GCP service account (`infra/gcp-machines/mint-key.sh`), set together with `GCP_PROJECT` |
| `GCP_PROJECT` | var, with `GCP_SERVICE_ACCOUNT_KEY` | the single pinned GCP project the Worker creates, finds and sweeps VMs in; must match the key's `project_id` and `gcp_launch.project` |
| `GCP_SERVICE_ACCOUNT_EMAIL` | var, optional | extra pin for the Worker's service account email; must match the key's `client_email` and `gcp_launch.service_account_email` when set |
| `CLIENT_TOKENS` | secret | JSON `{app: sha256 hex of its client token}` |
| `NTFY_URL` | secret | the alert topic URL |
| `NTFY_TOKEN` | secret, optional | an ntfy access token |
| `OPERATOR_TOKEN_SHA256` | secret, optional | the sha256 hex of the operator token, the read-only bearer of `GET /v1/spend`, `GET /v1/classes` and `GET /v1/runs`; without it the spend report refuses every caller and the other two answer client tokens only |
| `CLOUDLEASE_TAG_PREFIX` | var | the tag prefix; no other cloudlease app may share it |
| `HOURLY_SPEND_CAP_CENTS` | var | the hourly cap, default 100 |
| `MACHINES_CONFIG` | var, JSON | `api_base`, `max_run_hours`, `max_machines_per_run`, `run_spend_cap_usd`, `heartbeat_ttl_secs` (default 180, at least 60), `boot_grace_secs` (the boot grace of DigitalOcean classes, default 480, at least the heartbeat window), `aws_launch` (by region, see AWS), `class_vars`, `classes` and the classes each app may use |
| `MACHINES_CLASSES_*` | vars, JSON | more classes, `{name: class}`, read only when `MACHINES_CONFIG.class_vars` names the var |

Every class has `price_per_hour_usd` and `max_hours`; its billing increment and boot grace
are its provider's. A class above a spend cap, its price in whole cents per hour above
`HOURLY_SPEND_CAP_CENTS` or one hour of it above `run_spend_cap_usd`, must set
`"needs_raised_cap": true`, and a class that sets it must be above one; otherwise the config
does not load. The check reads the configured `HOURLY_SPEND_CAP_CENTS`, not the gate's
override. Then by `provider`:

- `digitalocean`, the default when `provider` is absent: `{region, size, image,
  ssh_key_ids?}`
- `phoenixnap`: `{server_type, locations, os, ssh_key_ids}`, with `locations` such as
  `["SEA", "NLD"]` and `ssh_key_ids` the IDs of account SSH keys, at least one: phoenixNAP
  refuses a Linux server with no SSH key, and the Worker never adds the account's default
  keys
- `latitude`: `{plan, sites, operating_system, ssh_key_ids?}`, with `plan` such as
  `m4-metal-medium`, `sites` such as `["DAL", "CHI"]` and `ssh_key_ids` the IDs of project
  SSH keys
- `aws`: `{region, requirements, root_volume_gib, root_volume_iops?,
  root_volume_throughput_mibps?, spot_max_price_usd}`, such as `requirements:
  {architectures: ["x86_64", "arm64"], vcpus: {min: 16, max: 16}, memory_gib: {min: 32}}`,
  with the IOPS and throughput set together or not at all, and `aws_launch` holding
  `{region: {zones: [{zone, subnet_id}], images: {x86_64?: {image_id, root_device_name?},
  arm64?: {...}}, exclude_types?, launch_template_id, launch_template_version}}`; see AWS
  above
- `gcp`: `{machine_type, zones, provisioning, flex_queue_secs?, accelerator?, image?,
  boot_disk_gib, boot_disk_type?, boot_disk_iops?, boot_disk_throughput_mibps?,
  local_ssd_count?, gvnic?, boot_grace_secs?}` with top-level `gcp_launch` holding
  `{project, service_account_email?, network, subnetwork?, vm_service_account?,
  external_ip?, image?, boot_disk_type?}` (aligned with `terraform output -json class_fields`
  from `infra/gcp-machines`). `provisioning` is `"spot"`, `"on_demand"`, or `"flex_start"`;
  `flex_queue_secs` (`0` for immediate, or `90..=7200` for queued DWS capacity) is allowed
  only on `"flex_start"`. Every GCP VM runs in the single pinned project with auto-deleted
  boot disk and local NVMe SSDs, `enable-oslogin=FALSE`, `block-project-ssh-keys=TRUE`,
  zero OAuth scopes on its optional `vm_service_account` (never the default Compute SA),
  and `maxRunDuration` + `instanceTerminationAction=DELETE` as a server-side deadline
  backstop. GPU classes should override `image` to a driver-bundled family such as
  `projects/ubuntu-os-accelerator-images/global/images/family/ubuntu-accelerator-2404-amd64-with-nvidia-580`
  (or install NVIDIA drivers in boot commands), and `price_per_hour_usd` should be set as a
  conservative ceiling covering compute, boot disk, local SSDs, external IP, and
  regional/daily Spot price variation. Every GCP alarm, delete, presence check, and sweep
  verifies `GCP_PROJECT` (and `GCP_SERVICE_ACCOUNT_EMAIL` when set) against `gcp_launch`
  and fails closed on mismatch; drain active GCP leases before rotating to a new project.
  See `apps/machines/wrangler.gcp.example.jsonc` for ready-to-paste starter classes (Spot
  CPU, On-Demand CPU, Spot GPU L4, Flex-start GPU L4). In the committed `wrangler.jsonc`,
  `MACHINES_CLASSES_GCP` holds those starter classes, `MACHINES_CLASSES_GCP_BUILD` holds
  cost-optimized Spot CPU build classes (`gcp-4c` through `gcp-90c` on `c3d-highcpu-*` across
  `us-central1` and `us-east1`, plus `gcp-32c-n4d` and `gcp-64c-n4d` on `n4d-highcpu-*` in
  `us-east1`), and `MACHINES_CLASSES_GCP_NVME` holds `gcp-16c-nvme` through `gcp-90c-nvme`
  (`c3d-standard-*-lssd`, with bundled 375–3,000 GiB local NVMe striped at `/scratch`) plus
  `gcp-rtx6000-spot` (`g4-standard-48`, 1× 96 GB RTX PRO 6000). All build, NVMe, and G4
  classes use `hyperdisk-balanced` roots, `gvnic: true`, and 12-hour overnight caps.

Cloudflare caps each Worker variable at 5 KB, so `class_vars` may name more variables,
each starting with `MACHINES_CLASSES_` and holding a JSON object of classes in the same
form as `classes`. A class name may appear only once across `classes` and every class var,
and the Worker refuses a config whose class var is not set. A test checks that every JSON
var in `wrangler.jsonc` stays under 5,000 bytes as compact JSON, and that every type each
committed AWS class expands to, and its root volume, fits the instance type patterns and
root volume limits of
`infra/aws-machines/terraform.tfvars.example`.

`api_base` is the URL machines renew at, written into their `lease.json`. See
`wrangler.jsonc` for an example.

## Boot

The machine's user data is a POSIX `sh` script, which DigitalOcean runs at first boot and
phoenixNAP, Latitude.sh and EC2 pass to cloud-init. It logs to `/var/log/cloudlease-boot.log`, writes
`/etc/cloudlease/lease.json` (`lease_id`, `token`, `api_base`, `hard_deadline_at`,
and `heartbeat_ttl_secs`) with mode `0600`, runs the `prepare` steps the client asked for,
writes the client's files under a `077` umask, and runs its commands in order. It stops at
the first failure, so a machine whose preparation failed never starts the client's agent, and
its lease ends at the boot grace.

`prepare` names helpers cloudlease ships, so every client gets the same machine without
copying scripts into its own boot data. Each is installed under `/usr/local/sbin`, where a
job may run it again, and runs as root before the client's files:

- `"scratch": true` runs `cloudlease-scratch /scratch`
  (`crates/cloudlease-machines/boot/scratch.sh`): on AWS it stripes every local NVMe
  instance-store disk into one RAID 0 array (installing `mdadm` first if the image lacks it,
  with the same wait for apt's locks as the toolchain), formats it ext4 and mounts it at
  `/scratch`, and stops the boot if it cannot list the disks. On a type without instance
  store, or another provider, `/scratch` is a directory on the root disk. It is mode `1777` either way. Instance store survives a reboot, so a second run
  mounts the scratch the first made instead of formatting it again.
- `"toolchain": "build-tools"` runs `cloudlease-toolchain build-tools`
  (`crates/cloudlease-machines/boot/toolchain.sh`), which installs `build-essential`,
  `pkg-config`, `clang`, `lld`, `cmake`, `git`, `curl`, `ca-certificates`, `libssl-dev` and
  `unzip` from Ubuntu, waiting up to 5 minutes for the dpkg lock cloud-init or apt's daily
  timer may hold.
- `"toolchain": "rust"` installs the build tools, then stable Rust's minimal profile with
  rustup into `/root/.rustup` and `/root/.cargo` (homebased runs jobs as root with
  `HOME=/root`), and links `cargo`, `rustc`, `rustup` and the other proxies into
  `/usr/local/bin`. A job's `rust-toolchain.toml` still installs its own pin on first use.

Preparation runs inside the boot grace, before the machine's first renew, and the boot log
times each step (`prepare scratch at`, `prepare toolchain rust at`, `prepared at`, UTC). The build tools
take about a minute and Rust about half a minute more on a fresh Ubuntu machine (estimated,
not yet measured on each provider), well inside AWS's and DigitalOcean's 8 minutes; on
phoenixNAP it adds to a boot that already takes about 13 of its 20 minutes. A boot that asks
for nothing renders exactly as before, and a stored request without `prepare` serializes
without it, so a Worker rolled back to a build without `prepare` still reads it. Both helpers
add about 4.5 KiB of user data; with the lease, the AWS report and the open-file limit, they
leave more than 8 KiB of EC2's 16 KiB to the client.

An AWS machine also writes `/etc/cloudlease/machine.json` (mode `0644`) from instance
metadata, since its class names requirements and EC2 picks the pool: `provider` (`aws`),
`instance_id`, `instance_type`, `availability_zone` and `architecture` (`x86_64` or
`arm64`). When the metadata service does not answer, it logs that and boots without the
file.

Right after the lease, before preparation and the client's files and commands, it raises the
open-file limit to 1,048,576, soft and hard: with `ulimit -n` for its own commands, and with `DefaultLimitNOFILE` in
`/etc/systemd/system.conf.d/cloudlease-nofile.conf` and `systemctl daemon-reexec` for every
service started after, such as the client's daemon. Ubuntu otherwise starts a service with a
soft limit of 1024, which a pack build opening thousands of shards ran into on 2026-12-01. It
checks both limits took effect and stops if not, so such a machine never renews and takes no
work; its lease lapses at the end of the boot grace. A unit that sets its own `LimitNOFILE`
keeps it. Not yet run on a live machine.

## Deploy

Deploy from a directory holding the Worker's `wrangler.jsonc` and `build/`, through
`cloudlease deploy` (`cargo install --locked --path crates/cloudlease-cli` installs it):

```sh
cloudlease deploy check ~/p4d-deploy    # before editing secrets or rolling back there
cloudlease deploy deploy ~/p4d-deploy --message "why"   # --message and --tag only
cloudlease deploy verify ~/p4d-deploy <version-id>
```

Wrangler reads `wrangler.json` before `wrangler.jsonc` and follows a redirect in
`.wrangler/deploy/config.json`, so a stray file silently replaces the config: on 2026-12-01
`npx json5 -c wrangler.jsonc` wrote a `wrangler.json` beside it, and three deploys shipped a
stale class list and `max_run_hours`. `cloudlease deploy` refuses a directory holding any of those
files, passes `wrangler.jsonc` with `--config`, then reads the new version back with
`wrangler versions view --json` and fails, naming each var, unless Wrangler answers with that
version's ID and the version serves exactly the file's vars and compatibility date. It passes
Wrangler only `--message` and `--tag`, since other deploy flags (`--name`, `--env`,
`--config`, `--var`, `--keep-vars`, a script path) change what is deployed or where; set
those in the file instead. For the same reason it refuses to run while `CLOUDFLARE_ENV` or
`WRANGLER_CI_OVERRIDE_NAME` is set, which Wrangler reads as `--env` and `--name`, in the
shell or in a `.env` or `.env.local` in the directory it runs from, which Wrangler loads too.
The file may use `//` and
`/* */` comments and trailing commas. `WRANGLER` overrides the command (`npx wrangler`).
`wrangler deploy` sets every var the file names, so deploy from a file already holding the
caps a run needs.

## Tests

`just test-worker` builds this Worker and runs the suites in `test/` in miniflare against fake
DigitalOcean, phoenixNAP, Latitude.sh and EC2 APIs and a fake ntfy topic; each test's name
says what it covers. `test/optional-providers.bare.test.ts` runs the same Worker without
phoenixNAP, Latitude.sh or AWS credentials, and `test/broken-digitalocean.nodo.test.ts` runs it
with AWS credentials and an empty DigitalOcean token. `crates/cloudlease-cli/tests/deploy.rs`
(part of `just test`) runs `cloudlease deploy` against a fake Wrangler.

### Restart smoke test

The miniflare suites never restart the runtime, so they cannot show that a lease survives
one. `just machines-restart-smoke` (part of `just check`, so CI runs it) builds this Worker
and runs `smoke/restart-smoke.mjs`, which drives a real `wrangler dev` on a fresh
`--persist-to` directory:

1. It opens two runs, one machine each, renews the first lease and plants an orphan droplet
   tagged as the first run's but with a generation it never gave out. The second run ends
   75 seconds after it opens, which is that lease's hard deadline.
2. It kills wrangler's whole process group with `SIGKILL`, as a crash would, and starts
   wrangler again on the same directory.
3. From the stored state alone, the first lease is still `running` with the same hard
   deadline and the heartbeat deadline of its last renew, and renews; a retry of its create
   answers the same lease; with no request or sweep touching it, the second run's alarm
   deletes its machine at its hard deadline and the lease ends as `hard_deadline` by
   `cloudlease`; the sweep then deletes the orphan and keeps the live droplet; the first
   lease releases, its droplet goes and a later renew answers `410`. The provider got
   exactly one create per machine.

The Worker talks only to `smoke/fake-provider.mjs`, a DigitalOcean and ntfy fake served over
HTTPS from the driver's own process on a throwaway certificate that workerd trusts through
`NODE_EXTRA_CA_CERTS`. The driver writes its own wrangler config, with this one's bindings,
migrations and cron but a one-class config and tokens of its own, so no real provider or
secret is involved and nothing is spent: wrangler inherits only `PATH`, `HOME`, `TMPDIR`,
`TMP`, `TEMP`, `LANG`, `TERM` and `XDG_CONFIG_HOME`, with `CLOUDFLARE_INCLUDE_PROCESS_ENV=false`,
so a provider credential in the shell never reaches the Worker. Leases renew within 10
minutes and boot within 15, both longer than the run, so the first renew moves a lease's
heartbeat deadline earlier than its create's, which shows the renew was stored. A run takes about 80 seconds.

It listens on port 8797 (`CLOUDLEASE_SMOKE_PORT`) and refuses to start if anything answers
there. `CLOUDLEASE_SMOKE_HARD_DEADLINE_SECS` lengthens the second run on a slow machine, up to 300
seconds, and
`CLOUDLEASE_SMOKE_KEEP=1` keeps the state directory and wrangler log of a failed run. A
failure names the step, such as
`[phase two, after the restart] reading run_…-1 answered 404, expected 200`, and prints the
end of wrangler's log.
