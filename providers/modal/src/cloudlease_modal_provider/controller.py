"""Exact identity, recovery, termination, and absence checks for Modal command workers."""

from __future__ import annotations

import hashlib
import json
import logging
from collections.abc import Callable
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from typing import Any, Literal, Protocol

LOGGER = logging.getLogger(__name__)

NetworkPolicy = Literal["egress"]
ModalRuntime = Literal["sandbox", "vm_sandbox"]

# A create that never reported back is treated as possibly still landing for this long, which
# outlasts the adapter function's request timeout in deploy.py
SUBMISSION_SETTLE = timedelta(minutes=15)


class Sandbox(Protocol):
    """Modal Sandbox operations used by the adapter."""

    @property
    def object_id(self) -> str:
        """Return the exact Modal object id."""

    def poll(self) -> int | None:
        """Return the entrypoint exit code, or none while active."""

    def terminate(self, *, wait: Literal[True]) -> int:
        """Terminate this exact Sandbox and wait for its exit code."""


class SubmissionStore(Protocol):
    """Durable state needed to fence uncertain creates."""

    def get(self, key: str, default: Any = None) -> Any:
        """Return one retained value."""

    def put(self, key: str, value: Any, *, skip_if_exists: bool = False) -> bool:
        """Store one retained value."""


class ProviderConflict(RuntimeError):
    """Provider state or request shape contradicts the requested exact operation."""


class SubmissionUncertain(RuntimeError):
    """A create or recovery lookup has no safe final answer."""


class StillActive(RuntimeError):
    """A Sandbox the absence proof covers is still running, so the caller inspects again."""


@dataclass(frozen=True, slots=True)
class ModalConstructors:
    """Pinned Modal SDK calls used by one runtime mode."""

    create: Callable[..., Sandbox]
    from_name: Callable[[str, str], Sandbox]
    from_id: Callable[[str], Sandbox]
    not_found_error: type[BaseException]


@dataclass(frozen=True, slots=True)
class ModalProfile:
    """Modal namespace, runtime, and region for one worker profile."""

    app_name: str
    runtime: ModalRuntime
    region: str


@dataclass(frozen=True, slots=True)
class CommandWorkerSpec:
    """Parsed command-worker launch shape accepted by this adapter."""

    launch_id: str
    modal: ModalProfile
    command: tuple[str, ...]
    cpu_millis: int
    memory_mib: int
    timeout_seconds: int
    network: NetworkPolicy

    @classmethod
    def parse(cls, request: dict[str, Any]) -> CommandWorkerSpec:
        """Parse an `ensure_worker` request, refusing anything but command workers."""
        pool = request.get("pool")
        if pool is not None:
            if not isinstance(pool, dict):
                raise ProviderConflict("pool is not an object")
            _reject_service(pool)
        profile = _required_mapping(request, "profile")
        command = profile.get("command")
        if (
            not isinstance(command, list)
            or not command
            or not all(isinstance(value, str) and value for value in command)
        ):
            raise ProviderConflict("worker command is not valid")
        return cls(
            launch_id=_launch_id(request),
            modal=_modal_profile(request),
            command=tuple(command),
            cpu_millis=_positive_int(profile, "cpu_millis"),
            memory_mib=_positive_int(profile, "memory_mib"),
            timeout_seconds=_positive_int(profile, "timeout_seconds"),
            network=_network_policy(profile),
        )


