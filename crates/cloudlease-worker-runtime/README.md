# cloudlease-worker-runtime

A reusable worker loop for cloudlease work protocol v2. An application supplies a
typed handler; the crate owns the capability handshake, registration, claiming,
lease renewal, cooperative cancellation, terminal reconciliation, and background
observability.

A handler never builds completion authority. The runtime binds the queue, unit,
worker, and lease identity onto every mutation, so a handler cannot complete or
fail a lease it does not own.

## Lifecycle

One call to `WorkRuntime::run_workload` performs this order:

1. Read the handler's capability document.
2. Run the pre-claim handshake. It fails closed: a queue that requires another
   capability, identity, or size limit stops the worker before it claims paid
   work.
3. Run the handler's local self-check.
4. Register the worker identity.
5. Start the background observability task.
6. Claim one unit at a time. Even an empty claim refreshes worker liveness.
   With no assignment, the worker checks the queue summary for a terminal
   state, then waits for the idle poll interval before it claims again.
7. While the handler runs, renew the lease and forward the latest progress
   observation. Before the lease safety deadline, signal cooperative
   cancellation and wait for the handler to return before reporting anything.
8. Report completion or a typed failure, reusing the same mutation identity for
   an uncertain delivery.

The loop returns a `WorkRuntimeExit`:

| Exit | Meaning |
| --- | --- |
| `QueueTerminal(state)` | the queue reached a terminal aggregate state |
| `QueueCancelled` | renewal observed durable operator cancellation |
| `LeaseLost` | the worker no longer owns its most recent assignment |

It returns `WorkRuntimeError` when the self-check fails, a service call fails
definitively, or consecutive transient failures reach the configured bound.

## Handlers

Implement `WorkloadHandler` for async work. Each method serves one phase:
`capabilities` publishes the image's capability document, `self_check` proves
local prerequisites before the worker claims paid work, and `execute` runs one
assignment with a `WorkContext` for cancellation and progress.

Implement `BlockingWorkloadHandler` for CPU-bound work that cannot yield, then
wrap it in `BlockingAdapter::new`. The adapter runs the handler on
`tokio::task::spawn_blocking` and shares one cancellation source with it. The
runtime cannot abort blocking compute, so a blocking handler must poll
`BlockingWorkContext::is_cancelled` on a bounded cadence and return promptly
once it is true. A panicking blocking handler is reported as a `handler_failed`
failure rather than losing the lease.

```rust,ignore
use cloudlease_client::{ExternalWorker, WorkClient};
use cloudlease_worker_runtime::{BlockingAdapter, WorkRuntime, WorkRuntimeConfig};

let worker = ExternalWorker::from_env()?;
let runtime = WorkRuntime::new(
    WorkClient::new()?,
    worker.endpoint,
    worker.worker_id,
    WorkRuntimeConfig::default(),
);
let exit = runtime.run_workload(BlockingAdapter::new(handler)).await?;
```

## Configuration

`WorkRuntimeConfig::default()` uses these values. `WorkRuntimeConfig::new` sets
the first four explicitly and keeps the observability defaults. Every value must
be greater than zero, and the lease safety margin must be at least one whole
second.

| Setting | Default |
| --- | --- |
| Renew interval | One third of the time to expiry, at most 15 seconds |
| Lease safety margin | 2 seconds |
| Idle poll interval | 5 seconds |
| Consecutive local failures before stopping | 5 |
| Telemetry sample interval | 5 seconds |
| Log flush interval | 2 seconds |
| Observability | on |

`with_observability(enabled, telemetry_interval, log_flush_interval)` changes
the two cadences or turns the background task off.

The default renewal timer uses the latest expiry, including any shorter queue
deadline. It normally waits at least one second, but never more than half the
time left before the safety margin. For example, a fresh 5-second lease renews
after 1.5 seconds and a 60-second lease after 15 seconds. This also sets how
often a running handler learns about cancellation. The default retry delay
stays at 2 seconds. `new` uses the specified fixed renewal interval and keeps
the specified idle interval for retries.

