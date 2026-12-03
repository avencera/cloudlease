# cloudlease Modal provider

External four-operation adapter that runs cloudlease **command workers** as
named Modal Sandboxes. The cloudlease queue Worker calls it over HTTPS with a
bearer token; the adapter itself runs on Modal (`deploy.py`).

Private services, private IPv6 networking (`egress_private_ipv6`), and
readiness probes are not supported. Requests that carry a non-null `service`
or that network policy are refused with HTTP 409.

## Operations

All routes are `POST` and require `Authorization: Bearer <token>`.

| Route | Response |
| --- | --- |
| `/v1/ensure_worker` | `{"provider_resource_id": str, "created": bool}` |
| `/v1/inspect_worker` | `{"provider_resource_id": str \| null, "state": "active" \| "exited" \| "absent", "exit_code": int \| null}` |
| `/v1/terminate_worker` | `{"provider_resource_id": str, "acknowledged": true}` |
| `/v1/prove_absence` | `{"proof": {"launch_id": str, "provider_resource_id": str \| null, "observed_at_unix_seconds": int, "evidence_digest": str}}` |

Errors: `401` bad token, `409` request or provider-state conflict, `503` when
an answer is not safe yet. `ensure_worker` answers `503` when a create may
have been accepted but the named Sandbox is not visible, or when another
create for the same launch is still in flight; it fences the launch, so the
adapter never resubmits a create for that launch id. `prove_absence` answers
`503` while a create for the launch has not reported back, for up to 15
minutes after it started, and while the exact or named Sandbox is still
running, so the caller inspects again and adopts or terminates it.

## Identity and recovery

Each launch maps to the Sandbox name `cloudlease-<launch_id>` inside the
profile's Modal app. `ensure_worker` returns an existing named Sandbox before
creating, and records a submission marker in a Modal `Dict` before every
create so an ambiguous create is recovered by name or reported as uncertain.
Only the first concurrent `ensure_worker` to write the marker creates.
`prove_absence` requires both the exact object id and the deterministic name
to be absent or exited, and refuses while a create could still land: until the
create returns and marks its submission settled, or 15 minutes pass, which
outlasts the adapter function's 300-second timeout. Modal documents no bound on
when an ambiguous create becomes visible, so the window is a judgment; a
Sandbox that appears later still ends at the profile's `timeout_seconds`. A
proof for a launch with no marker writes one, so a later `ensure_worker` for
that launch answers `409` instead of creating.

A request that runs past 150 seconds gets a `303` from Modal's web endpoint.
The queue Worker does not follow redirects and treats a `3xx` as an uncertain
answer that it retries, so the retry recovers the Sandbox by name.

Every worker needs public egress to reach its bootstrap URL, so profiles must
name the `egress` network policy; `isolated` is refused.

## Secrets

Profiles carry Modal secret **names**, never values:

- `allowed_secrets`: each name resolves to `modal.Secret.from_name(name)` and
  is attached to the Sandbox
- `registry_auth_secret`: optional name resolved the same way for private
  image pulls

The only inline values are the per-launch bootstrap variables
(`CLOUDECK_BOOTSTRAP_URL`, `CLOUDECK_BOOTSTRAP_TOKEN`,
`CLOUDECK_WORK_QUEUE_ID`, `CLOUDECK_WORKER_ID`, kept for work protocol
v2/v3 compatibility).

## Deploy

| Variable | Default |
| --- | --- |
| `CLOUDLEASE_MODAL_APP_NAME` | `cloudlease-managed-workers` |
| `CLOUDLEASE_MODAL_ADAPTER_TOKEN_SECRET` | `cloudlease-modal-adapter-token` (Modal secret holding `CLOUDLEASE_MODAL_PROVIDER_TOKEN`) |

The app object is `APP`, and `modal deploy -m` looks for one named `app`, so name it:

```sh
uv run modal deploy -m cloudlease_modal_provider.deploy::APP
```

## Development

```sh
uv sync --group dev
uv run --group dev pytest
uv run --group dev ruff check && uv run --group dev ruff format --check
uv run --group dev mypy
```
