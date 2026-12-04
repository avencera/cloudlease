# Cloudlease Queue dashboard

SvelteKit dashboard for the untrusted `cloudlease-queue` Worker. It runs as the
`cloudlease-queue-dashboard` Worker on `cd.avencera.com` and calls the queue's
`/v1/*` API through the `CLOUDLEASE_QUEUE` service binding.

The dashboard shows registered queues, queue health, workers, unit pages, unit
event details, and whether claims are open or paused. It can show only active
queues and clear finished queue registrations without deleting their results.
It also supports the active lease limit, queue cancellation, and failed-unit
requeue. Each worker row shows its latest GPU telemetry and can expand to the
retained log tail.

The page offers requeue only while the queue's
`/v1/queues/{queue_id}/requeue-eligibility` answers `open`, and otherwise says
why the queue is closed. The server reads each queue's work protocol version
once per isolate from `/v1/queues/{queue_id}/protocol-version` instead of the
full definition. A mutation whose answer was lost stays pending until it is
retried under the same id; one whose version lookup failed sent nothing, so on
its first attempt the page lets you start a different operation.

## Commands

```sh
pnpm --dir apps/queue-dashboard install
pnpm --dir apps/queue-dashboard dev        # http://127.0.0.1:5173
pnpm --dir apps/queue-dashboard check
pnpm --dir apps/queue-dashboard lint
pnpm --dir apps/queue-dashboard test:unit
pnpm --dir apps/queue-dashboard test:e2e   # Playwright, needs browsers
pnpm --dir apps/queue-dashboard build
pnpm --dir apps/queue-dashboard deploy
```

## Configuration

`pnpm dev` reads `apps/queue-dashboard/.dev.vars`, which git ignores. Copy
`.dev.vars.example` and replace the placeholders:

| Name                            | Purpose                                                                                                                      |
| ------------------------------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `CLOUDLEASE_OPERATOR_TOKEN`     | Operator bearer token sent on every queue request (32 to 256 visible ASCII bytes)                                            |
| `CLOUDLEASE_QUEUE_BASE_URL`     | Queue URL used when no service binding exists; local development defaults to `https://cloudlease-queue.avencera.workers.dev` |
| `CLOUDLEASE_ACCESS_TEAM_DOMAIN` | `https://<team-name>.cloudflareaccess.com`                                                                                   |
| `CLOUDLEASE_ACCESS_AUD`         | 64-character Access application audience                                                                                     |
| `CLOUDLEASE_ACCESS_EMAIL`       | The one email allowed to use the dashboard                                                                                   |
| `VAST_API_KEY`                  | Optional read-only Vast.ai key restricted to instance reads                                                                  |

The dashboard reads the operator token only on its server and never sends it to
the browser. Set `CLOUDLEASE_QUEUE_BASE_URL=http://127.0.0.1:8787` to use a
local `wrangler dev` queue. Development builds allow unauthenticated HTTP only
from loopback and private-network addresses; production builds do not include
that exception.

`VAST_API_KEY` lets the dashboard server show live Vast.ai instance state for a
worker that reported a provider instance id. Without it the provider panel
reports that the key is not configured.

## Access and deployment

The deployed dashboard requires a valid Cloudflare Access application token on
every page and `/api` request. It verifies the signature, issuer, application
audience, time bounds, application token type, and exact allowed email before
it serves a response. Missing or invalid Access configuration makes it fail
closed with `503`.

Create a self-hosted Access application for the hostname in `wrangler.jsonc`
with one Allow policy that includes only the operator email, requires GitHub
login, and has no bypass policies. Do not add an Access bypass for `/api`; those
routes can inspect and control queues.

Put the Access values, the operator token, and the optional Vast key in a
private environment file outside the repository, then upload them in one
change:

```sh
cd apps/queue-dashboard
pnpm exec wrangler secret bulk /absolute/path/to/queue-dashboard-production.env
```

Deploy `cloudlease-queue` before the dashboard whenever the dashboard starts
reading a new queue route; the status, unit, log and mutation routes need
`protocol-version` and `requeue-eligibility`.

The `CLOUDLEASE_QUEUE` service binding keeps queue traffic inside Cloudflare.
The dashboard still sends the operator bearer token, so the queue applies its
normal machine authorization. The `cloudlease-queue` Worker stays a machine API
without an interactive Access login, because workers and the CLI call it
directly.
