from __future__ import annotations

from dataclasses import dataclass, field
from datetime import UTC, datetime, timedelta
from typing import Any

import pytest

from cloudlease_modal_provider.controller import (
    ModalConstructors,
    ModalWorkerController,
    ProviderConflict,
    StillActive,
    SubmissionUncertain,
)
from cloudlease_modal_provider.launch import ModalSecretApi, launch_bindings


class Missing(Exception):
    pass


@dataclass
class Sandbox:
    object_id: str
    return_code: int | None = None
    terminated: bool = False

    def poll(self) -> int | None:
        return self.return_code

    def terminate(self, *, wait: bool = False) -> int | None:
        assert wait is True
        self.terminated = True
        return self.return_code


class Store:
    def __init__(self) -> None:
        self.values: dict[str, Any] = {}

    def get(self, key: str, default: Any = None) -> Any:
        return self.values.get(key, default)

    def put(self, key: str, value: Any, *, skip_if_exists: bool = False) -> bool:
        if skip_if_exists and key in self.values:
            return False
        self.values[key] = value
        return True


@dataclass
class FakeModal:
    """In-memory Modal namespace keyed by (app, name) and object id."""

    by_name: dict[tuple[str, str], Sandbox] = field(default_factory=dict)
    by_id: dict[str, Sandbox] = field(default_factory=dict)
    creates: list[tuple[tuple[str, ...], dict[str, Any]]] = field(default_factory=list)

    def create(self, *command: str, **options: Any) -> Sandbox:
        self.creates.append((command, options))
        sandbox = Sandbox(f"sb-{len(self.creates)}")
        self.by_name[("workers", options["name"])] = sandbox
        self.by_id[sandbox.object_id] = sandbox
        return sandbox

    def from_name(self, app_name: str, name: str) -> Sandbox:
        try:
            return self.by_name[(app_name, name)]
        except KeyError:
            raise Missing from None

    def from_id(self, resource_id: str) -> Sandbox:
        try:
            return self.by_id[resource_id]
        except KeyError:
            raise Missing from None


LAUNCH_ID = "01912345-6789-7abc-8def-0123456789ab"
NAME = f"cloudlease-{LAUNCH_ID}"
NOW = datetime(2026, 8, 11, tzinfo=UTC)


def profile() -> dict[str, Any]:
    return {
        "provider": {
            "provider": "modal",
            "app_name": "workers",
            "runtime": "sandbox",
            "region": "us-east",
        },
        "image": {"repository": "ghcr.io/acme/worker", "digest": "ab" * 32},
        "command": ["worker", "--once"],
        "cpu_millis": 2000,
        "memory_mib": 1024,
        "timeout_seconds": 3600,
        "network": "egress",
        "allowed_secrets": ["hf-token", "wandb"],
        "registry_auth_secret": "ghcr-pull",
    }


def ensure_request() -> dict[str, Any]:
    return {
        "pool": {"service": None},
        "profile": profile(),
        "bootstrap_claims": {
            "launch_id": LAUNCH_ID,
            "queue_id": "queue-1",
            "worker_id": "worker-1",
        },
        "bootstrap_token": "signed-token",
        "bootstrap_url": "https://queue.example/v1/bootstrap",
    }


def target_request(resource_id: str | None = None) -> dict[str, Any]:
    return {
        "profile": profile(),
        "target": {"launch_id": LAUNCH_ID, "provider_resource_id": resource_id},
    }


def inspect_request(resource_id: str | None = None) -> dict[str, Any]:
    return {**target_request(resource_id), "service": None}


def controller(modal: Any, store: Store | None = None) -> ModalWorkerController:
    return ModalWorkerController(
        ModalConstructors(modal.create, modal.from_name, modal.from_id, Missing),
        store or Store(),
        now=lambda: NOW,
    )


def ensure(subject: ModalWorkerController, value: dict[str, Any]) -> dict[str, Any]:
    return subject.ensure_worker(value, image="image", app="app", secrets=["secret"])