class ModalWorkerController:
    """Implement cloudlease's four provider operations for named command Sandboxes."""

    def __init__(
        self,
        constructors: ModalConstructors,
        submissions: SubmissionStore,
        *,
        now: Callable[[], datetime] = lambda: datetime.now(UTC),
    ) -> None:
        """Bind provider calls and durable ambiguous-submit state."""
        self._constructors = constructors
        self._submissions = submissions
        self._now = now

    def ensure_worker(
        self,
        request: dict[str, Any],
        *,
        image: Any,
        app: Any,
        secrets: list[Any],
    ) -> dict[str, Any]:
        """Create once or recover the same deterministic named Sandbox."""
        # parse before touching the fence so a malformed request never
        # leaves a submission marker that blocks a later valid retry
        spec = CommandWorkerSpec.parse(request)
        name = sandbox_name(spec.launch_id)
        existing = self._lookup_named(spec.modal.app_name, name)
        if existing is not None:
            return _ensure_response(existing, created=False)

        state_key = _submission_key(spec.launch_id)
        marker = self._submissions.get(state_key)
        if marker is not None:
            _refuse_proven_absent(marker)
            raise SubmissionUncertain(
                "named Modal Sandbox is not visible after an uncertain create"
            )
        started_at = self._now().isoformat()
        # a concurrent retry or absence proof that claimed the launch first must not be
        # followed by a create
        if not self._submissions.put(
            state_key, {"started_at": started_at}, skip_if_exists=True
        ):
            _refuse_proven_absent(self._submissions.get(state_key))
            raise SubmissionUncertain(
                "another create for this launch is still in flight"
            )

        options: dict[str, Any] = {
            "app": app,
            "image": image,
            "cpu": spec.cpu_millis / 1000,
            "memory": spec.memory_mib,
            "timeout": spec.timeout_seconds,
            "region": spec.modal.region,
            "name": name,
            "secrets": secrets,
            # the worker must reach its bootstrap URL
            "block_network": False,
        }
        if spec.modal.runtime == "vm_sandbox":
            options["experimental_options"] = {"vm_runtime": True}
        try:
            sandbox = self._constructors.create(*spec.command, **options)
        except Exception as source:
            LOGGER.exception(
                "Modal Sandbox create failed for launch %s", spec.launch_id
            )
            try:
                recovered = self._lookup_named(spec.modal.app_name, name)
            except Exception as recovery_source:
                raise SubmissionUncertain(
                    "Modal Sandbox create and named recovery are uncertain"
                ) from recovery_source
            if recovered is not None:
                return _ensure_response(recovered, created=True)
            raise SubmissionUncertain(
                "Modal Sandbox create may have been accepted"
            ) from source
        # the Sandbox is now visible by name, so absence checks no longer need to wait
        self._submissions.put(state_key, {"started_at": started_at, "settled": True})
        return _ensure_response(sandbox, created=True)

    def inspect_worker(self, request: dict[str, Any]) -> dict[str, Any]:
        """Inspect the exact id, or the deterministic name before id publication."""
        _reject_service(request)
        _network_policy(_required_mapping(request, "profile"))
        sandbox = self._resolve_target(request)
        if sandbox is None:
            return {"provider_resource_id": None, "state": "absent", "exit_code": None}
        return_code = sandbox.poll()
        return {
            "provider_resource_id": _object_id(sandbox),
            "state": "active" if return_code is None else "exited",
            "exit_code": return_code,
        }

    def terminate_worker(self, request: dict[str, Any]) -> dict[str, Any]:
        """Terminate one exact accepted provider resource and wait for acknowledgement."""
        resource_id = _required_text(request, "provider_resource_id")
        try:
            sandbox = self._constructors.from_id(resource_id)
        except self._constructors.not_found_error:
            return {"provider_resource_id": resource_id, "acknowledged": True}
        sandbox.terminate(wait=True)
        return {"provider_resource_id": resource_id, "acknowledged": True}

    def prove_absence(self, request: dict[str, Any]) -> dict[str, Any]:
        """Prove both exact-id and deterministic-name absence."""
        target = _required_mapping(request, "target")
        launch_id = _required_text(target, "launch_id")
        resource_id = _optional_resource_id(target)
        profile = _modal_profile(request)
        self._refuse_unsettled_submission(launch_id)
        if resource_id is not None:
            try:
                exact = self._constructors.from_id(resource_id)
            except self._constructors.not_found_error:
                pass
            else:
                if exact.poll() is None:
                    raise StillActive("exact Modal Sandbox is still active")
        # a create that settled after the caller's inspection can surface here, and the
        # caller must adopt or terminate it rather than give up on the slot
        named = self._lookup_named(profile.app_name, sandbox_name(launch_id))
        if named is not None and named.poll() is None:
            raise StillActive("named Modal Sandbox is still active")
        observed_at = int(self._now().timestamp())
        evidence = {
            "launch_id": launch_id,
            "provider_resource_id": resource_id,
            "observed_at_unix_seconds": observed_at,
            "provider": "modal",
            "state": "absent",
        }
        digest = hashlib.sha256(
            json.dumps(evidence, sort_keys=True, separators=(",", ":")).encode()
        ).hexdigest()
        return {
            "proof": {
                "launch_id": launch_id,
                "provider_resource_id": resource_id,
                "observed_at_unix_seconds": observed_at,
                "evidence_digest": digest,
            }
        }

    def _refuse_unsettled_submission(self, launch_id: str) -> None:
        # a create still in flight can land after both lookups miss, so absence is
        # unprovable until it reports back or its settle window passes
        state_key = _submission_key(launch_id)
        marker = self._submissions.get(state_key)
        if marker is None:
            # claim the launch so an ensure that has not fenced yet can never create
            if self._submissions.put(
                state_key,
                {"proven_absent_at": self._now().isoformat()},
                skip_if_exists=True,
            ):
                return
            marker = self._submissions.get(state_key)
        if (
            not isinstance(marker, dict)
            or marker.get("settled") is True
            or "proven_absent_at" in marker
        ):
            return
        try:
            started_at = datetime.fromisoformat(str(marker.get("started_at")))
        except ValueError:
            started_at = None
        if started_at is None or self._now() - started_at < SUBMISSION_SETTLE:
            raise SubmissionUncertain(
                "a Modal Sandbox create for this launch has not settled"
            )

    def _resolve_target(self, request: dict[str, Any]) -> Sandbox | None:
        target = _required_mapping(request, "target")
        resource_id = _optional_resource_id(target)
        if resource_id is not None:
            try:
                return self._constructors.from_id(resource_id)
            except self._constructors.not_found_error:
                return None
        launch_id = _required_text(target, "launch_id")
        profile = _modal_profile(request)
        return self._lookup_named(profile.app_name, sandbox_name(launch_id))

    def _lookup_named(self, app_name: str, name: str) -> Sandbox | None:
        try:
            return self._constructors.from_name(app_name, name)
        except self._constructors.not_found_error:
            return None


