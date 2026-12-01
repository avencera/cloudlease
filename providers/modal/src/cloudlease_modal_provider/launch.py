"""Modal-side image and secret bindings for one command-worker launch.

Profiles carry Modal secret names, never secret values. Names resolve to
Modal `Secret.from_name(...)` handles inside Modal, so the cloudlease Worker
never holds registry credentials or workload secrets.
"""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from typing import Any

from cloudlease_modal_provider.controller import ProviderConflict

# keep the protocol v2/v3 worker environment names so existing workers run unchanged
BOOTSTRAP_URL_ENV = "CLOUDECK_BOOTSTRAP_URL"
BOOTSTRAP_TOKEN_ENV = "CLOUDECK_BOOTSTRAP_TOKEN"
WORK_QUEUE_ID_ENV = "CLOUDECK_WORK_QUEUE_ID"
WORKER_ID_ENV = "CLOUDECK_WORKER_ID"


@dataclass(frozen=True, slots=True)
class ModalSecretApi:
    """Modal secret and image constructors, injected so tests avoid the SDK."""

    from_name: Callable[[str], Any]
    from_dict: Callable[..., Any]
    image_from_registry: Callable[[str, Any | None], Any]


@dataclass(frozen=True, slots=True)
class LaunchBindings:
    """Image and ordered secrets handed to Modal Sandbox create."""

    image: Any
    secrets: list[Any]


def launch_bindings(body: dict[str, Any], api: ModalSecretApi) -> LaunchBindings:
    """Resolve the pinned image and Modal-side secrets for one `ensure_worker` body."""
    profile = _mapping(body, "profile")
    image = _mapping(profile, "image")
    image_ref = f"{_text(image, 'repository')}@sha256:{_text(image, 'digest')}"

    registry_secret_name = profile.get("registry_auth_secret")
    if registry_secret_name is None:
        registry_secret = None
    elif isinstance(registry_secret_name, str) and registry_secret_name:
        registry_secret = api.from_name(registry_secret_name)
    else:
        raise ProviderConflict("registry_auth_secret is not a Modal secret name")

    allowed = profile.get("allowed_secrets")
    if not isinstance(allowed, list) or not all(
        isinstance(name, str) and name for name in allowed
    ):
        raise ProviderConflict("allowed_secrets is not a list of Modal secret names")

    claims = _mapping(body, "bootstrap_claims")
    # the bootstrap token is per-launch and minted by cloudlease, so it is the
    # only value passed inline rather than by Modal secret name
    bootstrap = api.from_dict(
        {
            BOOTSTRAP_URL_ENV: _text(body, "bootstrap_url"),
            BOOTSTRAP_TOKEN_ENV: _text(body, "bootstrap_token"),
            WORK_QUEUE_ID_ENV: _text(claims, "queue_id"),
            WORKER_ID_ENV: _text(claims, "worker_id"),
        }
    )
    return LaunchBindings(
        image=api.image_from_registry(image_ref, registry_secret),
        secrets=[*(api.from_name(name) for name in allowed), bootstrap],
    )


def _mapping(value: dict[str, Any], field: str) -> dict[str, Any]:
    result = value.get(field)
    if not isinstance(result, dict):
        raise ProviderConflict(f"{field} is not an object")
    return result


def _text(value: dict[str, Any], field: str) -> str:
    result = value.get(field)
    if not isinstance(result, str) or not result:
        raise ProviderConflict(f"{field} is not valid text")
    return result