def test_ensure_creates_one_named_command_sandbox_then_recovers_it() -> None:
    modal = FakeModal()
    subject = controller(modal)

    first = ensure(subject, ensure_request())
    second = ensure(subject, ensure_request())

    assert first == {"provider_resource_id": "sb-1", "created": True}
    assert second == {"provider_resource_id": "sb-1", "created": False}
    assert len(modal.creates) == 1
    command, options = modal.creates[0]
    assert command == ("worker", "--once")
    assert options == {
        "app": "app",
        "image": "image",
        "cpu": 2.0,
        "memory": 1024,
        "timeout": 3600,
        "region": "us-east",
        "name": NAME,
        "secrets": ["secret"],
        "block_network": False,
    }


def test_vm_runtime_keeps_egress_and_enables_vm() -> None:
    modal = FakeModal()
    value = ensure_request()
    value["profile"]["provider"]["runtime"] = "vm_sandbox"

    ensure(controller(modal), value)

    options = modal.creates[0][1]
    assert options["block_network"] is False
    assert options["experimental_options"] == {"vm_runtime": True}
    assert "i6pn" not in options
    assert "readiness_probe" not in options


def test_ensure_recovers_only_the_deterministic_name_after_ambiguous_create() -> None:
    modal = FakeModal()
    accepted = Sandbox("sb-recovered")

    def create(*args: str, **options: Any) -> Sandbox:
        # the create reached Modal but the response was lost
        modal.by_name[("workers", options["name"])] = accepted
        raise TimeoutError

    modal.create = create  # type: ignore[method-assign]

    result = ensure(controller(modal), ensure_request())

    assert result == {"provider_resource_id": "sb-recovered", "created": True}


def test_uncertain_create_is_not_resubmitted_without_named_recovery() -> None:
    modal = FakeModal()
    attempts = 0

    def create(*args: str, **options: Any) -> Sandbox:
        nonlocal attempts
        attempts += 1
        raise TimeoutError

    modal.create = create  # type: ignore[method-assign]
    subject = controller(modal)

    with pytest.raises(SubmissionUncertain, match="may have been accepted"):
        ensure(subject, ensure_request())
    with pytest.raises(SubmissionUncertain, match="not visible"):
        ensure(subject, ensure_request())
    assert attempts == 1


def test_a_concurrent_retry_that_loses_the_fence_does_not_create() -> None:
    modal = FakeModal()
    store = Store()

    class RacingStore(Store):
        def get(self, key: str, default: Any = None) -> Any:
            # both retries read before either fenced
            return default

        def put(self, key: str, value: Any, *, skip_if_exists: bool = False) -> bool:
            return store.put(key, value, skip_if_exists=skip_if_exists)

    store.put(f"cloudlease-managed-submission:{LAUNCH_ID}", {"started_at": "x"})

    with pytest.raises(SubmissionUncertain, match="still in flight"):
        ensure(controller(modal, RacingStore()), ensure_request())
    assert modal.creates == []


def test_absence_waits_for_an_unsettled_create_to_report_back() -> None:
    modal = FakeModal()
    store = Store()
    clock = [NOW]

    def create(*args: str, **options: Any) -> Sandbox:
        # the create may still land after the adapter stopped waiting for it
        raise TimeoutError

    modal.create = create  # type: ignore[method-assign]
    subject = ModalWorkerController(
        ModalConstructors(modal.create, modal.from_name, modal.from_id, Missing),
        store,
        now=lambda: clock[0],
    )
    with pytest.raises(SubmissionUncertain):
        ensure(subject, ensure_request())

    with pytest.raises(SubmissionUncertain, match="not settled"):
        subject.prove_absence(target_request(None))
    clock[0] = NOW + timedelta(minutes=14)
    with pytest.raises(SubmissionUncertain, match="not settled"):
        subject.prove_absence(target_request(None))

    clock[0] = NOW + timedelta(minutes=15)
    proof = subject.prove_absence(target_request(None))
    assert proof["proof"]["launch_id"] == LAUNCH_ID


def test_an_absence_proof_bars_a_later_create_for_the_launch() -> None:
    modal = FakeModal()
    subject = controller(modal)

    subject.prove_absence(target_request(None))

    with pytest.raises(ProviderConflict, match="already proven absent"):
        ensure(subject, ensure_request())
    assert modal.creates == []


