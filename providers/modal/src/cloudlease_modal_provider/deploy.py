"""Modal deployment for cloudlease's authenticated command-worker adapter."""

from __future__ import annotations

import asyncio
import hmac
import logging
import os
from typing import Any

import modal
from fastapi import FastAPI, Header, HTTPException, Request
from modal.exception import NotFoundError

from cloudlease_modal_provider.controller import (
    CommandWorkerSpec,
    ModalConstructors,
    ModalWorkerController,
    ProviderConflict,
    StillActive,
    SubmissionUncertain,
)
from cloudlease_modal_provider.launch import ModalSecretApi, launch_bindings

LOGGER = logging.getLogger(__name__)
APP_NAME = os.environ.get("CLOUDLEASE_MODAL_APP_NAME", "cloudlease-managed-workers")
ADAPTER_TOKEN_SECRET = os.environ.get(
    "CLOUDLEASE_MODAL_ADAPTER_TOKEN_SECRET",
    "cloudlease-modal-adapter-token",
)
APP = modal.App(APP_NAME)
ADAPTER_IMAGE = modal.Image.debian_slim(python_version="3.12").pip_install(
    "fastapi==0.116.1",
    "modal==1.5.3",
)
SECRET_API = ModalSecretApi(
    from_name=modal.Secret.from_name,
    from_dict=modal.Secret.from_dict,
    image_from_registry=lambda ref, secret: modal.Image.from_registry(
        ref, secret=secret
    ).entrypoint([]),
)


def _controller() -> ModalWorkerController:
    submissions = modal.Dict.from_name(
        f"cloudlease-managed-submissions-v1-{APP_NAME}",
        create_if_missing=True,
    )
    return ModalWorkerController(
        ModalConstructors(
            create=modal.Sandbox._experimental_create,
            from_name=modal.Sandbox._experimental_from_name,
            from_id=modal.Sandbox.from_id,
            not_found_error=NotFoundError,
        ),
        submissions,
    )


def _ensure_worker(value: dict[str, Any]) -> dict[str, Any]:
    # parse first so service or private-network requests are refused before
    # any Modal secret, image, or app handle is resolved
    spec = CommandWorkerSpec.parse(value)
    bindings = launch_bindings(value, SECRET_API)
    app = modal.App.lookup(spec.modal.app_name, create_if_missing=True)
    return _controller().ensure_worker(
        value,
        image=bindings.image,
        app=app,
        secrets=bindings.secrets,
    )


def _inspect_worker(value: dict[str, Any]) -> dict[str, Any]:
    return _controller().inspect_worker(value)


def _terminate_worker(value: dict[str, Any]) -> dict[str, Any]:
    return _controller().terminate_worker(value)


def _prove_absence(value: dict[str, Any]) -> dict[str, Any]:
    return _controller().prove_absence(value)


@APP.function(
    image=ADAPTER_IMAGE,
    secrets=[modal.Secret.from_name(ADAPTER_TOKEN_SECRET)],
    # bounded well inside the controller's SUBMISSION_SETTLE window
    timeout=300,
)
@modal.asgi_app()
def api() -> FastAPI:
    """Serve the four authenticated provider operations."""
    web = FastAPI(openapi_url=None, docs_url=None, redoc_url=None)

    def authorize(authorization: str | None) -> None:
        expected = os.environ.get("CLOUDLEASE_MODAL_PROVIDER_TOKEN", "")
        supplied = authorization.removeprefix("Bearer ") if authorization else ""
        if not expected or not hmac.compare_digest(supplied, expected):
            raise HTTPException(status_code=401, detail="unauthorized")

    async def body(request: Request, authorization: str | None) -> dict[str, Any]:
        authorize(authorization)
        value = await request.json()
        if not isinstance(value, dict):
            raise HTTPException(status_code=400, detail="invalid request")
        return value

    @web.post("/v1/ensure_worker")
    async def ensure_worker(
        request: Request,
        authorization: str | None = Header(default=None),
    ) -> dict[str, Any]:
        value = await body(request, authorization)
        try:
            return await asyncio.to_thread(_ensure_worker, value)
        except SubmissionUncertain as error:
            raise HTTPException(status_code=503, detail=str(error)) from error
        except ProviderConflict as error:
            raise HTTPException(status_code=409, detail=str(error)) from error

    @web.post("/v1/inspect_worker")
    async def inspect_worker(
        request: Request,
        authorization: str | None = Header(default=None),
    ) -> dict[str, Any]:
        value = await body(request, authorization)
        try:
            return await asyncio.to_thread(_inspect_worker, value)
        except ProviderConflict as error:
            raise HTTPException(status_code=409, detail=str(error)) from error

    @web.post("/v1/terminate_worker")
    async def terminate_worker(
        request: Request,
        authorization: str | None = Header(default=None),
    ) -> dict[str, Any]:
        value = await body(request, authorization)
        try:
            return await asyncio.to_thread(_terminate_worker, value)
        except ProviderConflict as error:
            raise HTTPException(status_code=409, detail=str(error)) from error

    @web.post("/v1/prove_absence")
    async def prove_absence(
        request: Request,
        authorization: str | None = Header(default=None),
    ) -> dict[str, Any]:
        value = await body(request, authorization)
        try:
            return await asyncio.to_thread(_prove_absence, value)
        except (SubmissionUncertain, StillActive) as error:
            raise HTTPException(status_code=503, detail=str(error)) from error
        except ProviderConflict as error:
            LOGGER.warning("Modal absence proof rejected: %s", error)
            raise HTTPException(status_code=409, detail=str(error)) from error

    return web