The lease safety margin is the time the runtime reserves before lease expiry to
cancel the handler and reconcile the lease. A lease shorter than that margin is
refused with `LeaseWindowTooShort` rather than run to the point where two
workers could own the same unit.

## Observability

The background task runs apart from the renew loop, so a slow or failing
observation never delays lease safety. It samples the first GPU through
`nvidia-smi` on the telemetry cadence, drains the log sink on the flush cadence,
and pushes both with `publish_worker_observation`. Absent or unreadable hardware
is not an error: the sample is dropped and the log push continues.

The runtime writes its own lifecycle lines to the sink as the `system` stream:
worker registered, unit claimed with its attempt, unit completed or failed,
entry into idle, terminal exits, and recovery from a push outage. While idle,
the worker still flushes pending logs. It pauses GPU sampling only after the
first successful GPU report, so the dashboard can show the instance ID even
if the first claim is empty. The next assignment resumes sampling.
The `stdout` and
`stderr` streams belong to workers that capture application output through the
protocol directly; this crate does not capture a handler's process output.

Sink and push behavior:

- The sink holds 1,024 lines. When it is full, the oldest line is dropped and
  counted, and the next drain reports the loss as one `system` line.
- Every line is sanitized before it can leave the process: ANSI escape sequences
  are removed, tabs become spaces, other control characters are dropped, and the
  text is truncated on a character boundary at 1,024 bytes. Empty lines are
  discarded.
- A push carries at most 64 lines. Anything else waits for the next flush.
- Sequences are assigned at push time from a counter seeded with the wall clock
  in milliseconds. The seed keeps sequences increasing across a worker restart,
  which is what operator paging and the control plane's idempotent
  `(worker_id, sequence)` insert rely on. A worker whose clock moves backwards
  across a restart can therefore reuse sequences the control plane already
  stored; those lines are ignored rather than stored twice. Run workers with a
  synchronized clock.
- An unacknowledged batch is resent before new lines are drained, so a transient
  failure never discards logs. The resend is idempotent by sequence.

A failed push is classified from the client error:

| Class | Cause | Reaction |
| --- | --- | --- |
| Unsupported | `invalid_request` or HTTP 400, which is how a control plane without this action answers | report once on stderr and stop observability for good |
| Transient | the client reports the error as retryable | keep the batch, count the failure, and report on stderr only when the count is a power of two |
| Fatal | any other definitive rejection, such as `unauthorized` or `worker_not_registered` | report once on stderr and stop observability for good |

When a push succeeds after transient failures, the runtime writes
`observation push recovered after N failures` to the sink, so the outage is
visible in the retained log itself.

The control plane keeps the newest 1,000 log lines per worker and only the
latest telemetry sample. Once a queue has been terminal for 24 hours, it deletes
that queue's telemetry and log rows. Logs are a short-lived operational view,
not an archive.

## Environment

| Variable | Purpose |
| --- | --- |
| `CLOUDECK_PROVIDER_INSTANCE_ID` | provider instance identity reported with telemetry |
| `VAST_CONTAINERLABEL` | fallback identity on Vast.ai; a leading `C.` is stripped |

The identity is trimmed to 64 bytes and must be printable ASCII. A value that
fails those bounds is reported as absent. An operator uses it to map a worker to
the exact rented instance.

The worker's queue endpoint and credential come from `cloudlease-client`:
`ExternalWorker::from_env` for an operator-created queue token, or
`ManagedBootstrap::from_env` plus `WorkClient::bootstrap` for a cloudlease-managed
worker.

## Reading the data

An operator reads the same observations through the cloudlease operator surface:

```sh
cloudlease worker list <queue-id>
cloudlease worker logs <worker-id> --queue <queue-id> --follow
```

The dashboard shows the latest telemetry on each worker row and expands to the
retained log tail. Both read the `worker_summaries` and `worker_logs` protocol
actions, which need an operator credential.