def test_an_absence_proof_that_wins_the_fence_bars_an_ensure_already_past_its_check() -> (
    None
):
    modal = FakeModal()
    store = Store()

    class LateStore(Store):
        def get(self, key: str, default: Any = None) -> Any:
            return store.get(key, default)

        def put(self, key: str, value: Any, *, skip_if_exists: bool = False) -> bool:
            # the proof lands between the ensure's marker check and its fence write
            if "started_at" in value:
                controller(FakeModal(), store).prove_absence(target_request(None))
            return store.put(key, value, skip_if_exists=skip_if_exists)

    with pytest.raises(ProviderConflict, match="already proven absent"):
        ensure(controller(modal, LateStore()), ensure_request())
    assert modal.creates == []


def test_a_settled_create_does_not_delay_absence() -> None:
    modal = FakeModal()
    store = Store()
    subject = controller(modal, store)
    created = ensure(subject, ensure_request())
    assert store.values[f"cloudlease-managed-submission:{LAUNCH_ID}"] == {
        "started_at": NOW.isoformat(),
        "settled": True,
    }

    with pytest.raises(StillActive, match="still active"):
        subject.prove_absence(target_request(created["provider_resource_id"]))
    modal.by_id["sb-1"].return_code = 0

    proof = subject.prove_absence(target_request("sb-1"))
    assert proof["proof"]["provider_resource_id"] == "sb-1"


@pytest.mark.parametrize(
    ("mutate", "message"),
    [
        (
            lambda value: value["pool"].update(
                service={"protocol": "tcp", "port": 8080, "readiness": {"kind": "tcp"}}
            ),
            "managed services are not supported",
        ),
        (
            lambda value: value["profile"].update(network="egress_private_ipv6"),
            "private IPv6",
        ),
        (lambda value: value["profile"].update(network="public"), "network policy"),
        (
            lambda value: value["profile"].update(network="isolated"),
            "cannot reach its bootstrap URL",
        ),
        (lambda value: value["profile"].update(command=[]), "command"),
        (lambda value: value["profile"].update(cpu_millis=True), "cpu_millis"),
    ],
)
def test_ensure_refuses_non_command_requests_without_fencing(
    mutate: Any, message: str
) -> None:
    modal = FakeModal()
    store = Store()
    value = ensure_request()
    mutate(value)

    with pytest.raises(ProviderConflict, match=message):
        ensure(controller(modal, store), value)
    assert modal.creates == []
    # a refused request must not leave a fence that blocks a later valid retry
    assert store.values == {}
    assert ensure(controller(modal, store), ensure_request())["created"] is True


def test_ensure_accepts_an_omitted_service() -> None:
    value = ensure_request()
    del value["pool"]["service"]

    assert ensure(controller(FakeModal()), value)["created"] is True


def test_inspect_reports_active_exited_and_absent_with_exact_keys() -> None:
    modal = FakeModal()
    running = Sandbox("sb-run")
    finished = Sandbox("sb-done", return_code=3)
    modal.by_id = {"sb-run": running, "sb-done": finished}
    modal.by_name = {("workers", NAME): running}
    subject = controller(modal)

    assert subject.inspect_worker(inspect_request("sb-run")) == {
        "provider_resource_id": "sb-run",
        "state": "active",
        "exit_code": None,
    }
    assert subject.inspect_worker(inspect_request("sb-done")) == {
        "provider_resource_id": "sb-done",
        "state": "exited",
        "exit_code": 3,
    }
    assert subject.inspect_worker(inspect_request("sb-gone")) == {
        "provider_resource_id": None,
        "state": "absent",
        "exit_code": None,
    }
    # before id publication the deterministic name resolves the target
    assert subject.inspect_worker(inspect_request())["provider_resource_id"] == "sb-run"


def test_inspect_accepts_an_omitted_service() -> None:
    value = target_request("sb-gone")

    assert controller(FakeModal()).inspect_worker(value)["state"] == "absent"


def test_inspect_refuses_services_and_private_ipv6() -> None:
    subject = controller(FakeModal())
    with_service = inspect_request("sb-run")
    with_service["service"] = {"protocol": "http", "port": 80}
    private = inspect_request("sb-run")
    private["profile"]["network"] = "egress_private_ipv6"

    with pytest.raises(ProviderConflict, match="managed services"):
        subject.inspect_worker(with_service)
    with pytest.raises(ProviderConflict, match="private IPv6"):
        subject.inspect_worker(private)


