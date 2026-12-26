# cloudlease queue

A Cloudflare Worker that runs work queues and the managed worker pools that drain them. It
speaks CloudDeck's queue protocol (v2 and v3) byte for byte, so existing CloudDeck clients,
workers and the queue dashboard keep working against it. The queue rules live in
`crates/cloudlease-queue`; this crate is the Worker around them.

A managed pool launches its workers on one of two providers:

- **Vast.ai**, driven directly through `cloudlease-provider`. Every worker is a
  `cloudlease-core` holding owned by its pool, so Cloudflare enforces each worker's lifetime
  and an instance whose pool forgot it is found by its label and deleted.
- **Modal**, through the external adapter in `providers/modal`, which this Worker calls with
  four operations: `ensure_worker`, `inspect_worker`, `terminate_worker` and `prove_absence`.

## API

Every route but `GET /v1/ready` decides its authority from `Authorization: Bearer <token>`:
the admin token, the operator token, or a worker credential.

| Route | Credential |
| --- | --- |
| `GET /v1/ready` | admin or operator; `200 {"ready": true}`, `503` when the Worker is not configured |
| `POST /v1/queues` | admin; creates a queue with external workers |
| `POST /v1/managed-queues` | admin; creates a queue and the managed pool that drains it |
| `GET /v1/managed-pools/{pool_id}` | admin or operator; the pool and its workers |
| `POST /v1/managed-pools/{pool_id}/cancel` | operator; drains the pool |
| `GET /v1/queues`, `GET /v1/queue-overviews` | operator; the queue catalog |
| `GET`, `PUT`, `DELETE /v1/queues/{queue_id}` | operator; one catalog entry |
| `GET /v1/queues/{queue_id}/identity`, `/definition` | admin or operator |
| `GET /v1/queues/{queue_id}/protocol-version` | admin or operator; `{"queue_id", "version"}`, the version `/v1/work` needs for this queue, which never changes |
| `GET /v1/queues/{queue_id}/requeue-eligibility` | admin or operator; `{"queue_id", "requeue": {"state": "open"}}`, or `{"state": "closed", "reason": ...}` with `cancelled`, `deadline_passed` or `managed_pool_drained` when a requeue would answer `queue_closed` |
| `PUT /v1/queues/{queue_id}/operations/{result_export,provider_cleanup}` | operator |
| `GET /v1/worker-profiles`, `GET /v1/worker-profiles/{profile_id}` | admin or operator |
| `POST /v1/worker-profiles` | admin |
| `GET /v1/status?queue_id=` | operator or a worker credential |
| `POST /v1/work`, `/v1/work/handshake` | a worker credential |
| `POST /v1/work/bootstrap` | a managed worker's one-time bootstrap token |

`/v1/work` answers at the protocol version its queue was created with: 3 for every new queue,
2 for a stored legacy queue. A managed queue that has finished, failed or been cancelled
refuses an operator requeue with `queue_closed`, since its pool has drained for good and the
queue admits only that pool's workers.

An empty claim refreshes worker liveness. Workers can check the queue summary
to distinguish an idle queue from a terminal one without a separate heartbeat.

Each queue object checks its schema once per instance. The first check on an
older queue extracts the immutable policy from the stored request. Renewals
use that policy and the unit's ownership and progress fields. Only assignments
and definition reads need the full request. SQLite groups unit counts by state
and computes remaining work only when the queue has a progress unit and a
fresh rate.

## Managed Vast.ai workers

Each launch takes a new holding generation and:

1. checks the pool's spend cap, counting the new worker at its profile's
   `max_hourly_price_cents`; the cap is the pool's `spend_cap_cents`, else
   `QUEUE_RUN_SPEND_CAP_CENTS`
2. starts a lease that ends at the profile's timeout or the queue's deadline, whichever comes
   first
3. takes a permit from the `GATE` hourly spend gate, weighted by that price, so all the Vast.ai
   workers not yet confirmed gone stay within `HOURLY_SPEND_CAP_CENTS`
4. records the requested slot, then rents

If Vast.ai rents nothing the permit returns at once and the slot retries a minute later. If
the outcome is uncertain the holding stays, so its instance is found by label and deleted,
and the slot launches again under a new worker identity. A refused create stops the pool.

The pool renews each running worker's lease every pass. When a worker ends, whether by drain,
claim fence, deadline, interruption or a missed renewal, its instance is deleted and confirmed
gone, then the permit returns, the worker's credential is revoked and the slot is marked
absent with a digest of the evidence. A pool reports exact absence only once every
generation is settled.