def sandbox_name(launch_id: str) -> str:
    """Return the deterministic Modal-safe name for one cloudlease launch."""
    if len(launch_id) != 36 or any(
        character not in "0123456789abcdef-" for character in launch_id
    ):
        raise ProviderConflict("launch id cannot form a Modal Sandbox name")
    return f"cloudlease-{launch_id}"


def _ensure_response(sandbox: Sandbox, *, created: bool) -> dict[str, Any]:
    return {"provider_resource_id": _object_id(sandbox), "created": created}


def _object_id(sandbox: Sandbox) -> str:
    if not sandbox.object_id:
        raise ProviderConflict("Modal Sandbox omitted its exact object id")
    return sandbox.object_id


def _launch_id(request: dict[str, Any]) -> str:
    claims = _required_mapping(request, "bootstrap_claims")
    return _required_text(claims, "launch_id")


def _modal_profile(request: dict[str, Any]) -> ModalProfile:
    profile = _required_mapping(request, "profile")
    provider = _required_mapping(profile, "provider")
    if provider.get("provider") != "modal":
        raise ProviderConflict("worker profile is not for Modal")
    runtime = _required_text(provider, "runtime")
    if runtime == "sandbox":
        parsed_runtime: ModalRuntime = "sandbox"
    elif runtime == "vm_sandbox":
        parsed_runtime = "vm_sandbox"
    else:
        raise ProviderConflict("Modal runtime is not supported")
    return ModalProfile(
        app_name=_required_text(provider, "app_name"),
        runtime=parsed_runtime,
        region=_required_text(provider, "region"),
    )


def _reject_service(value: dict[str, Any]) -> None:
    # this adapter runs command workers only; private services were dropped
    if value.get("service") is not None:
        raise ProviderConflict(
            "managed services are not supported by the Modal adapter"
        )


def _network_policy(profile: dict[str, Any]) -> NetworkPolicy:
    network = profile.get("network")
    if network == "egress":
        return "egress"
    if network == "isolated":
        raise ProviderConflict("an isolated worker cannot reach its bootstrap URL")
    if network == "egress_private_ipv6":
        raise ProviderConflict(
            "private IPv6 networking is not supported by the Modal adapter"
        )
    raise ProviderConflict("worker network policy is not valid")


def _optional_resource_id(target: dict[str, Any]) -> str | None:
    resource_id = target.get("provider_resource_id")
    if resource_id is None:
        return None
    if not isinstance(resource_id, str) or not resource_id:
        raise ProviderConflict("provider resource id is not valid")
    return resource_id


def _positive_int(value: dict[str, Any], field: str) -> int:
    result = value.get(field)
    # bool is an int subclass, so refuse it explicitly
    if not isinstance(result, int) or isinstance(result, bool) or result <= 0:
        raise ProviderConflict(f"{field} is not a positive integer")
    return result


def _required_mapping(value: dict[str, Any], field: str) -> dict[str, Any]:
    result = value.get(field)
    if not isinstance(result, dict):
        raise ProviderConflict(f"{field} is not an object")
    return result


def _required_text(value: dict[str, Any], field: str) -> str:
    result = value.get(field)
    if not isinstance(result, str) or not result:
        raise ProviderConflict(f"{field} is not valid text")
    return result


def _refuse_proven_absent(marker: Any) -> None:
    if isinstance(marker, dict) and "proven_absent_at" in marker:
        raise ProviderConflict("this launch was already proven absent")


def _submission_key(launch_id: str) -> str:
    return f"cloudlease-managed-submission:{launch_id}"