def test_terminate_acknowledges_exact_and_already_absent_resources() -> None:
    modal = FakeModal()
    running = Sandbox("sb-run")
    modal.by_id = {"sb-run": running}
    subject = controller(modal)

    assert subject.terminate_worker({"provider_resource_id": "sb-run"}) == {
        "provider_resource_id": "sb-run",
        "acknowledged": True,
    }
    assert running.terminated is True
    assert subject.terminate_worker({"provider_resource_id": "sb-gone"}) == {
        "provider_resource_id": "sb-gone",
        "acknowledged": True,
    }


def test_absence_requires_both_exact_id_and_deterministic_name_to_be_absent() -> None:
    modal = FakeModal()
    modal.by_name = {("workers", NAME): Sandbox("sb-new")}

    with pytest.raises(StillActive, match="named"):
        controller(modal).prove_absence(target_request("sb-old"))


def test_active_exact_sandbox_blocks_absence_proof() -> None:
    modal = FakeModal()
    modal.by_id = {"sb-old": Sandbox("sb-old")}

    with pytest.raises(StillActive, match="exact"):
        controller(modal).prove_absence(target_request("sb-old"))


def test_finished_sandboxes_prove_content_addressed_absence() -> None:
    modal = FakeModal()
    finished = Sandbox("sb-old", return_code=137)
    modal.by_id = {"sb-old": finished}
    modal.by_name = {("workers", NAME): finished}

    result = controller(modal).prove_absence(target_request("sb-old"))

    assert result == {
        "proof": {
            "launch_id": LAUNCH_ID,
            "provider_resource_id": "sb-old",
            "observed_at_unix_seconds": 1786406400,
            "evidence_digest": result["proof"]["evidence_digest"],
        }
    }
    assert len(result["proof"]["evidence_digest"]) == 64
    absent = controller(FakeModal()).prove_absence(target_request(None))
    assert absent["proof"]["provider_resource_id"] is None
    assert absent["proof"]["evidence_digest"] != result["proof"]["evidence_digest"]


@dataclass
class FakeSecrets:
    named: list[str] = field(default_factory=list)
    inline: list[dict[str, str]] = field(default_factory=list)
    images: list[tuple[str, Any]] = field(default_factory=list)

    def api(self) -> ModalSecretApi:
        def from_name(name: str) -> Any:
            self.named.append(name)
            return ("named", name)

        def from_dict(values: dict[str, str]) -> Any:
            self.inline.append(values)
            return ("inline", tuple(sorted(values)))

        def image_from_registry(ref: str, secret: Any | None) -> Any:
            self.images.append((ref, secret))
            return ("image", ref)

        return ModalSecretApi(from_name, from_dict, image_from_registry)


def test_secrets_bind_by_modal_name_and_only_bootstrap_is_inline() -> None:
    fake = FakeSecrets()

    bindings = launch_bindings(ensure_request(), fake.api())

    assert fake.named == ["ghcr-pull", "hf-token", "wandb"]
    assert fake.images == [
        (f"ghcr.io/acme/worker@sha256:{'ab' * 32}", ("named", "ghcr-pull"))
    ]
    assert bindings.image == ("image", f"ghcr.io/acme/worker@sha256:{'ab' * 32}")
    assert bindings.secrets[:2] == [("named", "hf-token"), ("named", "wandb")]
    assert fake.inline == [
        {
            "CLOUDECK_BOOTSTRAP_URL": "https://queue.example/v1/bootstrap",
            "CLOUDECK_BOOTSTRAP_TOKEN": "signed-token",
            "CLOUDECK_WORK_QUEUE_ID": "queue-1",
            "CLOUDECK_WORKER_ID": "worker-1",
        }
    ]
    assert len(bindings.secrets) == 3


def test_public_image_pulls_without_registry_secret() -> None:
    fake = FakeSecrets()
    value = ensure_request()
    value["profile"]["registry_auth_secret"] = None

    launch_bindings(value, fake.api())

    assert fake.images[0][1] is None
    assert fake.named == ["hf-token", "wandb"]


def test_secret_names_must_be_names() -> None:
    value = ensure_request()
    value["profile"]["allowed_secrets"] = [{"HF_TOKEN": "raw"}]

    with pytest.raises(ProviderConflict, match="allowed_secrets"):
        launch_bindings(value, FakeSecrets().api())