The meter counts only rental time at each offer's hourly price, so the caps limit instance
rental; Vast.ai's per-GB upload and download charges are not counted and can take the bill
past them.

A pool that reaches its spend cap stops: its workers drain and it fails with
`spend_cap_reached`. A stopping pool, whether at its cap, cancelled or done, ends every
worker's lease in its first draining pass, so all its instances are deleted together rather
than one slot at a time, up to eight holdings at once. A cancel that lands while a create is
already searching offers can still rent that one instance; the next draining pass ends its
lease and deletes it. Only Vast.ai pools are metered; a Modal pool that sets
`spend_cap_cents` is refused.

## Managed Modal workers

The adapter fences a launch once it may have submitted a create, so a launch whose
`ensure_worker` fails is never ensured again. The pool looks the launch up by name instead:
a Sandbox it finds is kept, and once the adapter proves the launch absent, which it refuses
for up to 15 minutes while the create could still land, the slot relaunches under a new
worker identity and bootstrap token. A Sandbox that lands between the lookup and the proof
makes the adapter refuse the proof as retryable, so the next pass finds and keeps it.

## Sweep and alerts

Every five minutes the cron sweep lists the Vast.ai instances labelled with
`CLOUDLEASE_TAG_PREFIX`, asks each owning pool whether it still holds them, and deletes the
ones no pool claims. Alerts go to ntfy at priority 4 or below when:

- a pool reaches its spend cap
- the hourly spend gate holds a pool back (at most hourly per pool)
- Vast.ai refuses a create
- the sweep deletes an orphan
- the sweep keeps failing to reach a pool, delete an instance, or — while the `GATE` holds
  at least one permit — list Vast.ai (after three passes, then every hour; when no Vast.ai
  workers hold permits, sweep-level failures only log and do not notify)

## Configuration

`wrangler.jsonc` holds the bindings and vars. Durable Objects: `QUEUES`, `QUEUE_CATALOG`,
`WORKER_PROFILES`, `MANAGED_POOLS`, `GATE` and `MONITOR`.

| Var | Meaning |
| --- | --- |
| `CLOUDLEASE_TAG_PREFIX` | label prefix of every Vast.ai instance this Worker creates or sweeps (`clq`) |
| `HOURLY_SPEND_CAP_CENTS` | the most the live Vast.ai workers may cost per hour (default 100) |
| `QUEUE_RUN_SPEND_CAP_CENTS` | spend cap of a Vast.ai pool that sets none (default 1000) |
| `VAST_API_URL` | optional Vast.ai API origin |

Secrets, set with `wrangler secret put`. Each `CLOUDLEASE_` name also reads its `CLOUDECK_`
name, so a CloudDeck deployment's secrets keep working:

| Secret | Meaning |
| --- | --- |
| `CLOUDLEASE_ADMIN_TOKEN`, `CLOUDLEASE_OPERATOR_TOKEN` | the two bearer tokens, which must differ |
| `CLOUDLEASE_BOOTSTRAP_SIGNING_KEY` | signs managed workers' bootstrap tokens |
| `CLOUDLEASE_PUBLIC_URL` | this Worker's `https://` origin, where managed workers bootstrap |
| `CLOUDLEASE_MODAL_PROVIDER_URL`, `CLOUDLEASE_MODAL_PROVIDER_TOKEN` | the Modal adapter; Modal pools only |
| `VAST_API_KEY` | Vast.ai pools only; without it the sweep does nothing |
| `CLOUDLEASE_SECRET_<NAME>` | `USER:PASSWORD` for a Vast.ai profile whose `registry_auth_secret` is `<NAME>` |
| `NTFY_URL`, optional `NTFY_TOKEN` | where alerts go |

A registry secret only ever becomes a pull-only login for the image's registry. Vast.ai is
untrusted, so a Vast.ai profile can't pass worker secrets.

An optional `ARTIFACT_ISSUER` service binding issues result artifact access.

## Build and test

```sh
pnpm run build:queue
pnpm run test:queue   # builds the Worker and runs its miniflare suite
```

`apps/queue/test` runs the compiled Worker in miniflare against fake Vast.ai, Modal adapter
and ntfy endpoints installed over `fetch`. It covers protocol v3 and a stored v2 queue from
handshake to byte-exact completion, operator controls, the catalog routes the dashboard reads,
profile validation, a Vast.ai pool from rent to bootstrap to proven absence, empty and taken
offers, an uncertain create recovered by label, the hourly gate and per-pool spend caps with
their alerts, pool cancellation with every instance deleted in the same pass, the cron
sweep, a Modal pool through all four adapter operations, and a Modal create refused after
Modal accepted it, which draining finds by name and terminates.
