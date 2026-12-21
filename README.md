# cloudlease

Cloudlease rents short-lived cloud machines and cleans them up even if a job crashes.
Each machine gets a lease. The machine sends heartbeats to keep it
running, up to a hard deadline. When the lease expires, a Cloudflare Worker
keeps trying to delete the machine until the provider confirms it’s gone.

A scheduled sweep also looks for tagged resources that no live lease claims.
That catches machines the provider created even if the Worker crashed before
it could record the machine ID.

## Measure a job

To see how much CPU and RAM a job uses, install the CLI from this checkout
and run it on Linux while the job is running.

```sh
cargo install --locked --path crates/cloudlease-cli
cloudlease report usage --seconds 30
```

Without a lease file, the check stays local. If the CLI can read the machine’s
lease, it saves a summary to the current run. With read access
to the machines Worker, you can compare jobs and see which ones might fit on a
smaller machine.

```sh
cloudlease report history --since 7d
cloudlease report sizing --since 7d
```

All three commands accept `--json`. The [CLI guide](crates/cloudlease-cli/README.md)
covers prebuilt Linux binaries, configuration, and [how sizing works](crates/cloudlease-cli/README.md#check-cpu-use-during-a-job).

## Run machines and queue work

The two Cloudflare Workers share no secrets.

- The [machines Worker](apps/machines/README.md) rents machines on AWS, GCP,
  DigitalOcean, phoenixNAP, and Latitude.sh. You can set spend caps and check
  costs across runs.
- The [queue Worker](apps/queue/README.md) leases work to CloudDeck workers
  and manages pools on Vast.ai and [Modal](providers/modal/README.md).
  Treat these hosts as untrusted. Check [what you can send them](SECURITY.md)
  before you set up a pool.

Use the [queue dashboard](apps/queue-dashboard/README.md) to inspect queues
behind Cloudflare Access. For AWS jobs, you can [stage results in S3 and pull
them through CloudFront](infra/aws-staging/README.md). Both transfers can resume
after an interruption.

## GitHub Actions Linux runners

The machines Worker can start a Spot VM for a single GitHub Actions job.
If the first machine class is out of stock, it tries the next one in order.

[Warpspec workflows](apps/machines/GITHUB_ACTIONS.md) use GitHub-hosted runners
by default. Only Praveen can opt in to Spot runners. Forks can’t request machines.
Read the [rules for public repositories](SECURITY.md#github-actions-on-public-repositories)
before you enable runners.

With an operator token, check how long jobs waited, how often Spot VMs were
interrupted, and the estimated cost per successful job on GCP.

```sh
cloudlease report github --since 7d --provider gcp
```

## Development

The [formal checks](docs/formal/README.md) cover lease recovery, capacity and spend limits.

The [architecture guide](docs/architecture.md) explains how leases expire,
how the sweep finds resources, and [how to build a Worker](docs/architecture.md#wiring-an-app).
See [queue compatibility](docs/architecture.md#queue-compatibility) if you’re
moving from CloudDeck.

Follow the [development setup](docs/architecture.md#development) to run
`just check` locally or [replay a simulation](docs/architecture.md#deterministic-simulation).
